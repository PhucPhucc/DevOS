use std::{
    ffi::c_void,
    io,
    mem::size_of,
    ptr,
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use windows::{
    Win32::{
        Foundation::{
            CERT_E_CHAINING, CERT_E_CN_NO_MATCH, CERT_E_EXPIRED, CERT_E_INVALID_NAME,
            CERT_E_INVALID_POLICY, CERT_E_MALFORMED, CERT_E_PURPOSE, CERT_E_REVOKED,
            CERT_E_UNTRUSTEDROOT, CERT_E_WRONG_USAGE, SEC_E_CERT_EXPIRED, SEC_E_CERT_UNKNOWN,
            SEC_E_INCOMPLETE_MESSAGE, SEC_E_OK, SEC_E_UNTRUSTED_ROOT, SEC_E_WRONG_PRINCIPAL,
            SEC_I_CONTEXT_EXPIRED, SEC_I_CONTINUE_NEEDED, SEC_I_RENEGOTIATE,
        },
        Security::{
            Authentication::Identity::{
                AcquireCredentialsHandleW, DecryptMessage, DeleteSecurityContext, EncryptMessage,
                FreeContextBuffer, FreeCredentialsHandle, ISC_REQ_ALLOCATE_MEMORY,
                ISC_REQ_CONFIDENTIALITY, ISC_REQ_EXTENDED_ERROR, ISC_REQ_REPLAY_DETECT,
                ISC_REQ_SEQUENCE_DETECT, ISC_REQ_STREAM, InitializeSecurityContextW,
                QueryContextAttributesW, SCH_CRED_MANUAL_CRED_VALIDATION,
                SCH_CRED_NO_DEFAULT_CREDS, SCH_CRED_REVOCATION_CHECK_CACHE_ONLY,
                SCH_USE_STRONG_CRYPTO, SCHANNEL_CRED, SCHANNEL_CRED_FLAGS, SCHANNEL_CRED_VERSION,
                SECBUFFER_APPLICATION_PROTOCOLS, SECBUFFER_DATA, SECBUFFER_EMPTY, SECBUFFER_EXTRA,
                SECBUFFER_STREAM_HEADER, SECBUFFER_STREAM_TRAILER, SECBUFFER_TOKEN,
                SECBUFFER_VERSION, SECPKG_ATTR_REMOTE_CERT_CONTEXT, SECPKG_ATTR_STREAM_SIZES,
                SECPKG_CRED_OUTBOUND, SP_PROT_TLS1_2_CLIENT, SP_PROT_TLS1_3_CLIENT, SecBuffer,
                SecBufferDesc, SecPkgContext_StreamSizes, UNISP_NAME_W,
            },
            Credentials::SecHandle,
            Cryptography::{
                AUTHTYPE_SERVER, CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL, CERT_CHAIN_CONTEXT,
                CERT_CHAIN_PARA, CERT_CHAIN_POLICY_PARA, CERT_CHAIN_POLICY_SSL,
                CERT_CHAIN_POLICY_STATUS, CERT_CONTEXT, CertFreeCertificateChain,
                CertFreeCertificateContext, CertGetCertificateChain,
                CertVerifyCertificateChainPolicy, HCERTCHAINENGINE, HTTPSPolicyCallbackData,
                HTTPSPolicyCallbackData_0,
            },
        },
    },
    core::{HRESULT, PWSTR, w},
};

use super::{
    CandidateConnectFailure, HealthFailureReason, MAX_PROBE_RESPONSE_BYTES, ProbeOutcome,
    TargetHost, VerifiedHealthTarget, classify_http_status, classify_io_connect_error,
    has_valid_http1x_prefix, parse_http_status_line,
};

const MAX_HANDSHAKE_BUFFER_BYTES: usize = 64 * 1024;
const MAX_CIPHER_BUFFER_BYTES: usize = 64 * 1024;
const SECURITY_NATIVE_DREP: u32 = 0x0000_0010;
const SCHANNEL_ALPN_HTTP11: [u8; 19] = [
    15, 0, 0, 0, // total byte length following this u32
    2, 0, 0, 0, // SecApplicationProtocolNegotiationExt_ALPN
    9, 0, // protocol list byte length
    8, b'h', b't', b't', b'p', b'/', b'1', b'.', b'1',
];

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) struct CustomRootStore(pub(super) windows::Win32::Security::Cryptography::HCERTSTORE);

// SAFETY: `HCERTSTORE` is an opaque thread-safe CryptoAPI handle kept alive by the test fixture
// across the awaited probe future.
#[cfg(test)]
unsafe impl Send for CustomRootStore {}
#[cfg(test)]
unsafe impl Sync for CustomRootStore {}

struct CredGuard {
    handle: SecHandle,
    active: bool,
}

impl CredGuard {
    fn acquire_outbound_tls() -> Result<Self, HealthFailureReason> {
        let cred = SCHANNEL_CRED {
            dwVersion: SCHANNEL_CRED_VERSION,
            grbitEnabledProtocols: SP_PROT_TLS1_2_CLIENT | SP_PROT_TLS1_3_CLIENT,
            dwFlags: SCH_CRED_NO_DEFAULT_CREDS
                | SCH_USE_STRONG_CRYPTO
                | SCH_CRED_MANUAL_CRED_VALIDATION
                | SCHANNEL_CRED_FLAGS(SCH_CRED_REVOCATION_CHECK_CACHE_ONLY),
            ..Default::default()
        };
        let mut handle = SecHandle::default();
        // SAFETY: `cred` is initialized with `SCHANNEL_CRED_VERSION` and outlives the call;
        // `handle` is freed in `Drop` via `FreeCredentialsHandle`.
        unsafe {
            AcquireCredentialsHandleW(
                None,
                UNISP_NAME_W,
                SECPKG_CRED_OUTBOUND,
                None,
                Some((&cred as *const SCHANNEL_CRED).cast()),
                None,
                None,
                &mut handle,
                None,
            )
        }
        .map_err(|_| HealthFailureReason::TlsUnavailable)?;
        Ok(Self {
            handle,
            active: true,
        })
    }
}

impl Drop for CredGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: Releases the acquired SChannel credential handle exactly once.
            unsafe {
                let _ = FreeCredentialsHandle(&self.handle);
            }
        }
    }
}

struct CtxtGuard {
    handle: SecHandle,
    active: bool,
}

impl CtxtGuard {
    fn empty() -> Self {
        Self {
            handle: SecHandle::default(),
            active: false,
        }
    }
}

impl Drop for CtxtGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: Releases the initialized SChannel security context exactly once.
            unsafe {
                let _ = DeleteSecurityContext(&self.handle);
            }
        }
    }
}

struct ContextBufferGuard(*mut c_void);

impl Drop for ContextBufferGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Frees SChannel-allocated output token buffers via `FreeContextBuffer`.
            unsafe {
                let _ = FreeContextBuffer(self.0);
            }
        }
    }
}

struct CertContextGuard(*const CERT_CONTEXT);

impl Drop for CertContextGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Releases the peer `CERT_CONTEXT` returned by `QueryContextAttributesW`.
            unsafe {
                let _ = CertFreeCertificateContext(Some(self.0));
            }
        }
    }
}

struct CertChainGuard(*const CERT_CHAIN_CONTEXT);

impl Drop for CertChainGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Releases the chain context returned by `CertGetCertificateChain`.
            unsafe {
                CertFreeCertificateChain(self.0);
            }
        }
    }
}

#[cfg(test)]
struct ChainEngineGuard(HCERTCHAINENGINE);

#[cfg(test)]
impl Drop for ChainEngineGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Releases the custom chain engine created by `CertCreateCertificateChainEngine`.
            unsafe {
                windows::Win32::Security::Cryptography::CertFreeCertificateChainEngine(Some(
                    self.0,
                ));
            }
        }
    }
}

pub(super) async fn probe_https_loopback_schannel(
    target: &VerifiedHealthTarget,
    probe_timeout: Duration,
    connect_timeout: Duration,
) -> ProbeOutcome {
    probe_https_loopback_schannel_inner(
        target,
        probe_timeout,
        connect_timeout,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
pub(super) async fn probe_https_loopback_schannel_with_root_store(
    target: &VerifiedHealthTarget,
    probe_timeout: Duration,
    connect_timeout: Duration,
    custom_root_store: Option<CustomRootStore>,
) -> ProbeOutcome {
    probe_https_loopback_schannel_inner(target, probe_timeout, connect_timeout, custom_root_store)
        .await
}

async fn probe_https_loopback_schannel_inner(
    target: &VerifiedHealthTarget,
    probe_timeout: Duration,
    connect_timeout: Duration,
    #[cfg(test)] custom_root_store: Option<CustomRootStore>,
) -> ProbeOutcome {
    let started = Instant::now();
    let total_deadline = tokio::time::Instant::from_std(started + probe_timeout);
    let mut saw_refused = false;
    let mut saw_timeout = false;

    for (index, &addr) in target.addrs.iter().enumerate() {
        assert!(
            addr.ip().is_loopback(),
            "HTTPS health prober attempted non-loopback socket address"
        );
        let now = tokio::time::Instant::now();
        if now >= total_deadline {
            return ProbeOutcome::unhealthy(
                HealthFailureReason::TimedOut,
                None,
                Some(started.elapsed().as_millis() as u64),
            );
        }
        let remaining = total_deadline.saturating_duration_since(now);
        let candidate_budget = if index + 1 < target.addrs.len() {
            remaining.min(connect_timeout)
        } else {
            remaining
        };

        let stream = match tokio::time::timeout(candidate_budget, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => match classify_io_connect_error(&err) {
                CandidateConnectFailure::Refused => {
                    saw_refused = true;
                    continue;
                }
                CandidateConnectFailure::UnreachableFamily => {
                    continue;
                }
                CandidateConnectFailure::TimedOut => {
                    saw_timeout = true;
                    continue;
                }
                CandidateConnectFailure::Failed => {
                    if index + 1 < target.addrs.len() {
                        continue;
                    }
                    return ProbeOutcome::unhealthy(
                        if saw_refused {
                            HealthFailureReason::ConnectionRefused
                        } else {
                            HealthFailureReason::ConnectionFailed
                        },
                        None,
                        Some(started.elapsed().as_millis() as u64),
                    );
                }
            },
            Err(_) => {
                saw_timeout = true;
                if index + 1 < target.addrs.len() {
                    continue;
                }
                return ProbeOutcome::unhealthy(
                    HealthFailureReason::TimedOut,
                    None,
                    Some(started.elapsed().as_millis() as u64),
                );
            }
        };

        let _ = stream.set_nodelay(true);
        let io_result = tokio::time::timeout_at(
            total_deadline,
            exchange_https_over_schannel(
                stream,
                target,
                #[cfg(test)]
                custom_root_store,
            ),
        )
        .await;

        let latency_ms = started.elapsed().as_millis() as u64;
        return match io_result {
            Ok(Ok(status_code)) => classify_http_status(status_code, latency_ms),
            Ok(Err(reason)) => ProbeOutcome::unhealthy(reason, None, Some(latency_ms)),
            Err(_) => {
                ProbeOutcome::unhealthy(HealthFailureReason::TimedOut, None, Some(latency_ms))
            }
        };
    }

    let latency_ms = started.elapsed().as_millis() as u64;
    let reason = if saw_refused {
        HealthFailureReason::ConnectionRefused
    } else if saw_timeout {
        HealthFailureReason::TimedOut
    } else {
        HealthFailureReason::ConnectionFailed
    };
    ProbeOutcome::unhealthy(reason, None, Some(latency_ms))
}

fn sni_target_name(host: TargetHost) -> Option<*const u16> {
    match host {
        // RFC 6066 §3: send SNI HostName for `localhost`, omit for IP literals.
        TargetHost::Localhost => Some(w!("localhost").as_ptr()),
        TargetHost::Ipv4Loopback | TargetHost::Ipv6Loopback => None,
    }
}

fn ssl_policy_server_name_wide(host: TargetHost) -> Vec<u16> {
    let text = match host {
        TargetHost::Localhost => "localhost",
        TargetHost::Ipv4Loopback => "127.0.0.1",
        TargetHost::Ipv6Loopback => "::1",
    };
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    wide
}

fn classify_schannel_hresult(hr: HRESULT) -> HealthFailureReason {
    if hr == SEC_E_UNTRUSTED_ROOT
        || hr == SEC_E_CERT_EXPIRED
        || hr == SEC_E_WRONG_PRINCIPAL
        || hr == SEC_E_CERT_UNKNOWN
        || hr == CERT_E_UNTRUSTEDROOT
        || hr == CERT_E_EXPIRED
        || hr == CERT_E_CN_NO_MATCH
        || hr == CERT_E_INVALID_NAME
        || hr == CERT_E_WRONG_USAGE
        || hr == CERT_E_PURPOSE
        || hr == CERT_E_CHAINING
        || hr == CERT_E_REVOKED
        || hr == CERT_E_INVALID_POLICY
        || hr == CERT_E_MALFORMED
    {
        HealthFailureReason::TlsUntrusted
    } else {
        HealthFailureReason::TlsError
    }
}

fn classify_tls_io_error(err: &io::Error) -> HealthFailureReason {
    if err.kind() == io::ErrorKind::TimedOut {
        HealthFailureReason::TimedOut
    } else {
        HealthFailureReason::TlsError
    }
}

fn verify_peer_certificate(
    ctxt: &SecHandle,
    host: TargetHost,
    #[cfg(test)] custom_root_store: Option<CustomRootStore>,
) -> Result<(), HealthFailureReason> {
    let mut cert_ptr: *const CERT_CONTEXT = ptr::null();
    // SAFETY: `ctxt` is a completed SChannel context; `SECPKG_ATTR_REMOTE_CERT_CONTEXT` writes a
    // `*const CERT_CONTEXT` freed by `CertContextGuard`.
    unsafe {
        QueryContextAttributesW(
            ctxt,
            SECPKG_ATTR_REMOTE_CERT_CONTEXT,
            (&mut cert_ptr as *mut *const CERT_CONTEXT).cast(),
        )
    }
    .map_err(|_| HealthFailureReason::TlsUntrusted)?;
    if cert_ptr.is_null() {
        return Err(HealthFailureReason::TlsUntrusted);
    }
    let _cert_guard = CertContextGuard(cert_ptr);

    #[cfg(test)]
    let _custom_engine: Option<ChainEngineGuard>;
    #[cfg(test)]
    let engine_opt = if let Some(store) = custom_root_store {
        use windows::Win32::Security::Cryptography::{
            CERT_CHAIN_ENGINE_CONFIG, CertCreateCertificateChainEngine,
        };
        let config = CERT_CHAIN_ENGINE_CONFIG {
            cbSize: size_of::<CERT_CHAIN_ENGINE_CONFIG>() as u32,
            hExclusiveRoot: store.0,
            dwFlags: CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL,
            ..Default::default()
        };
        let mut engine = HCERTCHAINENGINE::default();
        // SAFETY: `config` and `store.0` are valid for the duration of this call; freed by `ChainEngineGuard`.
        unsafe { CertCreateCertificateChainEngine(&config, &mut engine) }
            .map_err(|_| HealthFailureReason::TlsError)?;
        let guard = ChainEngineGuard(engine);
        let handle = guard.0;
        _custom_engine = Some(guard);
        Some(handle)
    } else {
        _custom_engine = None;
        None
    };
    #[cfg(not(test))]
    let engine_opt: Option<HCERTCHAINENGINE> = None;

    // SAFETY: `cert_ptr` is non-null and valid while `_cert_guard` is alive.
    let additional_store = unsafe { (*cert_ptr).hCertStore };
    let additional_store_opt = (!additional_store.is_invalid()).then_some(additional_store);
    let chain_para = CERT_CHAIN_PARA {
        cbSize: size_of::<CERT_CHAIN_PARA>() as u32,
        ..Default::default()
    };
    let mut chain_ctx: *mut CERT_CHAIN_CONTEXT = ptr::null_mut();
    // SAFETY: Cache-only offline certificate chain verification (never fetches remote AIA/OCSP).
    unsafe {
        CertGetCertificateChain(
            engine_opt,
            cert_ptr,
            None,
            additional_store_opt,
            &chain_para,
            CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL,
            None,
            &mut chain_ctx,
        )
    }
    .map_err(|_| HealthFailureReason::TlsUntrusted)?;
    if chain_ctx.is_null() {
        return Err(HealthFailureReason::TlsUntrusted);
    }
    let _chain_guard = CertChainGuard(chain_ctx);

    let mut server_name = ssl_policy_server_name_wide(host);
    let mut ssl_para = HTTPSPolicyCallbackData {
        Anonymous: HTTPSPolicyCallbackData_0 {
            cbStruct: size_of::<HTTPSPolicyCallbackData>() as u32,
        },
        dwAuthType: AUTHTYPE_SERVER,
        fdwChecks: 0,
        pwszServerName: PWSTR(server_name.as_mut_ptr()),
    };
    let policy_para = CERT_CHAIN_POLICY_PARA {
        cbSize: size_of::<CERT_CHAIN_POLICY_PARA>() as u32,
        pvExtraPolicyPara: (&mut ssl_para as *mut HTTPSPolicyCallbackData).cast(),
        ..Default::default()
    };
    let mut policy_status = CERT_CHAIN_POLICY_STATUS {
        cbSize: size_of::<CERT_CHAIN_POLICY_STATUS>() as u32,
        ..Default::default()
    };

    // SAFETY: Verifies SSL server certificate chain, validity dates, EKU, and hostname/IP SAN match.
    let policy_ok = unsafe {
        CertVerifyCertificateChainPolicy(
            CERT_CHAIN_POLICY_SSL,
            chain_ctx,
            &policy_para,
            &mut policy_status,
        )
    };
    if !policy_ok.as_bool() || policy_status.dwError != 0 {
        return Err(HealthFailureReason::TlsUntrusted);
    }
    Ok(())
}

fn schannel_flags() -> windows::Win32::Security::Authentication::Identity::ISC_REQ_FLAGS {
    ISC_REQ_SEQUENCE_DETECT
        | ISC_REQ_REPLAY_DETECT
        | ISC_REQ_CONFIDENTIALITY
        | ISC_REQ_EXTENDED_ERROR
        | ISC_REQ_ALLOCATE_MEMORY
        | ISC_REQ_STREAM
}

fn start_client_hello(
    cred: &CredGuard,
    ctxt: &mut CtxtGuard,
    host: TargetHost,
) -> Result<(HRESULT, Vec<u8>), HealthFailureReason> {
    let target_name = sni_target_name(host);
    let mut alpn_bytes = SCHANNEL_ALPN_HTTP11;
    let mut alpn_buf = [SecBuffer {
        cbBuffer: alpn_bytes.len() as u32,
        BufferType: SECBUFFER_APPLICATION_PROTOCOLS,
        pvBuffer: alpn_bytes.as_mut_ptr().cast(),
    }];
    let alpn_desc = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: alpn_buf.len() as u32,
        pBuffers: alpn_buf.as_mut_ptr(),
    };
    let mut out_buf = [SecBuffer {
        cbBuffer: 0,
        BufferType: SECBUFFER_TOKEN,
        pvBuffer: ptr::null_mut(),
    }];
    let mut out_desc = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: out_buf.len() as u32,
        pBuffers: out_buf.as_mut_ptr(),
    };
    let mut out_attrs = 0u32;

    // SAFETY: Initiates the SChannel TLS ClientHello with ALPN `http/1.1` and optional SNI.
    let status = unsafe {
        InitializeSecurityContextW(
            Some(&cred.handle),
            None,
            target_name,
            schannel_flags(),
            0,
            SECURITY_NATIVE_DREP,
            Some(&alpn_desc),
            0,
            Some(&mut ctxt.handle),
            Some(&mut out_desc),
            &mut out_attrs,
            None,
        )
    };
    if status == SEC_E_OK || status == SEC_I_CONTINUE_NEEDED {
        ctxt.active = true;
    }

    let token = {
        let _guard = ContextBufferGuard(out_buf[0].pvBuffer);
        if !out_buf[0].pvBuffer.is_null() && out_buf[0].cbBuffer > 0 {
            // SAFETY: SChannel populated `pvBuffer` with `cbBuffer` bytes.
            unsafe {
                std::slice::from_raw_parts(
                    out_buf[0].pvBuffer as *const u8,
                    out_buf[0].cbBuffer as usize,
                )
                .to_vec()
            }
        } else {
            Vec::new()
        }
    };

    if status != SEC_E_OK && status != SEC_I_CONTINUE_NEEDED {
        return Err(classify_schannel_hresult(status));
    }
    Ok((status, token))
}

fn step_client_handshake(
    cred: &CredGuard,
    ctxt: &CtxtGuard,
    host: TargetHost,
    cipher_buf: &mut Vec<u8>,
) -> Result<(HRESULT, Vec<u8>), HealthFailureReason> {
    let target_name = sni_target_name(host);
    let mut in_bufs = [
        SecBuffer {
            cbBuffer: cipher_buf.len() as u32,
            BufferType: SECBUFFER_TOKEN,
            pvBuffer: if cipher_buf.is_empty() {
                ptr::null_mut()
            } else {
                cipher_buf.as_mut_ptr().cast()
            },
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
    let mut step_out = [SecBuffer {
        cbBuffer: 0,
        BufferType: SECBUFFER_TOKEN,
        pvBuffer: ptr::null_mut(),
    }];
    let mut step_out_desc = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: step_out.len() as u32,
        pBuffers: step_out.as_mut_ptr(),
    };
    let mut step_attrs = 0u32;

    // SAFETY: Advances the SChannel client handshake with buffered ciphertext.
    let status = unsafe {
        InitializeSecurityContextW(
            Some(&cred.handle),
            Some(&ctxt.handle),
            target_name,
            schannel_flags(),
            0,
            SECURITY_NATIVE_DREP,
            Some(&in_desc),
            0,
            None,
            Some(&mut step_out_desc),
            &mut step_attrs,
            None,
        )
    };
    let token = {
        let _guard = ContextBufferGuard(step_out[0].pvBuffer);
        if !step_out[0].pvBuffer.is_null() && step_out[0].cbBuffer > 0 {
            // SAFETY: SChannel populated `pvBuffer` with `cbBuffer` bytes.
            unsafe {
                std::slice::from_raw_parts(
                    step_out[0].pvBuffer as *const u8,
                    step_out[0].cbBuffer as usize,
                )
                .to_vec()
            }
        } else {
            Vec::new()
        }
    };

    if status == SEC_E_INCOMPLETE_MESSAGE {
        return Ok((status, token));
    }
    if status != SEC_E_OK && status != SEC_I_CONTINUE_NEEDED {
        return Err(classify_schannel_hresult(status));
    }
    if in_bufs[1].BufferType == SECBUFFER_EXTRA && in_bufs[1].cbBuffer > 0 {
        let extra = in_bufs[1].cbBuffer as usize;
        let keep_start = cipher_buf.len().saturating_sub(extra);
        cipher_buf.drain(..keep_start);
    } else {
        cipher_buf.clear();
    }
    Ok((status, token))
}

fn encrypt_request_records(
    ctxt: &CtxtGuard,
    request_bytes: &[u8],
) -> Result<Vec<u8>, HealthFailureReason> {
    let mut stream_sizes = SecPkgContext_StreamSizes::default();
    // SAFETY: Queries TLS record header/trailer/max-message sizes for `EncryptMessage`.
    unsafe {
        QueryContextAttributesW(
            &ctxt.handle,
            SECPKG_ATTR_STREAM_SIZES,
            (&mut stream_sizes as *mut SecPkgContext_StreamSizes).cast(),
        )
    }
    .map_err(|_| HealthFailureReason::TlsError)?;

    let max_msg = (stream_sizes.cbMaximumMessage as usize).max(1);
    let header_len = stream_sizes.cbHeader as usize;
    let trailer_len = stream_sizes.cbTrailer as usize;
    let mut out = Vec::with_capacity(request_bytes.len() + header_len + trailer_len);
    for chunk in request_bytes.chunks(max_msg) {
        let mut record = vec![0u8; header_len + chunk.len() + trailer_len];
        record[header_len..header_len + chunk.len()].copy_from_slice(chunk);
        let mut enc_bufs = [
            SecBuffer {
                cbBuffer: stream_sizes.cbHeader,
                BufferType: SECBUFFER_STREAM_HEADER,
                pvBuffer: record.as_mut_ptr().cast(),
            },
            SecBuffer {
                cbBuffer: chunk.len() as u32,
                BufferType: SECBUFFER_DATA,
                pvBuffer: record[header_len..].as_mut_ptr().cast(),
            },
            SecBuffer {
                cbBuffer: stream_sizes.cbTrailer,
                BufferType: SECBUFFER_STREAM_TRAILER,
                pvBuffer: record[header_len + chunk.len()..].as_mut_ptr().cast(),
            },
            SecBuffer {
                cbBuffer: 0,
                BufferType: SECBUFFER_EMPTY,
                pvBuffer: ptr::null_mut(),
            },
        ];
        let enc_desc = SecBufferDesc {
            ulVersion: SECBUFFER_VERSION,
            cBuffers: enc_bufs.len() as u32,
            pBuffers: enc_bufs.as_mut_ptr(),
        };
        // SAFETY: Encrypts the chunk in-place within `record` using SChannel stream buffers.
        let enc_status = unsafe { EncryptMessage(&ctxt.handle, 0, &enc_desc, 0) };
        if enc_status != SEC_E_OK {
            return Err(HealthFailureReason::TlsError);
        }
        let total_len = enc_bufs[0].cbBuffer as usize
            + enc_bufs[1].cbBuffer as usize
            + enc_bufs[2].cbBuffer as usize;
        out.extend_from_slice(&record[..total_len]);
    }
    Ok(out)
}

enum DecryptStep {
    NeedMore,
    Data,
    Closed,
    RenegotiateToken(Vec<u8>),
}

fn decrypt_one_record(
    cred: &CredGuard,
    ctxt: &CtxtGuard,
    host: TargetHost,
    cipher_buf: &mut Vec<u8>,
    plain_buf: &mut Vec<u8>,
) -> Result<DecryptStep, HealthFailureReason> {
    let mut dec_bufs = [
        SecBuffer {
            cbBuffer: cipher_buf.len() as u32,
            BufferType: SECBUFFER_DATA,
            pvBuffer: cipher_buf.as_mut_ptr().cast(),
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
    let dec_desc = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: dec_bufs.len() as u32,
        pBuffers: dec_bufs.as_mut_ptr(),
    };
    // SAFETY: Decrypts one TLS record in-place inside `cipher_buf`.
    let dec_status = unsafe { DecryptMessage(&ctxt.handle, &dec_desc, 0, None) };
    match dec_status {
        SEC_E_INCOMPLETE_MESSAGE => Ok(DecryptStep::NeedMore),
        SEC_E_OK => {
            let mut extra_len = 0usize;
            for buf in &dec_bufs {
                if buf.BufferType == SECBUFFER_DATA && !buf.pvBuffer.is_null() && buf.cbBuffer > 0 {
                    // SAFETY: `pvBuffer` points within `cipher_buf` with `cbBuffer` decrypted bytes.
                    let slice = unsafe {
                        std::slice::from_raw_parts(buf.pvBuffer as *const u8, buf.cbBuffer as usize)
                    };
                    let remaining_cap = MAX_PROBE_RESPONSE_BYTES.saturating_sub(plain_buf.len());
                    let take = slice.len().min(remaining_cap);
                    plain_buf.extend_from_slice(&slice[..take]);
                } else if buf.BufferType == SECBUFFER_EXTRA && buf.cbBuffer > 0 {
                    extra_len = buf.cbBuffer as usize;
                }
            }
            if extra_len > 0 {
                let keep_start = cipher_buf.len().saturating_sub(extra_len);
                cipher_buf.drain(..keep_start);
            } else {
                cipher_buf.clear();
            }
            Ok(DecryptStep::Data)
        }
        SEC_I_CONTEXT_EXPIRED => Ok(DecryptStep::Closed),
        SEC_I_RENEGOTIATE => {
            let extra_len = dec_bufs
                .iter()
                .find(|b| b.BufferType == SECBUFFER_EXTRA)
                .map(|b| b.cbBuffer as usize)
                .unwrap_or(0);
            if extra_len > 0 {
                let keep_start = cipher_buf.len().saturating_sub(extra_len);
                cipher_buf.drain(..keep_start);
            } else {
                cipher_buf.clear();
            }
            let (_re_status, token) = step_client_handshake(cred, ctxt, host, cipher_buf)?;
            Ok(DecryptStep::RenegotiateToken(token))
        }
        other => Err(classify_schannel_hresult(other)),
    }
}

async fn exchange_https_over_schannel(
    mut stream: TcpStream,
    target: &VerifiedHealthTarget,
    #[cfg(test)] custom_root_store: Option<CustomRootStore>,
) -> Result<u16, HealthFailureReason> {
    let cred = CredGuard::acquire_outbound_tls()?;
    let mut ctxt = CtxtGuard::empty();

    let (mut status, first_token) = start_client_hello(&cred, &mut ctxt, target.host)?;
    if !first_token.is_empty() {
        stream
            .write_all(&first_token)
            .await
            .map_err(|e| classify_tls_io_error(&e))?;
        stream
            .flush()
            .await
            .map_err(|e| classify_tls_io_error(&e))?;
    }

    let mut cipher_buf = Vec::with_capacity(8_192);
    let mut read_scratch = [0u8; 4_096];

    while status == SEC_I_CONTINUE_NEEDED || status == SEC_E_INCOMPLETE_MESSAGE {
        if cipher_buf.len() >= MAX_HANDSHAKE_BUFFER_BYTES {
            return Err(HealthFailureReason::TlsError);
        }
        let max_read = read_scratch
            .len()
            .min(MAX_HANDSHAKE_BUFFER_BYTES - cipher_buf.len());
        let n = stream
            .read(&mut read_scratch[..max_read])
            .await
            .map_err(|e| classify_tls_io_error(&e))?;
        if n == 0 {
            return Err(HealthFailureReason::TlsError);
        }
        cipher_buf.extend_from_slice(&read_scratch[..n]);

        loop {
            let (next_status, token_to_send) =
                step_client_handshake(&cred, &ctxt, target.host, &mut cipher_buf)?;
            status = next_status;
            if status == SEC_E_INCOMPLETE_MESSAGE {
                break;
            }
            if !token_to_send.is_empty() {
                stream
                    .write_all(&token_to_send)
                    .await
                    .map_err(|e| classify_tls_io_error(&e))?;
                stream
                    .flush()
                    .await
                    .map_err(|e| classify_tls_io_error(&e))?;
            }
            if status == SEC_E_OK || cipher_buf.is_empty() {
                break;
            }
        }
    }

    // Strictly verify peer certificate chain & hostname/IP SAN BEFORE sending any HTTP bytes.
    verify_peer_certificate(
        &ctxt.handle,
        target.host,
        #[cfg(test)]
        custom_root_store,
    )?;

    let encrypted_request = encrypt_request_records(&ctxt, &target.request_bytes)?;
    stream
        .write_all(&encrypted_request)
        .await
        .map_err(|e| classify_tls_io_error(&e))?;
    stream
        .flush()
        .await
        .map_err(|e| classify_tls_io_error(&e))?;

    let mut plain_buf = Vec::with_capacity(256);
    loop {
        if let Some(newline_pos) = plain_buf.iter().position(|&b| b == b'\n') {
            return parse_http_status_line(&plain_buf[..=newline_pos])
                .ok_or(HealthFailureReason::InvalidHttpResponse);
        }
        if plain_buf.len() >= 9 && !has_valid_http1x_prefix(&plain_buf) {
            return Err(HealthFailureReason::InvalidHttpResponse);
        }
        if plain_buf.len() >= MAX_PROBE_RESPONSE_BYTES {
            return Err(HealthFailureReason::InvalidHttpResponse);
        }

        let need_more_bytes = if cipher_buf.is_empty() {
            true
        } else {
            match decrypt_one_record(&cred, &ctxt, target.host, &mut cipher_buf, &mut plain_buf)? {
                DecryptStep::NeedMore => true,
                DecryptStep::Data => false,
                DecryptStep::Closed => {
                    return parse_http_status_line(&plain_buf)
                        .ok_or(HealthFailureReason::InvalidHttpResponse);
                }
                DecryptStep::RenegotiateToken(token) => {
                    if !token.is_empty() {
                        stream
                            .write_all(&token)
                            .await
                            .map_err(|e| classify_tls_io_error(&e))?;
                        stream
                            .flush()
                            .await
                            .map_err(|e| classify_tls_io_error(&e))?;
                    }
                    false
                }
            }
        };

        if need_more_bytes {
            if cipher_buf.len() >= MAX_CIPHER_BUFFER_BYTES {
                return Err(HealthFailureReason::InvalidHttpResponse);
            }
            let max_read = read_scratch
                .len()
                .min(MAX_CIPHER_BUFFER_BYTES - cipher_buf.len());
            let n = stream
                .read(&mut read_scratch[..max_read])
                .await
                .map_err(|e| classify_tls_io_error(&e))?;
            if n == 0 {
                return parse_http_status_line(&plain_buf)
                    .ok_or(HealthFailureReason::InvalidHttpResponse);
            }
            cipher_buf.extend_from_slice(&read_scratch[..n]);
        }
    }
}
