use std::{
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::OnceLock,
    time::{Duration, Instant},
};

use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use windows::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY,
        HANDLE,
    },
    Security::{
        CopySid, CreateWellKnownSid, EqualSid, GetLengthSid, GetTokenInformation, PSID,
        TOKEN_QUERY, TOKEN_USER, TokenSessionId, TokenUser, WELL_KNOWN_SID_TYPE,
        WinBuiltinAdministratorsSid, WinLocalSystemSid,
    },
    Storage::FileSystem::{
        FILE_TYPE_PIPE, GetFileType, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    },
    System::{
        Pipes::{GetNamedPipeServerProcessId, GetNamedPipeServerSessionId},
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

use super::http_framing::{
    HttpBodyReader, ParsedHeaders, ProbeError, SocketScope, read_response_body, remaining_until,
    send_request_and_read_headers, validate_request_path,
};

pub const PRIMARY_DOCKER_PIPE: &str = r"\\.\pipe\docker_engine";
pub const FALLBACK_DOCKER_LINUX_PIPE: &str = r"\\.\pipe\docker_engine_linux";

const LOCAL_PIPE_PREFIX: &str = r"\\.\pipe\";
const MAX_PIPE_LEAF_BYTES: usize = 200;
const PIPE_BUSY_INITIAL_BACKOFF: Duration = Duration::from_millis(5);
const PIPE_BUSY_MAX_BACKOFF: Duration = Duration::from_millis(40);
const SYSTEM_PROCESS_PID: u32 = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedSocket {
    pub primary_pipe: String,
    pub fallback_pipe: Option<String>,
    pub scope: SocketScope,
}

enum PipeOpenFailure {
    NotFound,
    Probe(ProbeError),
}

pub fn validate_local_pipe_path(raw: &str) -> Result<String, ProbeError> {
    let Some(leaf) = raw.strip_prefix(LOCAL_PIPE_PREFIX) else {
        return Err(ProbeError::UnsupportedSocket(
            r"Docker named pipe path must be a local \\.\pipe\<name> endpoint.".to_owned(),
        ));
    };
    if leaf.is_empty()
        || leaf.len() > MAX_PIPE_LEAF_BYTES
        || leaf == "."
        || leaf == ".."
        || leaf.contains("..")
        || leaf.contains(['\\', '/', ':'])
        || leaf.chars().any(char::is_control)
    {
        return Err(ProbeError::UnsupportedSocket(
            r"Docker named pipe path must be a local \\.\pipe\<name> endpoint.".to_owned(),
        ));
    }
    Ok(raw.to_owned())
}

pub fn resolve_docker_socket() -> Result<VerifiedSocket, ProbeError> {
    resolve_docker_pipe_with(PRIMARY_DOCKER_PIPE, Some(FALLBACK_DOCKER_LINUX_PIPE))
}

pub fn resolve_docker_pipe_with(
    primary: &str,
    fallback: Option<&str>,
) -> Result<VerifiedSocket, ProbeError> {
    let primary_pipe = validate_local_pipe_path(primary)?;
    let fallback_pipe = match fallback {
        Some(path) => Some(validate_local_pipe_path(path)?),
        None => None,
    };
    Ok(VerifiedSocket {
        primary_pipe,
        fallback_pipe,
        scope: SocketScope::NamedPipe,
    })
}

pub async fn get_json_bytes(
    socket: &VerifiedSocket,
    request_path: &str,
    max_body_bytes: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProbeError> {
    let (status, body) = send_http_request(
        socket,
        "GET",
        request_path,
        "Accept: application/json\r\n",
        max_body_bytes,
        deadline,
    )
    .await?;
    if status != 200 {
        return Err(ProbeError::HttpStatus(status));
    }
    Ok(body)
}

pub async fn post_empty(
    socket: &VerifiedSocket,
    request_path: &str,
    max_body_bytes: usize,
    deadline: Instant,
) -> Result<(u16, Vec<u8>), ProbeError> {
    send_http_request(
        socket,
        "POST",
        request_path,
        "Content-Length: 0\r\nAccept: application/json\r\n",
        max_body_bytes,
        deadline,
    )
    .await
}

pub async fn open_get_stream(
    socket: &VerifiedSocket,
    request_path: &str,
    handshake_deadline: Instant,
) -> Result<(u16, HttpBodyReader), ProbeError> {
    let remaining = remaining_until(handshake_deadline)?;

    let (stream, parsed, initial_body) = tokio::time::timeout(
        remaining,
        open_http_connection(socket, "GET", request_path, "", handshake_deadline),
    )
    .await
    .map_err(|_| ProbeError::Timeout)??;

    Ok((
        parsed.status,
        HttpBodyReader::from_parts(Box::new(stream), &parsed, initial_body),
    ))
}

async fn send_http_request(
    socket: &VerifiedSocket,
    method: &str,
    request_path: &str,
    extra_headers: &str,
    max_body_bytes: usize,
    deadline: Instant,
) -> Result<(u16, Vec<u8>), ProbeError> {
    let remaining = remaining_until(deadline)?;

    tokio::time::timeout(
        remaining,
        send_http_request_inner(
            socket,
            method,
            request_path,
            extra_headers,
            max_body_bytes,
            deadline,
        ),
    )
    .await
    .map_err(|_| ProbeError::Timeout)?
}

async fn send_http_request_inner(
    socket: &VerifiedSocket,
    method: &str,
    request_path: &str,
    extra_headers: &str,
    max_body_bytes: usize,
    deadline: Instant,
) -> Result<(u16, Vec<u8>), ProbeError> {
    let (mut stream, parsed, initial_body) =
        open_http_connection(socket, method, request_path, extra_headers, deadline).await?;
    let body = read_response_body(&mut stream, &parsed, &initial_body, max_body_bytes).await?;
    Ok((parsed.status, body))
}

async fn open_http_connection(
    socket: &VerifiedSocket,
    method: &str,
    request_path: &str,
    extra_headers: &str,
    deadline: Instant,
) -> Result<(NamedPipeClient, ParsedHeaders, Vec<u8>), ProbeError> {
    validate_request_path(request_path)?;

    let mut stream = open_verified_pipe(socket, deadline).await?;
    let (parsed, initial_body) =
        send_request_and_read_headers(&mut stream, method, request_path, extra_headers).await?;
    Ok((stream, parsed, initial_body))
}

async fn open_verified_pipe(
    socket: &VerifiedSocket,
    deadline: Instant,
) -> Result<NamedPipeClient, ProbeError> {
    match open_single_pipe_with_backoff(&socket.primary_pipe, deadline).await {
        Ok(client) => Ok(client),
        Err(PipeOpenFailure::NotFound) => {
            let Some(fallback) = socket.fallback_pipe.as_deref() else {
                return Err(ProbeError::SocketMissing);
            };
            match open_single_pipe_with_backoff(fallback, deadline).await {
                Ok(client) => Ok(client),
                Err(PipeOpenFailure::NotFound) => Err(ProbeError::SocketMissing),
                Err(PipeOpenFailure::Probe(err)) => Err(err),
            }
        }
        Err(PipeOpenFailure::Probe(err)) => Err(err),
    }
}

async fn open_single_pipe_with_backoff(
    pipe_path: &str,
    deadline: Instant,
) -> Result<NamedPipeClient, PipeOpenFailure> {
    validate_local_pipe_path(pipe_path).map_err(PipeOpenFailure::Probe)?;

    let mut backoff = PIPE_BUSY_INITIAL_BACKOFF;
    loop {
        // Explicit `SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT` prevents the pipe server
        // from impersonating the client's access token even if a malicious process holds the pipe.
        let mut options = ClientOptions::new();
        options.security_qos_flags(SECURITY_IDENTIFICATION.0 | SECURITY_SQOS_PRESENT.0);

        match options.open(pipe_path) {
            Ok(client) => {
                let handle = HANDLE(client.as_raw_handle());
                verify_pipe_peer(handle).map_err(PipeOpenFailure::Probe)?;
                return Ok(client);
            }
            Err(err) => {
                let code = err.raw_os_error().map(|raw| raw as u32);
                if code == Some(ERROR_FILE_NOT_FOUND.0) {
                    return Err(PipeOpenFailure::NotFound);
                }
                if code == Some(ERROR_ACCESS_DENIED.0) {
                    return Err(PipeOpenFailure::Probe(ProbeError::PermissionDenied));
                }
                if code == Some(ERROR_PIPE_BUSY.0) {
                    let remaining = deadline
                        .checked_duration_since(Instant::now())
                        .filter(|d| !d.is_zero())
                        .ok_or(PipeOpenFailure::Probe(ProbeError::Timeout))?;
                    tokio::time::sleep(backoff.min(remaining)).await;
                    backoff = (backoff * 2).min(PIPE_BUSY_MAX_BACKOFF);
                    continue;
                }
                return Err(PipeOpenFailure::Probe(ProbeError::DaemonUnavailable));
            }
        }
    }
}

pub(crate) struct TrustedPipeSids {
    pub(crate) current_user: Vec<u8>,
    pub(crate) local_system: Vec<u8>,
    pub(crate) builtin_admins: Vec<u8>,
}

impl TrustedPipeSids {
    pub(crate) fn current() -> Option<&'static Self> {
        static SIDS: OnceLock<Option<TrustedPipeSids>> = OnceLock::new();
        SIDS.get_or_init(|| {
            let current_user = current_user_sid()?.to_vec();
            let local_system = well_known_sid_bytes(WinLocalSystemSid)?;
            let builtin_admins = well_known_sid_bytes(WinBuiltinAdministratorsSid)?;
            Some(Self {
                current_user,
                local_system,
                builtin_admins,
            })
        })
        .as_ref()
    }

    fn matches(&self, candidate_sid: &[u8]) -> bool {
        sids_equal(candidate_sid, &self.current_user)
            || sids_equal(candidate_sid, &self.local_system)
            || sids_equal(candidate_sid, &self.builtin_admins)
    }
}

pub(crate) fn verify_pipe_peer(handle: HANDLE) -> Result<(), ProbeError> {
    // SAFETY: `handle` is an open Win32 handle borrowed for read-only inspection.
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return Err(ProbeError::UnsupportedSocket(
            "Docker endpoint handle is not a Windows named pipe.".to_owned(),
        ));
    }

    let mut server_session_id: u32 = 0;
    // SAFETY: `handle` is a verified pipe handle and `server_session_id` is valid writable storage.
    unsafe { GetNamedPipeServerSessionId(handle, &mut server_session_id) }.map_err(|_| {
        ProbeError::UnsupportedSocket(
            "Could not verify the Windows named pipe server session.".to_owned(),
        )
    })?;

    let mut server_pid: u32 = 0;
    // SAFETY: `handle` is a verified pipe handle and `server_pid` is valid writable storage.
    unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) }.map_err(|_| {
        ProbeError::UnsupportedSocket(
            "Could not verify the Windows named pipe server process.".to_owned(),
        )
    })?;

    let current_session = current_process_session_id();
    let trusted_sids = TrustedPipeSids::current();
    evaluate_pipe_peer_policy(
        server_session_id,
        server_pid,
        current_session,
        || read_process_user_sid(server_pid),
        trusted_sids,
    )
}

pub(crate) fn evaluate_pipe_peer_policy<F>(
    server_session_id: u32,
    server_pid: u32,
    current_session_id: Option<u32>,
    read_server_sid: F,
    trusted_sids: Option<&TrustedPipeSids>,
) -> Result<(), ProbeError>
where
    F: FnOnce() -> Option<Vec<u8>>,
{
    // Accept Session 0 Windows services (e.g., com.docker.service / dockerd) and NT System (PID 4).
    if server_session_id == 0 || server_pid == SYSTEM_PROCESS_PID {
        return Ok(());
    }

    let Some(my_session) = current_session_id else {
        return Err(ProbeError::UnsupportedSocket(
            "Could not verify the current Windows logon session.".to_owned(),
        ));
    };
    if server_session_id != my_session {
        return Err(ProbeError::UnsupportedSocket(
            "Docker named pipe server is running in a different Windows logon session.".to_owned(),
        ));
    }

    let Some(trusted) = trusted_sids else {
        return Err(ProbeError::UnsupportedSocket(
            "Could not determine trusted Windows SIDs for named pipe verification.".to_owned(),
        ));
    };
    let Some(peer_sid) = read_server_sid() else {
        return Err(ProbeError::UnsupportedSocket(
            "Could not verify the Windows named pipe server account.".to_owned(),
        ));
    };
    if !trusted.matches(&peer_sid) {
        return Err(ProbeError::UnsupportedSocket(
            "Docker named pipe server is owned by an untrusted Windows user account.".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn current_process_session_id() -> Option<u32> {
    static SESSION: OnceLock<Option<u32>> = OnceLock::new();
    *SESSION.get_or_init(|| {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed.
        let proc_handle = unsafe { GetCurrentProcess() };
        let mut raw_token = HANDLE::default();
        // SAFETY: Opens the current process token for `TOKEN_QUERY` only.
        unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut raw_token) }.ok()?;
        // SAFETY: `OpenProcessToken` succeeded and returned an owned kernel handle.
        let token = unsafe { OwnedHandle::from_raw_handle(raw_token.0) };
        let mut session_id: u32 = 0;
        let mut returned: u32 = 0;
        // SAFETY: `session_id` is valid writable `u32` storage for `TokenSessionId`.
        unsafe {
            GetTokenInformation(
                HANDLE(token.as_raw_handle()),
                TokenSessionId,
                Some((&raw mut session_id).cast()),
                size_of::<u32>() as u32,
                &mut returned,
            )
        }
        .ok()?;
        Some(session_id)
    })
}

fn current_user_sid() -> Option<&'static [u8]> {
    static SID: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    SID.get_or_init(|| {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed.
        let proc_handle = unsafe { GetCurrentProcess() };
        read_token_user_sid(proc_handle)
    })
    .as_deref()
}

fn read_process_user_sid(pid: u32) -> Option<Vec<u8>> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Requests `PROCESS_QUERY_LIMITED_INFORMATION` only (never `PROCESS_VM_READ`).
    let raw_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    // SAFETY: `OpenProcess` succeeded and returned an owned kernel handle.
    let process = unsafe { OwnedHandle::from_raw_handle(raw_proc.0) };
    read_token_user_sid(HANDLE(process.as_raw_handle()))
}

fn read_token_user_sid(process: HANDLE) -> Option<Vec<u8>> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `process` is a valid process handle and `raw_token` receives the token handle.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw_token) }.ok()?;
    // SAFETY: `OpenProcessToken` succeeded and returned an owned kernel handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token.0) };

    let mut needed: u32 = 0;
    // SAFETY: First call queries required byte length for `TokenUser`.
    let _ = unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            None,
            0,
            &mut needed,
        )
    };
    if needed == 0 || needed as usize > 16 * 1024 {
        return None;
    }

    let words = (needed as usize).div_ceil(size_of::<u64>());
    let mut buf = vec![0u64; words];
    let byte_len = (words * size_of::<u64>()) as u32;
    // SAFETY: `buf` is 8-byte aligned and holds at least `needed` bytes for `TOKEN_USER`.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            byte_len,
            &mut needed,
        )
    }
    .ok()?;

    // SAFETY: `GetTokenInformation(TokenUser)` initializes `TOKEN_USER` at the buffer start.
    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let sid_ptr = token_user.User.Sid;
    if sid_ptr.0.is_null() {
        return None;
    }
    // SAFETY: `sid_ptr` points inside `buf` and is a valid SID returned by `GetTokenInformation`.
    let sid_len = unsafe { GetLengthSid(sid_ptr) } as usize;
    if sid_len == 0 || sid_len > 1024 {
        return None;
    }
    let mut sid_bytes = vec![0u8; sid_len];
    // SAFETY: `sid_bytes` has length `sid_len` returned by `GetLengthSid`.
    unsafe { CopySid(sid_len as u32, PSID(sid_bytes.as_mut_ptr().cast()), sid_ptr) }.ok()?;
    Some(sid_bytes)
}

pub(crate) fn well_known_sid_bytes(kind: WELL_KNOWN_SID_TYPE) -> Option<Vec<u8>> {
    let mut size: u32 = 68;
    let mut buf = vec![0u8; size as usize];
    // SAFETY: `buf` is writable storage of length `size` for `CreateWellKnownSid`.
    let result =
        unsafe { CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size) };
    if let Err(err) = result {
        if err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() || size == 0 || size > 1024 {
            return None;
        }
        buf.resize(size as usize, 0);
        // SAFETY: `buf` was resized to `size` bytes requested by `CreateWellKnownSid`.
        unsafe { CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr().cast())), &mut size) }
            .ok()?;
    }
    buf.truncate(size as usize);
    Some(buf)
}

fn sids_equal(left: &[u8], right: &[u8]) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    // SAFETY: Both slices hold copied valid self-contained Windows SIDs.
    unsafe {
        EqualSid(
            PSID(left.as_ptr().cast_mut().cast()),
            PSID(right.as_ptr().cast_mut().cast()),
        )
    }
    .is_ok()
}
