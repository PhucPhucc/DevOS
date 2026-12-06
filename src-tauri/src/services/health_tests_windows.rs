use std::{
    ffi::c_void,
    mem::size_of,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    ptr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
};
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::{
            FILETIME, HLOCAL, LocalFree, SEC_E_INCOMPLETE_MESSAGE, SEC_E_OK, SEC_I_CONTINUE_NEEDED,
        },
        Security::{
            Authentication::Identity::{
                ASC_REQ_ALLOCATE_MEMORY, ASC_REQ_CONFIDENTIALITY, ASC_REQ_EXTENDED_ERROR,
                ASC_REQ_REPLAY_DETECT, ASC_REQ_SEQUENCE_DETECT, ASC_REQ_STREAM,
                AcceptSecurityContext, AcquireCredentialsHandleW, DecryptMessage,
                DeleteSecurityContext, EncryptMessage, FreeContextBuffer, FreeCredentialsHandle,
                QueryContextAttributesW, SCH_USE_STRONG_CRYPTO, SCHANNEL_CRED,
                SCHANNEL_CRED_VERSION, SECBUFFER_DATA, SECBUFFER_EMPTY, SECBUFFER_EXTRA,
                SECBUFFER_STREAM_HEADER, SECBUFFER_STREAM_TRAILER, SECBUFFER_TOKEN,
                SECBUFFER_VERSION, SECPKG_ATTR_STREAM_SIZES, SECPKG_CRED_INBOUND,
                SP_PROT_TLS1_2_SERVER, SecBuffer, SecBufferDesc, SecPkgContext_StreamSizes,
                UNISP_NAME_W,
            },
            Credentials::SecHandle,
            Cryptography::{
                ALG_ID, AT_KEYEXCHANGE, AT_SIGNATURE, CERT_ALT_NAME_ENTRY, CERT_ALT_NAME_ENTRY_0,
                CERT_ALT_NAME_INFO, CERT_BASIC_CONSTRAINTS2_INFO, CERT_CONTEXT,
                CERT_CREATE_SELFSIGN_FLAGS, CERT_EXTENSION, CERT_EXTENSIONS, CERT_INFO,
                CERT_KEY_PROV_INFO_PROP_ID, CERT_OPEN_STORE_FLAGS, CERT_PUBLIC_KEY_INFO,
                CERT_STORE_ADD_ALWAYS, CERT_STORE_PROV_MEMORY, CERT_V3, CERT_X500_NAME_STR,
                CRYPT_ALGORITHM_IDENTIFIER, CRYPT_DELETEKEYSET, CRYPT_ENCODE_ALLOC_FLAG,
                CRYPT_EXPORTABLE, CRYPT_INTEGER_BLOB, CRYPT_KEY_FLAGS, CRYPT_KEY_PROV_INFO,
                CRYPT_NEWKEYSET, CTL_USAGE, CertAddEncodedCertificateToStore, CertCloseStore,
                CertCreateSelfSignCertificate, CertFreeCertificateContext, CertOpenStore,
                CertSetCertificateContextProperty, CertStrToNameW, CryptAcquireContextW,
                CryptDestroyKey, CryptEncodeObjectEx, CryptExportPublicKeyInfoEx, CryptGenKey,
                CryptReleaseContext, CryptSignAndEncodeCertificate, HCERTSTORE,
                HCRYPTPROV_OR_NCRYPT_KEY_HANDLE, MS_ENH_RSA_AES_PROV_W, PKCS_7_ASN_ENCODING,
                PROV_RSA_AES, X509_ASN_ENCODING, X509_CERT_TO_BE_SIGNED, szOID_BASIC_CONSTRAINTS2,
                szOID_ENHANCED_KEY_USAGE, szOID_PKIX_KP_SERVER_AUTH, szOID_RSA_SHA256RSA,
                szOID_SUBJECT_ALT_NAME2,
            },
        },
        System::SystemInformation::GetSystemTimeAsFileTime,
    },
    core::{BOOL, PCSTR, PCWSTR, PWSTR},
};

use super::{
    CONNECT_TIMEOUT, HealthFailureReason, HealthProbeSchedule, HealthProber, LoopbackHttpProber,
    MAX_PROBE_RESPONSE_BYTES, OBSERVER_LEASE_DURATION, ObserverLease, PROBE_TIMEOUT, ProbeOutcome,
    ProbeScheme, RunHealthState, ServiceHealthStatus, TargetHost, VerifiedHealthTarget,
    classify_http_status, parse_http_status_line, run_health_probe_loop,
    windows_tls::{CustomRootStore, probe_https_loopback_schannel_with_root_store},
};

const TICKS_PER_DAY: i64 = 86_400 * 10_000_000;
const SECURITY_NATIVE_DREP: u32 = 0x0000_0010;
const CERT_ALT_NAME_DNS_NAME: u32 = 3;
const CERT_ALT_NAME_IP_ADDRESS: u32 = 8;

fn wide_null(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

fn filetime_offset_days(days: i64) -> FILETIME {
    // SAFETY: Standard Win32 query for current UTC system time as FILETIME.
    let now = unsafe { GetSystemTimeAsFileTime() };
    let ticks = ((u64::from(now.dwHighDateTime) << 32) | u64::from(now.dwLowDateTime)) as i64;
    let shifted = (ticks + days * TICKS_PER_DAY).max(0) as u64;
    FILETIME {
        dwLowDateTime: shifted as u32,
        dwHighDateTime: (shifted >> 32) as u32,
    }
}

fn encode_x500_name(dn: &str) -> Vec<u8> {
    let dn_w = wide_null(dn);
    let mut len = 0u32;
    // SAFETY: Queries encoded X.500 DN buffer length.
    unsafe {
        CertStrToNameW(
            X509_ASN_ENCODING,
            PCWSTR(dn_w.as_ptr()),
            CERT_X500_NAME_STR,
            None,
            None,
            &mut len,
            None,
        )
    }
    .expect("CertStrToNameW size");
    let mut buf = vec![0u8; len as usize];
    // SAFETY: Encodes X.500 DN into `buf`.
    unsafe {
        CertStrToNameW(
            X509_ASN_ENCODING,
            PCWSTR(dn_w.as_ptr()),
            CERT_X500_NAME_STR,
            None,
            Some(buf.as_mut_ptr()),
            &mut len,
            None,
        )
    }
    .expect("CertStrToNameW encode");
    buf.truncate(len as usize);
    buf
}

fn encode_asn_object(oid: PCSTR, struct_ptr: *const c_void) -> Vec<u8> {
    let mut encoded_ptr: *mut u8 = ptr::null_mut();
    let mut encoded_len = 0u32;
    // SAFETY: Encodes a CryptoAPI struct with `CRYPT_ENCODE_ALLOC_FLAG` and frees via `LocalFree`.
    unsafe {
        CryptEncodeObjectEx(
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            oid,
            struct_ptr,
            CRYPT_ENCODE_ALLOC_FLAG,
            None,
            Some((&mut encoded_ptr as *mut *mut u8).cast()),
            &mut encoded_len,
        )
    }
    .expect("CryptEncodeObjectEx");
    let bytes = unsafe { std::slice::from_raw_parts(encoded_ptr, encoded_len as usize).to_vec() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(encoded_ptr.cast())));
    }
    bytes
}

struct EphemeralPki {
    ca_container: Vec<u16>,
    leaf_container: Vec<u16>,
    ca_store: HCERTSTORE,
    leaf_store: HCERTSTORE,
    leaf_cert: *const CERT_CONTEXT,
}

// SAFETY: CryptoAPI memory stores and certificate contexts are thread-safe across Tokio tasks for
// the lifetime of the test fixture.
unsafe impl Send for EphemeralPki {}
unsafe impl Sync for EphemeralPki {}

impl EphemeralPki {
    fn create(
        dns_names: &[&str],
        include_loopback_ips: bool,
        not_before_days: i64,
        not_after_days: i64,
    ) -> Self {
        let ca_container = wide_null(&format!("devos-test-ca-{}", Uuid::new_v4()));
        let leaf_container = wide_null(&format!("devos-test-leaf-{}", Uuid::new_v4()));

        let mut ca_prov = 0usize;
        // SAFETY: Creates temporary user-scoped RSA/AES key container for test CA.
        unsafe {
            CryptAcquireContextW(
                &mut ca_prov,
                PCWSTR(ca_container.as_ptr()),
                MS_ENH_RSA_AES_PROV_W,
                PROV_RSA_AES,
                CRYPT_NEWKEYSET,
            )
        }
        .expect("acquire CA crypt context");

        let mut ca_key = 0usize;
        // SAFETY: Generates 2048-bit RSA signing key in temporary CA container.
        unsafe {
            CryptGenKey(
                ca_prov,
                ALG_ID(AT_SIGNATURE.0),
                CRYPT_KEY_FLAGS((2048u32 << 16) | CRYPT_EXPORTABLE.0),
                &mut ca_key,
            )
        }
        .expect("generate CA RSA key");
        unsafe {
            let _ = CryptDestroyKey(ca_key);
        }

        let mut ca_name_bytes = encode_x500_name("CN=DevOS Loopback Test Root CA");
        let ca_name_blob = CRYPT_INTEGER_BLOB {
            cbData: ca_name_bytes.len() as u32,
            pbData: ca_name_bytes.as_mut_ptr(),
        };

        let basic_constraints = CERT_BASIC_CONSTRAINTS2_INFO {
            fCA: BOOL(1),
            fPathLenConstraint: BOOL(0),
            dwPathLenConstraint: 0,
        };
        let mut bc_der = encode_asn_object(
            szOID_BASIC_CONSTRAINTS2,
            (&basic_constraints as *const CERT_BASIC_CONSTRAINTS2_INFO).cast(),
        );
        let mut ca_ext = [CERT_EXTENSION {
            pszObjId: windows::core::PSTR(szOID_BASIC_CONSTRAINTS2.0 as *mut u8),
            fCritical: BOOL(1),
            Value: CRYPT_INTEGER_BLOB {
                cbData: bc_der.len() as u32,
                pbData: bc_der.as_mut_ptr(),
            },
        }];
        let ca_exts = CERT_EXTENSIONS {
            cExtension: ca_ext.len() as u32,
            rgExtension: ca_ext.as_mut_ptr(),
        };
        let ca_key_prov_info = CRYPT_KEY_PROV_INFO {
            pwszContainerName: PWSTR(ca_container.as_ptr() as *mut u16),
            pwszProvName: PWSTR(MS_ENH_RSA_AES_PROV_W.0 as *mut u16),
            dwProvType: PROV_RSA_AES,
            dwFlags: CRYPT_KEY_FLAGS(0),
            cProvParam: 0,
            rgProvParam: ptr::null_mut(),
            dwKeySpec: AT_SIGNATURE.0,
        };
        let sig_alg = CRYPT_ALGORITHM_IDENTIFIER {
            pszObjId: windows::core::PSTR(szOID_RSA_SHA256RSA.0 as *mut u8),
            Parameters: CRYPT_INTEGER_BLOB::default(),
        };

        // SAFETY: Creates self-signed Root CA certificate using our temporary CA key container.
        let ca_cert = unsafe {
            CertCreateSelfSignCertificate(
                Some(HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(ca_prov)),
                &ca_name_blob,
                CERT_CREATE_SELFSIGN_FLAGS(0),
                Some(&ca_key_prov_info),
                Some(&sig_alg),
                None,
                None,
                Some(&ca_exts),
            )
        };
        assert!(!ca_cert.is_null(), "CertCreateSelfSignCertificate failed");
        let ca_der = unsafe {
            std::slice::from_raw_parts((*ca_cert).pbCertEncoded, (*ca_cert).cbCertEncoded as usize)
                .to_vec()
        };
        unsafe {
            let _ = CertFreeCertificateContext(Some(ca_cert));
        }

        // Create in-memory Root CA store and Server Leaf store.
        let ca_store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_MEMORY,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                None,
                CERT_OPEN_STORE_FLAGS(0),
                None,
            )
        }
        .expect("open CA memory store");
        let leaf_store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_MEMORY,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                None,
                CERT_OPEN_STORE_FLAGS(0),
                None,
            )
        }
        .expect("open leaf memory store");

        unsafe {
            CertAddEncodedCertificateToStore(
                Some(ca_store),
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                &ca_der,
                CERT_STORE_ADD_ALWAYS,
                None,
            )
            .expect("add CA cert to CA store");
            CertAddEncodedCertificateToStore(
                Some(leaf_store),
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                &ca_der,
                CERT_STORE_ADD_ALWAYS,
                None,
            )
            .expect("add CA cert to leaf store");
        }

        // Create leaf key container & 2048-bit AT_KEYEXCHANGE key for SChannel server auth.
        let mut leaf_prov = 0usize;
        unsafe {
            CryptAcquireContextW(
                &mut leaf_prov,
                PCWSTR(leaf_container.as_ptr()),
                MS_ENH_RSA_AES_PROV_W,
                PROV_RSA_AES,
                CRYPT_NEWKEYSET,
            )
        }
        .expect("acquire leaf crypt context");
        let mut leaf_key = 0usize;
        unsafe {
            CryptGenKey(
                leaf_prov,
                ALG_ID(AT_KEYEXCHANGE.0),
                CRYPT_KEY_FLAGS((2048u32 << 16) | CRYPT_EXPORTABLE.0),
                &mut leaf_key,
            )
        }
        .expect("generate leaf RSA key");
        unsafe {
            let _ = CryptDestroyKey(leaf_key);
        }

        let mut pubkey_len = 0u32;
        unsafe {
            CryptExportPublicKeyInfoEx(
                HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(leaf_prov),
                Some(AT_KEYEXCHANGE.0),
                X509_ASN_ENCODING,
                PCSTR::null(),
                0,
                None,
                None,
                &mut pubkey_len,
            )
        }
        .expect("export leaf pubkey size");
        let mut pubkey_buf = vec![0u64; (pubkey_len as usize).div_ceil(size_of::<u64>())];
        unsafe {
            CryptExportPublicKeyInfoEx(
                HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(leaf_prov),
                Some(AT_KEYEXCHANGE.0),
                X509_ASN_ENCODING,
                PCSTR::null(),
                0,
                None,
                Some(pubkey_buf.as_mut_ptr().cast()),
                &mut pubkey_len,
            )
        }
        .expect("export leaf pubkey");
        let subject_pub_key_info = unsafe { *(pubkey_buf.as_ptr() as *const CERT_PUBLIC_KEY_INFO) };
        unsafe {
            let _ = CryptReleaseContext(leaf_prov, 0);
        }

        // Build SAN extension (`DNS:` entries + optional loopback `IP:127.0.0.1` and `IP:::1`).
        let mut dns_wides: Vec<Vec<u16>> = dns_names.iter().map(|d| wide_null(d)).collect();
        let mut ipv4_bytes = [127u8, 0, 0, 1];
        let mut ipv6_bytes = [0u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let mut alt_entries = Vec::new();
        for w in &mut dns_wides {
            alt_entries.push(CERT_ALT_NAME_ENTRY {
                dwAltNameChoice: CERT_ALT_NAME_DNS_NAME,
                Anonymous: CERT_ALT_NAME_ENTRY_0 {
                    pwszDNSName: PWSTR(w.as_mut_ptr()),
                },
            });
        }
        if include_loopback_ips {
            alt_entries.push(CERT_ALT_NAME_ENTRY {
                dwAltNameChoice: CERT_ALT_NAME_IP_ADDRESS,
                Anonymous: CERT_ALT_NAME_ENTRY_0 {
                    IPAddress: CRYPT_INTEGER_BLOB {
                        cbData: ipv4_bytes.len() as u32,
                        pbData: ipv4_bytes.as_mut_ptr(),
                    },
                },
            });
            alt_entries.push(CERT_ALT_NAME_ENTRY {
                dwAltNameChoice: CERT_ALT_NAME_IP_ADDRESS,
                Anonymous: CERT_ALT_NAME_ENTRY_0 {
                    IPAddress: CRYPT_INTEGER_BLOB {
                        cbData: ipv6_bytes.len() as u32,
                        pbData: ipv6_bytes.as_mut_ptr(),
                    },
                },
            });
        }
        let san_info = CERT_ALT_NAME_INFO {
            cAltEntry: alt_entries.len() as u32,
            rgAltEntry: alt_entries.as_mut_ptr(),
        };
        let mut san_der = encode_asn_object(
            szOID_SUBJECT_ALT_NAME2,
            (&san_info as *const CERT_ALT_NAME_INFO).cast(),
        );

        let mut eku_oids = [windows::core::PSTR(szOID_PKIX_KP_SERVER_AUTH.0 as *mut u8)];
        let eku_info = CTL_USAGE {
            cUsageIdentifier: eku_oids.len() as u32,
            rgpszUsageIdentifier: eku_oids.as_mut_ptr(),
        };
        let mut eku_der = encode_asn_object(
            szOID_ENHANCED_KEY_USAGE,
            (&eku_info as *const CTL_USAGE).cast(),
        );

        let mut leaf_exts = [
            CERT_EXTENSION {
                pszObjId: windows::core::PSTR(szOID_SUBJECT_ALT_NAME2.0 as *mut u8),
                fCritical: BOOL(0),
                Value: CRYPT_INTEGER_BLOB {
                    cbData: san_der.len() as u32,
                    pbData: san_der.as_mut_ptr(),
                },
            },
            CERT_EXTENSION {
                pszObjId: windows::core::PSTR(szOID_ENHANCED_KEY_USAGE.0 as *mut u8),
                fCritical: BOOL(0),
                Value: CRYPT_INTEGER_BLOB {
                    cbData: eku_der.len() as u32,
                    pbData: eku_der.as_mut_ptr(),
                },
            },
        ];

        let mut serial = *Uuid::new_v4().as_bytes();
        serial[15] &= 0x7F;
        serial[15] |= 0x01;
        let subject_cn = dns_names.first().copied().unwrap_or("localhost");
        let mut leaf_subject_bytes = encode_x500_name(&format!("CN={subject_cn}"));

        let leaf_info = CERT_INFO {
            dwVersion: CERT_V3,
            SerialNumber: CRYPT_INTEGER_BLOB {
                cbData: serial.len() as u32,
                pbData: serial.as_mut_ptr(),
            },
            SignatureAlgorithm: sig_alg,
            Issuer: ca_name_blob,
            NotBefore: filetime_offset_days(not_before_days),
            NotAfter: filetime_offset_days(not_after_days),
            Subject: CRYPT_INTEGER_BLOB {
                cbData: leaf_subject_bytes.len() as u32,
                pbData: leaf_subject_bytes.as_mut_ptr(),
            },
            SubjectPublicKeyInfo: subject_pub_key_info,
            cExtension: leaf_exts.len() as u32,
            rgExtension: leaf_exts.as_mut_ptr(),
            ..Default::default()
        };

        let mut signed_len = 0u32;
        unsafe {
            CryptSignAndEncodeCertificate(
                Some(HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(ca_prov)),
                Some(AT_SIGNATURE),
                X509_ASN_ENCODING,
                X509_CERT_TO_BE_SIGNED,
                (&leaf_info as *const CERT_INFO).cast(),
                &sig_alg,
                None,
                None,
                &mut signed_len,
            )
        }
        .expect("CryptSignAndEncodeCertificate size");
        let mut signed_der = vec![0u8; signed_len as usize];
        unsafe {
            CryptSignAndEncodeCertificate(
                Some(HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(ca_prov)),
                Some(AT_SIGNATURE),
                X509_ASN_ENCODING,
                X509_CERT_TO_BE_SIGNED,
                (&leaf_info as *const CERT_INFO).cast(),
                &sig_alg,
                None,
                Some(signed_der.as_mut_ptr()),
                &mut signed_len,
            )
        }
        .expect("CryptSignAndEncodeCertificate sign");
        signed_der.truncate(signed_len as usize);
        unsafe {
            let _ = CryptReleaseContext(ca_prov, 0);
        }

        let mut leaf_cert: *mut CERT_CONTEXT = ptr::null_mut();
        unsafe {
            CertAddEncodedCertificateToStore(
                Some(leaf_store),
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                &signed_der,
                CERT_STORE_ADD_ALWAYS,
                Some(&mut leaf_cert),
            )
        }
        .expect("add leaf cert to leaf store");
        assert!(!leaf_cert.is_null());

        let leaf_key_prov_info = CRYPT_KEY_PROV_INFO {
            pwszContainerName: PWSTR(leaf_container.as_ptr() as *mut u16),
            pwszProvName: PWSTR(MS_ENH_RSA_AES_PROV_W.0 as *mut u16),
            dwProvType: PROV_RSA_AES,
            dwFlags: CRYPT_KEY_FLAGS(0),
            cProvParam: 0,
            rgProvParam: ptr::null_mut(),
            dwKeySpec: AT_KEYEXCHANGE.0,
        };
        unsafe {
            CertSetCertificateContextProperty(
                leaf_cert,
                CERT_KEY_PROV_INFO_PROP_ID,
                0,
                Some((&leaf_key_prov_info as *const CRYPT_KEY_PROV_INFO).cast()),
            )
        }
        .expect("bind private key container to leaf cert");

        Self {
            ca_container,
            leaf_container,
            ca_store,
            leaf_store,
            leaf_cert,
        }
    }

    fn custom_root_store(&self) -> CustomRootStore {
        CustomRootStore(self.ca_store)
    }
}

impl Drop for EphemeralPki {
    fn drop(&mut self) {
        unsafe {
            if !self.leaf_cert.is_null() {
                let _ = CertFreeCertificateContext(Some(self.leaf_cert));
            }
            let _ = CertCloseStore(Some(self.leaf_store), 0);
            let _ = CertCloseStore(Some(self.ca_store), 0);
            let mut dummy = 0usize;
            let _ = CryptAcquireContextW(
                &mut dummy,
                PCWSTR(self.leaf_container.as_ptr()),
                MS_ENH_RSA_AES_PROV_W,
                PROV_RSA_AES,
                CRYPT_DELETEKEYSET,
            );
            let _ = CryptAcquireContextW(
                &mut dummy,
                PCWSTR(self.ca_container.as_ptr()),
                MS_ENH_RSA_AES_PROV_W,
                PROV_RSA_AES,
                CRYPT_DELETEKEYSET,
            );
        }
    }
}

struct ServerCredGuard(SecHandle);
impl Drop for ServerCredGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeCredentialsHandle(&self.0);
        }
    }
}

struct ServerCtxtGuard {
    handle: SecHandle,
    active: bool,
}
impl Drop for ServerCtxtGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = DeleteSecurityContext(&self.handle);
            }
        }
    }
}

fn accept_step(
    cred: &ServerCredGuard,
    ctxt: &mut ServerCtxtGuard,
    in_bytes: &mut Vec<u8>,
) -> Result<(windows::core::HRESULT, Vec<u8>), ()> {
    let mut in_bufs = [
        SecBuffer {
            cbBuffer: in_bytes.len() as u32,
            BufferType: SECBUFFER_TOKEN,
            pvBuffer: in_bytes.as_mut_ptr().cast(),
        },
        SecBuffer {
            cbBuffer: 0,
            BufferType: SECBUFFER_EMPTY,
            pvBuffer: ptr::null_mut(),
        },
    ];
    let in_desc = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: in_bufs.len() as u32,
        pBuffers: in_bufs.as_mut_ptr(),
    };
    let mut out_bufs = [SecBuffer {
        cbBuffer: 0,
        BufferType: SECBUFFER_TOKEN,
        pvBuffer: ptr::null_mut(),
    }];
    let mut out_desc = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: out_bufs.len() as u32,
        pBuffers: out_bufs.as_mut_ptr(),
    };
    let mut attrs = 0u32;
    let flags = ASC_REQ_SEQUENCE_DETECT
        | ASC_REQ_REPLAY_DETECT
        | ASC_REQ_CONFIDENTIALITY
        | ASC_REQ_EXTENDED_ERROR
        | ASC_REQ_ALLOCATE_MEMORY
        | ASC_REQ_STREAM;

    let status = unsafe {
        AcceptSecurityContext(
            Some(&cred.0),
            ctxt.active.then_some(&ctxt.handle),
            Some(&in_desc),
            flags,
            SECURITY_NATIVE_DREP,
            if ctxt.active {
                None
            } else {
                Some(&mut ctxt.handle)
            },
            Some(&mut out_desc),
            &mut attrs,
            None,
        )
    };
    if status == SEC_E_OK || status == SEC_I_CONTINUE_NEEDED {
        ctxt.active = true;
    }
    let token = if !out_bufs[0].pvBuffer.is_null() && out_bufs[0].cbBuffer > 0 {
        let v = unsafe {
            std::slice::from_raw_parts(
                out_bufs[0].pvBuffer as *const u8,
                out_bufs[0].cbBuffer as usize,
            )
            .to_vec()
        };
        unsafe {
            let _ = FreeContextBuffer(out_bufs[0].pvBuffer);
        }
        v
    } else {
        Vec::new()
    };
    if status == SEC_E_INCOMPLETE_MESSAGE {
        return Ok((status, token));
    }
    if status != SEC_E_OK && status != SEC_I_CONTINUE_NEEDED {
        return Err(());
    }
    if in_bufs[1].BufferType == SECBUFFER_EXTRA && in_bufs[1].cbBuffer > 0 {
        let extra = in_bufs[1].cbBuffer as usize;
        let keep = in_bytes.len().saturating_sub(extra);
        in_bytes.drain(..keep);
    } else {
        in_bytes.clear();
    }
    Ok((status, token))
}

fn decrypt_server_request(
    ctxt: &ServerCtxtGuard,
    in_bytes: &mut Vec<u8>,
    plain_out: &mut Vec<u8>,
) -> Option<bool> {
    let mut bufs = [
        SecBuffer {
            cbBuffer: in_bytes.len() as u32,
            BufferType: SECBUFFER_DATA,
            pvBuffer: in_bytes.as_mut_ptr().cast(),
        },
        SecBuffer {
            cbBuffer: 0,
            BufferType: SECBUFFER_EMPTY,
            pvBuffer: ptr::null_mut(),
        },
        SecBuffer {
            cbBuffer: 0,
            BufferType: SECBUFFER_EMPTY,
            pvBuffer: ptr::null_mut(),
        },
        SecBuffer {
            cbBuffer: 0,
            BufferType: SECBUFFER_EMPTY,
            pvBuffer: ptr::null_mut(),
        },
    ];
    let desc = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: bufs.len() as u32,
        pBuffers: bufs.as_mut_ptr(),
    };
    let status = unsafe { DecryptMessage(&ctxt.handle, &desc, 0, None) };
    if status == SEC_E_INCOMPLETE_MESSAGE {
        return Some(false);
    }
    if status != SEC_E_OK {
        return None;
    }
    let mut extra = 0usize;
    for b in &bufs {
        if b.BufferType == SECBUFFER_DATA && !b.pvBuffer.is_null() && b.cbBuffer > 0 {
            let s =
                unsafe { std::slice::from_raw_parts(b.pvBuffer as *const u8, b.cbBuffer as usize) };
            plain_out.extend_from_slice(s);
        } else if b.BufferType == SECBUFFER_EXTRA && b.cbBuffer > 0 {
            extra = b.cbBuffer as usize;
        }
    }
    if extra > 0 {
        let keep = in_bytes.len().saturating_sub(extra);
        in_bytes.drain(..keep);
    } else {
        in_bytes.clear();
    }
    Some(true)
}

fn encrypt_server_response(ctxt: &ServerCtxtGuard, response: &[u8]) -> Option<Vec<u8>> {
    let mut sizes = SecPkgContext_StreamSizes::default();
    unsafe {
        QueryContextAttributesW(
            &ctxt.handle,
            SECPKG_ATTR_STREAM_SIZES,
            (&mut sizes as *mut SecPkgContext_StreamSizes).cast(),
        )
    }
    .ok()?;
    let h = sizes.cbHeader as usize;
    let t = sizes.cbTrailer as usize;
    let mut rec = vec![0u8; h + response.len() + t];
    rec[h..h + response.len()].copy_from_slice(response);
    let mut bufs = [
        SecBuffer {
            cbBuffer: sizes.cbHeader,
            BufferType: SECBUFFER_STREAM_HEADER,
            pvBuffer: rec.as_mut_ptr().cast(),
        },
        SecBuffer {
            cbBuffer: response.len() as u32,
            BufferType: SECBUFFER_DATA,
            pvBuffer: rec[h..].as_mut_ptr().cast(),
        },
        SecBuffer {
            cbBuffer: sizes.cbTrailer,
            BufferType: SECBUFFER_STREAM_TRAILER,
            pvBuffer: rec[h + response.len()..].as_mut_ptr().cast(),
        },
        SecBuffer {
            cbBuffer: 0,
            BufferType: SECBUFFER_EMPTY,
            pvBuffer: ptr::null_mut(),
        },
    ];
    let desc = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: bufs.len() as u32,
        pBuffers: bufs.as_mut_ptr(),
    };
    if unsafe { EncryptMessage(&ctxt.handle, 0, &desc, 0) } != SEC_E_OK {
        return None;
    }
    let total = bufs[0].cbBuffer as usize + bufs[1].cbBuffer as usize + bufs[2].cbBuffer as usize;
    rec.truncate(total);
    Some(rec)
}

async fn serve_one_schannel_connection(
    mut stream: TcpStream,
    pki: Arc<EphemeralPki>,
    response_bytes: &'static [u8],
    received_plaintext_bytes: Arc<AtomicUsize>,
) {
    let cred = {
        let mut cert_ptr = pki.leaf_cert as *mut CERT_CONTEXT;
        let sch_cred = SCHANNEL_CRED {
            dwVersion: SCHANNEL_CRED_VERSION,
            cCreds: 1,
            paCred: &mut cert_ptr,
            grbitEnabledProtocols: SP_PROT_TLS1_2_SERVER,
            dwFlags: SCH_USE_STRONG_CRYPTO,
            ..Default::default()
        };
        let mut handle = SecHandle::default();
        if unsafe {
            AcquireCredentialsHandleW(
                None,
                UNISP_NAME_W,
                SECPKG_CRED_INBOUND,
                None,
                Some((&sch_cred as *const SCHANNEL_CRED).cast()),
                None,
                None,
                &mut handle,
                None,
            )
        }
        .is_err()
        {
            return;
        }
        ServerCredGuard(handle)
    };

    let mut ctxt = ServerCtxtGuard {
        handle: SecHandle::default(),
        active: false,
    };
    let mut in_buf = Vec::with_capacity(8192);
    let mut scratch = [0u8; 4096];
    let mut status = SEC_I_CONTINUE_NEEDED;

    while status == SEC_I_CONTINUE_NEEDED || status == SEC_E_INCOMPLETE_MESSAGE {
        let Ok(n) = stream.read(&mut scratch).await else {
            return;
        };
        if n == 0 {
            return;
        }
        in_buf.extend_from_slice(&scratch[..n]);
        loop {
            let Ok((next, token)) = accept_step(&cred, &mut ctxt, &mut in_buf) else {
                return;
            };
            status = next;
            if status == SEC_E_INCOMPLETE_MESSAGE {
                break;
            }
            if !token.is_empty() {
                if stream.write_all(&token).await.is_err() {
                    return;
                }
                let _ = stream.flush().await;
            }
            if status == SEC_E_OK || in_buf.is_empty() {
                break;
            }
        }
    }

    // Wait for encrypted HTTP request bytes (will hit EOF cleanly if client rejects cert).
    let mut plain = Vec::new();
    loop {
        if !in_buf.is_empty() {
            match decrypt_server_request(&ctxt, &mut in_buf, &mut plain) {
                Some(true) => {
                    received_plaintext_bytes.fetch_add(plain.len(), Ordering::SeqCst);
                    if plain.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Some(false) => {}
                None => return,
            }
        }
        let Ok(n) = stream.read(&mut scratch).await else {
            return;
        };
        if n == 0 {
            return;
        }
        in_buf.extend_from_slice(&scratch[..n]);
    }

    if let Some(enc) = encrypt_server_response(&ctxt, response_bytes) {
        let _ = stream.write_all(&enc).await;
        let _ = stream.flush().await;
    }
}

#[test]
fn windows_verified_target_pins_rfc6761_loopback_and_rejects_non_loopback() {
    assert_eq!(PROBE_TIMEOUT, Duration::from_millis(1_500));
    assert_eq!(CONNECT_TIMEOUT, Duration::from_millis(750));
    assert_eq!(MAX_PROBE_RESPONSE_BYTES, 4_096);
    assert_eq!(OBSERVER_LEASE_DURATION, Duration::from_secs(8));

    let v4 = VerifiedHealthTarget::parse("http://127.0.0.1:3000/ready?probe=1").unwrap();
    assert_eq!(v4.scheme, ProbeScheme::Http);
    assert_eq!(v4.host, TargetHost::Ipv4Loopback);
    assert_eq!(
        v4.addrs,
        vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 3000))]
    );
    let req = std::str::from_utf8(&v4.request_bytes).unwrap();
    assert!(req.starts_with("GET /ready?probe=1 HTTP/1.1\r\nHost: 127.0.0.1:3000\r\n"));
    assert!(req.contains("Connection: close\r\n\r\n"));

    let local_https = VerifiedHealthTarget::parse("https://localhost/healthz").unwrap();
    assert_eq!(local_https.scheme, ProbeScheme::Https);
    assert_eq!(local_https.host, TargetHost::Localhost);
    assert_eq!(local_https.port, 443);
    assert_eq!(
        local_https.addrs,
        vec![
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 443)),
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 443, 0, 0)),
        ]
    );

    for rejected in [
        "",
        "http://example.com:8080/health",
        "http://192.168.1.10:8080/health",
        "http://0.0.0.0:8080/health",
        "http://[::]:8080/health",
        "http://127.0.0.2:3000/health",
        "http://[::ffff:127.0.0.1]:3000/health",
        "http://localhost.:3000/health",
        "http://127.0.0.1:0/health",
        "http://user:secret@localhost:8080/health",
        "http://localhost:8080/health#frag",
        "ws://localhost:8080/health",
    ] {
        assert!(
            VerifiedHealthTarget::parse(rejected).is_none(),
            "expected {rejected:?} to be rejected"
        );
    }

    assert_eq!(parse_http_status_line(b"HTTP/1.1 200 OK\r\n"), Some(200));
    assert_eq!(parse_http_status_line(b"HTTP/2 200\r\n"), None);
    assert_eq!(
        classify_http_status(302, 5),
        ProbeOutcome::Unhealthy {
            failure_reason: HealthFailureReason::RedirectBlocked,
            http_status: Some(302),
            latency_ms: Some(5),
        }
    );
}

#[test]
fn windows_http_prober_handles_200_503_redirect_garbage_timeout_ipv6_fallback_and_lease() {
    tauri::async_runtime::block_on(async {
        let prober = LoopbackHttpProber {
            probe_timeout: Duration::from_millis(250),
            connect_timeout: Duration::from_millis(120),
        };

        // 1. 200 OK with oversized body -> Healthy immediately after status line.
        let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_port = ok_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = ok_listener.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = sock.read(&mut req).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n")
                .await;
            let junk = vec![b'z'; 65_536];
            for _ in 0..8 {
                if sock.write_all(&junk).await.is_err() {
                    break;
                }
            }
        });
        let target_ok =
            VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{ok_port}/ok")).unwrap();
        assert!(matches!(
            prober.probe(&target_ok).await,
            ProbeOutcome::Healthy {
                http_status: 200,
                ..
            }
        ));

        // 2. 503 Service Unavailable -> HttpStatus.
        let err_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err_port = err_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = err_listener.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = sock.read(&mut req).await;
            let _ = sock
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n")
                .await;
        });
        let target_503 =
            VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{err_port}/busy")).unwrap();
        assert!(matches!(
            prober.probe(&target_503).await,
            ProbeOutcome::Unhealthy {
                failure_reason: HealthFailureReason::HttpStatus,
                http_status: Some(503),
                ..
            }
        ));

        // 3. 302 Redirect -> RedirectBlocked; canary listener MUST receive 0 connections.
        let canary = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let canary_port = canary.local_addr().unwrap().port();
        let canary_hits = Arc::new(AtomicUsize::new(0));
        let canary_hits_srv = Arc::clone(&canary_hits);
        let canary_task = tokio::spawn(async move {
            while canary.accept().await.is_ok() {
                canary_hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_port = redir_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = redir_listener.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = sock.read(&mut req).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{canary_port}/secret\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let target_redir =
            VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{redir_port}/r")).unwrap();
        assert!(matches!(
            prober.probe(&target_redir).await,
            ProbeOutcome::Unhealthy {
                failure_reason: HealthFailureReason::RedirectBlocked,
                http_status: Some(302),
                ..
            }
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(canary_hits.load(Ordering::SeqCst), 0);
        canary_task.abort();

        // 4. Non-HTTP garbage -> InvalidHttpResponse.
        let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_port = bad_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = bad_listener.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = sock.read(&mut req).await;
            let _ = sock.write_all(b"SSH-2.0-OpenSSH_9.6\r\n").await;
        });
        let target_bad =
            VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{bad_port}/")).unwrap();
        assert!(matches!(
            prober.probe(&target_bad).await,
            ProbeOutcome::Unhealthy {
                failure_reason: HealthFailureReason::InvalidHttpResponse,
                ..
            }
        ));

        // 5. Silent TCP hang -> TimedOut.
        let hang_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hang_port = hang_listener.local_addr().unwrap().port();
        let hang_task = tokio::spawn(async move {
            let (_sock, _) = hang_listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let target_hang =
            VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{hang_port}/hang")).unwrap();
        assert!(matches!(
            prober.probe(&target_hang).await,
            ProbeOutcome::Unhealthy {
                failure_reason: HealthFailureReason::TimedOut,
                ..
            }
        ));
        hang_task.abort();

        // 6. `localhost` fallback from refused 127.0.0.1 to listening [::1].
        if let Ok(v6_listener) = TcpListener::bind("[::1]:0").await {
            let v6_port = v6_listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (mut sock, _) = v6_listener.accept().await.unwrap();
                let mut req = [0u8; 512];
                let _ = sock.read(&mut req).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await;
            });
            let target_v6 =
                VerifiedHealthTarget::parse(&format!("http://localhost:{v6_port}/v6")).unwrap();
            let outcome = prober.probe(&target_v6).await;
            assert!(
                matches!(
                    outcome,
                    ProbeOutcome::Healthy {
                        http_status: 204,
                        ..
                    }
                ),
                "expected localhost IPv6 fallback Healthy, got {outcome:?}"
            );
        }

        // 7. ObserverLease pauses probes when expired and resumes immediately on refresh.
        let lease = Arc::new(ObserverLease::default());
        lease.set_lease_duration_for_test(Duration::from_millis(60));
        let health_state = Arc::new(StdMutex::new(RunHealthState::new_checking()));
        let probe_calls = Arc::new(AtomicUsize::new(0));
        struct CountingProber(Arc<AtomicUsize>);
        impl super::HealthProber for CountingProber {
            fn probe<'a>(
                &'a self,
                _target: &'a VerifiedHealthTarget,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ProbeOutcome> + Send + 'a>>
            {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    ProbeOutcome::Healthy {
                        http_status: 200,
                        latency_ms: 1,
                    }
                })
            }
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let loop_handle = tokio::spawn(run_health_probe_loop(
            "http://127.0.0.1:9/health".into(),
            Arc::clone(&health_state),
            Arc::clone(&lease),
            Arc::new(CountingProber(Arc::clone(&probe_calls))),
            HealthProbeSchedule {
                initial_delay: Duration::ZERO,
                boot_interval: Duration::from_millis(25),
                steady_interval: Duration::from_millis(25),
                boot_refused_retries: 1,
            },
            cancel_rx,
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(probe_calls.load(Ordering::SeqCst), 0);
        lease.refresh();
        let deadline = Instant::now() + Duration::from_secs(1);
        while probe_calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(probe_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            health_state.lock().unwrap().to_dto().status,
            ServiceHealthStatus::Healthy
        );
        let _ = cancel_tx.send(true);
        loop_handle.await.unwrap();
    });
}

#[test]
fn windows_schannel_https_loopback_enforces_trust_san_expiry_and_zero_bytes_to_untrusted() {
    tauri::async_runtime::block_on(async {
        let probe_timeout = Duration::from_millis(2_500);
        let connect_timeout = Duration::from_millis(800);

        // 1. Valid CA + leaf with `DNS:localhost` and `IP:127.0.0.1` / `IP:::1`.
        let valid_pki = Arc::new(EphemeralPki::create(&["localhost"], true, -1, 30));

        // 1a. Trusted Test CA for `https://localhost:<port>/healthz` -> Healthy 204.
        let listener_local = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_local = listener_local.local_addr().unwrap().port();
        let rx_local = Arc::new(AtomicUsize::new(0));
        {
            let pki = Arc::clone(&valid_pki);
            let rx = Arc::clone(&rx_local);
            tokio::spawn(async move {
                let (sock, _) = listener_local.accept().await.unwrap();
                serve_one_schannel_connection(
                    sock,
                    pki,
                    b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                    rx,
                )
                .await;
            });
        }
        let target_local =
            VerifiedHealthTarget::parse(&format!("https://localhost:{port_local}/healthz"))
                .unwrap();
        let outcome_local = probe_https_loopback_schannel_with_root_store(
            &target_local,
            probe_timeout,
            connect_timeout,
            Some(valid_pki.custom_root_store()),
        )
        .await;
        assert!(
            matches!(
                outcome_local,
                ProbeOutcome::Healthy {
                    http_status: 204,
                    ..
                }
            ),
            "expected trusted localhost HTTPS Healthy 204, got {outcome_local:?}"
        );
        assert!(rx_local.load(Ordering::SeqCst) > 0);

        // 1b. Trusted Test CA for `https://127.0.0.1:<port>/healthz` (IP SAN, no SNI) -> Healthy 204.
        let listener_ip = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_ip = listener_ip.local_addr().unwrap().port();
        let rx_ip = Arc::new(AtomicUsize::new(0));
        {
            let pki = Arc::clone(&valid_pki);
            let rx = Arc::clone(&rx_ip);
            tokio::spawn(async move {
                let (sock, _) = listener_ip.accept().await.unwrap();
                serve_one_schannel_connection(
                    sock,
                    pki,
                    b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                    rx,
                )
                .await;
            });
        }
        let target_ip =
            VerifiedHealthTarget::parse(&format!("https://127.0.0.1:{port_ip}/healthz")).unwrap();
        let outcome_ip = probe_https_loopback_schannel_with_root_store(
            &target_ip,
            probe_timeout,
            connect_timeout,
            Some(valid_pki.custom_root_store()),
        )
        .await;
        assert!(
            matches!(
                outcome_ip,
                ProbeOutcome::Healthy {
                    http_status: 204,
                    ..
                }
            ),
            "expected trusted 127.0.0.1 HTTPS Healthy 204, got {outcome_ip:?}"
        );
        assert!(rx_ip.load(Ordering::SeqCst) > 0);

        // 2. Default system trust store (`None`) rejects test CA with TlsUntrusted AND sends 0 HTTP bytes!
        let listener_untrusted = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_untrusted = listener_untrusted.local_addr().unwrap().port();
        let rx_untrusted = Arc::new(AtomicUsize::new(0));
        let srv_untrusted = {
            let pki = Arc::clone(&valid_pki);
            let rx = Arc::clone(&rx_untrusted);
            tokio::spawn(async move {
                let (sock, _) = listener_untrusted.accept().await.unwrap();
                serve_one_schannel_connection(
                    sock,
                    pki,
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
                    rx,
                )
                .await;
            })
        };
        let target_untrusted =
            VerifiedHealthTarget::parse(&format!("https://localhost:{port_untrusted}/secret"))
                .unwrap();
        let outcome_untrusted = probe_https_loopback_schannel_with_root_store(
            &target_untrusted,
            probe_timeout,
            connect_timeout,
            None,
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_secs(1), srv_untrusted).await;
        assert!(
            matches!(
                outcome_untrusted,
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::TlsUntrusted,
                    ..
                }
            ),
            "expected TlsUntrusted against default system store, got {outcome_untrusted:?}"
        );
        assert_eq!(
            rx_untrusted.load(Ordering::SeqCst),
            0,
            "ZERO HTTP bytes may be transmitted before peer certificate verification succeeds"
        );

        // 3. Wrong SAN (`DNS:other.example` only) -> TlsUntrusted + 0 HTTP bytes.
        let wrong_san_pki = Arc::new(EphemeralPki::create(&["other.example"], false, -1, 30));
        let listener_san = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_san = listener_san.local_addr().unwrap().port();
        let rx_san = Arc::new(AtomicUsize::new(0));
        let srv_san = {
            let pki = Arc::clone(&wrong_san_pki);
            let rx = Arc::clone(&rx_san);
            tokio::spawn(async move {
                let (sock, _) = listener_san.accept().await.unwrap();
                serve_one_schannel_connection(
                    sock,
                    pki,
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
                    rx,
                )
                .await;
            })
        };
        let target_san =
            VerifiedHealthTarget::parse(&format!("https://localhost:{port_san}/healthz")).unwrap();
        let outcome_san = probe_https_loopback_schannel_with_root_store(
            &target_san,
            probe_timeout,
            connect_timeout,
            Some(wrong_san_pki.custom_root_store()),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_secs(1), srv_san).await;
        assert!(
            matches!(
                outcome_san,
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::TlsUntrusted,
                    ..
                }
            ),
            "expected TlsUntrusted for mismatched SAN, got {outcome_san:?}"
        );
        assert_eq!(rx_san.load(Ordering::SeqCst), 0);

        // 4. Expired leaf certificate -> TlsUntrusted + 0 HTTP bytes.
        let expired_pki = Arc::new(EphemeralPki::create(&["localhost"], true, -30, -2));
        let listener_exp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_exp = listener_exp.local_addr().unwrap().port();
        let rx_exp = Arc::new(AtomicUsize::new(0));
        let srv_exp = {
            let pki = Arc::clone(&expired_pki);
            let rx = Arc::clone(&rx_exp);
            tokio::spawn(async move {
                let (sock, _) = listener_exp.accept().await.unwrap();
                serve_one_schannel_connection(
                    sock,
                    pki,
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
                    rx,
                )
                .await;
            })
        };
        let target_exp =
            VerifiedHealthTarget::parse(&format!("https://localhost:{port_exp}/healthz")).unwrap();
        let outcome_exp = probe_https_loopback_schannel_with_root_store(
            &target_exp,
            probe_timeout,
            connect_timeout,
            Some(expired_pki.custom_root_store()),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_secs(1), srv_exp).await;
        assert!(
            matches!(
                outcome_exp,
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::TlsUntrusted,
                    ..
                }
            ),
            "expected TlsUntrusted for expired leaf cert, got {outcome_exp:?}"
        );
        assert_eq!(rx_exp.load(Ordering::SeqCst), 0);

        // 5. Plaintext TCP responder on `https://` -> TlsError.
        let listener_plain = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_plain = listener_plain.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener_plain.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
        });
        let target_plain =
            VerifiedHealthTarget::parse(&format!("https://127.0.0.1:{port_plain}/healthz"))
                .unwrap();
        let outcome_plain = probe_https_loopback_schannel_with_root_store(
            &target_plain,
            probe_timeout,
            connect_timeout,
            Some(valid_pki.custom_root_store()),
        )
        .await;
        assert!(
            matches!(
                outcome_plain,
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::TlsError,
                    ..
                }
            ),
            "expected TlsError against plaintext server, got {outcome_plain:?}"
        );

        // 6. Silent hang mid-handshake -> TimedOut.
        let listener_hang = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_hang = listener_hang.local_addr().unwrap().port();
        let hang_task = tokio::spawn(async move {
            let (_sock, _) = listener_hang.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let target_hang =
            VerifiedHealthTarget::parse(&format!("https://127.0.0.1:{port_hang}/healthz")).unwrap();
        let outcome_hang = probe_https_loopback_schannel_with_root_store(
            &target_hang,
            Duration::from_millis(250),
            Duration::from_millis(120),
            Some(valid_pki.custom_root_store()),
        )
        .await;
        hang_task.abort();
        assert!(
            matches!(
                outcome_hang,
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::TimedOut,
                    ..
                }
            ),
            "expected TimedOut on mid-handshake hang, got {outcome_hang:?}"
        );
    });
}
