use std::{
    env, io,
    path::{Path, PathBuf},
    time::Instant,
};

use rustix::fs::{AtFlags, CWD, FileType, statat};
use rustix::io::Errno;
use tokio::net::UnixStream;

pub use super::http_framing::{
    HttpBodyReader, MAX_ACTION_ERROR_BYTES, MAX_LIST_BODY_BYTES, MAX_VERSION_OR_DETAIL_BYTES,
    ProbeError, SocketScope, action_deadline, default_deadline,
};
use super::http_framing::{
    ParsedHeaders, read_response_body, remaining_until, send_request_and_read_headers,
    validate_request_path,
};

pub const SYSTEM_DOCKER_SOCKET: &str = "/run/docker.sock";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedSocket {
    pub path: PathBuf,
    pub scope: SocketScope,
    pub expected_uid: u32,
}

pub fn resolve_docker_socket() -> Result<VerifiedSocket, ProbeError> {
    let uid = rustix::process::geteuid().as_raw();
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    resolve_docker_socket_with(Path::new(SYSTEM_DOCKER_SOCKET), runtime_dir.as_deref(), uid)
}

pub fn resolve_docker_socket_with(
    system_socket: &Path,
    runtime_dir: Option<&Path>,
    effective_uid: u32,
) -> Result<VerifiedSocket, ProbeError> {
    match statat(CWD, system_socket, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            return validate_socket_stat(
                system_socket,
                st.st_mode,
                st.st_uid,
                SocketScope::System,
                effective_uid,
            );
        }
        Err(Errno::ACCESS | Errno::PERM) => return Err(ProbeError::PermissionDenied),
        Err(Errno::NOENT | Errno::NOTDIR) => {}
        Err(_) => return Err(ProbeError::DaemonUnavailable),
    }

    if let Some(dir) = runtime_dir
        && is_safe_runtime_dir(dir, effective_uid)
    {
        let rootless = dir.join("docker.sock");
        match statat(CWD, &rootless, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                return validate_socket_stat(
                    &rootless,
                    st.st_mode,
                    st.st_uid,
                    SocketScope::Rootless,
                    effective_uid,
                );
            }
            Err(Errno::ACCESS | Errno::PERM) => return Err(ProbeError::PermissionDenied),
            Err(Errno::NOENT | Errno::NOTDIR) => return Err(ProbeError::SocketMissing),
            Err(_) => return Err(ProbeError::DaemonUnavailable),
        }
    }

    Err(ProbeError::SocketMissing)
}

fn is_safe_runtime_dir(dir: &Path, effective_uid: u32) -> bool {
    if !dir.is_absolute() || dir.as_os_str().is_empty() {
        return false;
    }
    let Ok(st) = statat(CWD, dir, AtFlags::SYMLINK_NOFOLLOW) else {
        return false;
    };
    FileType::from_raw_mode(st.st_mode) == FileType::Directory
        && st.st_uid == effective_uid
        && (st.st_mode & 0o077) == 0
}

fn validate_socket_stat(
    path: &Path,
    mode: u32,
    uid: u32,
    scope: SocketScope,
    effective_uid: u32,
) -> Result<VerifiedSocket, ProbeError> {
    let kind = FileType::from_raw_mode(mode);
    if kind == FileType::Symlink {
        return Err(ProbeError::UnsupportedSocket(
            "Docker socket is a symbolic link; compatibility shims such as Podman are not supported in Phase 4."
                .to_owned(),
        ));
    }
    if kind != FileType::Socket {
        return Err(ProbeError::UnsupportedSocket(
            "Docker socket path is not a Unix domain socket.".to_owned(),
        ));
    }
    let owner_ok = match scope {
        SocketScope::System => uid == 0 || uid == effective_uid,
        SocketScope::Rootless => uid == effective_uid,
        SocketScope::NamedPipe => false,
    };
    if !owner_ok {
        return Err(ProbeError::UnsupportedSocket(
            "Docker socket owner is not root or the current user.".to_owned(),
        ));
    }
    Ok(VerifiedSocket {
        path: path.to_path_buf(),
        scope,
        expected_uid: effective_uid,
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

async fn open_http_connection(
    socket: &VerifiedSocket,
    method: &str,
    request_path: &str,
    extra_headers: &str,
) -> Result<(UnixStream, ParsedHeaders, Vec<u8>), ProbeError> {
    validate_request_path(request_path)?;

    let mut stream = UnixStream::connect(&socket.path)
        .await
        .map_err(map_connect_error)?;
    let cred = stream
        .peer_cred()
        .map_err(|_| ProbeError::DaemonUnavailable)?;
    let peer_ok = match socket.scope {
        SocketScope::System => cred.uid() == 0 || cred.uid() == socket.expected_uid,
        SocketScope::Rootless => cred.uid() == socket.expected_uid,
        SocketScope::NamedPipe => false,
    };
    if !peer_ok {
        return Err(ProbeError::UnsupportedSocket(
            "Docker socket peer UID is not root or the current user.".to_owned(),
        ));
    }

    let (parsed, initial_body) =
        send_request_and_read_headers(&mut stream, method, request_path, extra_headers).await?;
    Ok((stream, parsed, initial_body))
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
        send_http_request_inner(socket, method, request_path, extra_headers, max_body_bytes),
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
) -> Result<(u16, Vec<u8>), ProbeError> {
    let (mut stream, parsed, initial_body) =
        open_http_connection(socket, method, request_path, extra_headers).await?;
    let body = read_response_body(&mut stream, &parsed, &initial_body, max_body_bytes).await?;
    Ok((parsed.status, body))
}

pub async fn open_get_stream(
    socket: &VerifiedSocket,
    request_path: &str,
    handshake_deadline: Instant,
) -> Result<(u16, HttpBodyReader), ProbeError> {
    let remaining = remaining_until(handshake_deadline)?;

    let (stream, parsed, initial_body) = tokio::time::timeout(
        remaining,
        open_http_connection(socket, "GET", request_path, ""),
    )
    .await
    .map_err(|_| ProbeError::Timeout)??;

    Ok((
        parsed.status,
        HttpBodyReader::from_parts(Box::new(stream), &parsed, initial_body),
    ))
}

fn map_connect_error(error: io::Error) -> ProbeError {
    match error.kind() {
        io::ErrorKind::PermissionDenied => ProbeError::PermissionDenied,
        io::ErrorKind::NotFound => ProbeError::SocketMissing,
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset => {
            ProbeError::DaemonUnavailable
        }
        _ => ProbeError::DaemonUnavailable,
    }
}
