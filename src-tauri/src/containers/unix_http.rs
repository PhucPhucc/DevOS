use std::{
    env, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rustix::fs::{AtFlags, CWD, FileType, statat};
use rustix::io::Errno;
use serde::Serialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

pub const SYSTEM_DOCKER_SOCKET: &str = "/run/docker.sock";
const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_VERSION_OR_DETAIL_BYTES: usize = 512 * 1024;
pub const MAX_LIST_BODY_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_ACTION_ERROR_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SocketScope {
    System,
    Rootless,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedSocket {
    pub path: PathBuf,
    pub scope: SocketScope,
    pub expected_uid: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProbeError {
    SocketMissing,
    PermissionDenied,
    DaemonUnavailable,
    UnsupportedSocket(String),
    Timeout,
    ProtocolError(String),
    HttpStatus(u16),
    NotFound,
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
    if !request_path.starts_with('/') || request_path.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(ProbeError::ProtocolError(
            "Invalid Docker request path.".to_owned(),
        ));
    }

    let mut stream = UnixStream::connect(&socket.path)
        .await
        .map_err(map_connect_error)?;
    let cred = stream
        .peer_cred()
        .map_err(|_| ProbeError::DaemonUnavailable)?;
    let peer_ok = match socket.scope {
        SocketScope::System => cred.uid() == 0 || cred.uid() == socket.expected_uid,
        SocketScope::Rootless => cred.uid() == socket.expected_uid,
    };
    if !peer_ok {
        return Err(ProbeError::UnsupportedSocket(
            "Docker socket peer UID is not root or the current user.".to_owned(),
        ));
    }

    let request = format!(
        "{method} {request_path} HTTP/1.1\r\nHost: localhost\r\n{extra_headers}Connection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|_| ProbeError::DaemonUnavailable)?;

    let mut raw = Vec::with_capacity(4096);
    let mut temp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HEADER_BYTES {
            return Err(ProbeError::ProtocolError(
                "Docker HTTP response headers exceeded 16 KiB.".to_owned(),
            ));
        }
        let read = stream
            .read(&mut temp)
            .await
            .map_err(|_| ProbeError::DaemonUnavailable)?;
        if read == 0 {
            return Err(ProbeError::ProtocolError(
                "Docker socket closed before sending complete HTTP headers.".to_owned(),
            ));
        }
        let allowed = MAX_HEADER_BYTES - raw.len();
        if read > allowed {
            raw.extend_from_slice(&temp[..allowed]);
            if find_header_end(&raw).is_none() {
                return Err(ProbeError::ProtocolError(
                    "Docker HTTP response headers exceeded 16 KiB.".to_owned(),
                ));
            }
            break find_header_end(&raw).expect("checked above");
        }
        raw.extend_from_slice(&temp[..read]);
    };

    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| ProbeError::ProtocolError("Invalid UTF-8 in Docker HTTP headers.".into()))?;
    let parsed = parse_headers(header_text)?;
    if parsed.status == 404 {
        return Err(ProbeError::NotFound);
    }
    if parsed.status != 304 && (300..400).contains(&parsed.status) {
        return Err(ProbeError::ProtocolError(
            "Unexpected HTTP redirect from Docker socket.".to_owned(),
        ));
    }
    let initial_body = raw.split_off(header_end + 4);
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
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(ProbeError::Timeout)?;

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
    if parsed.status == 204 || parsed.status == 304 {
        return Ok((parsed.status, Vec::new()));
    }

    let body = if parsed.chunked {
        read_chunked_body(&mut stream, &initial_body, max_body_bytes).await?
    } else if let Some(content_len) = parsed.content_length {
        read_exact_length_body(&mut stream, &initial_body, content_len, max_body_bytes).await?
    } else {
        read_eof_body(&mut stream, &initial_body, max_body_bytes).await?
    };
    Ok((parsed.status, body))
}

#[derive(Debug)]
enum BodyStreamMode {
    Empty,
    ContentLength {
        remaining: usize,
    },
    UntilEof,
    Chunked {
        remaining_in_chunk: usize,
        need_trailing_crlf: bool,
        eof: bool,
    },
}

pub struct HttpBodyReader {
    stream: UnixStream,
    mode: BodyStreamMode,
    pending: Vec<u8>,
}

impl HttpBodyReader {
    fn from_parts(stream: UnixStream, parsed: &ParsedHeaders, initial_body: Vec<u8>) -> Self {
        let mode = if parsed.status == 204 || parsed.status == 304 {
            BodyStreamMode::Empty
        } else if parsed.chunked {
            BodyStreamMode::Chunked {
                remaining_in_chunk: 0,
                need_trailing_crlf: false,
                eof: false,
            }
        } else if let Some(content_len) = parsed.content_length {
            BodyStreamMode::ContentLength {
                remaining: content_len,
            }
        } else {
            BodyStreamMode::UntilEof
        };
        Self {
            stream,
            mode,
            pending: initial_body,
        }
    }

    pub async fn next_body_bytes(
        &mut self,
        max_read: usize,
    ) -> Result<Option<Vec<u8>>, ProbeError> {
        let cap = max_read.clamp(1, 64 * 1024);
        match &mut self.mode {
            BodyStreamMode::Empty => Ok(None),
            BodyStreamMode::ContentLength { remaining } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                let take = (*remaining).min(cap);
                if !self.pending.is_empty() {
                    let n = self.pending.len().min(take);
                    let out: Vec<u8> = self.pending.drain(..n).collect();
                    *remaining -= n;
                    return Ok(Some(out));
                }
                let mut buf = vec![0u8; take];
                let read = self
                    .stream
                    .read(&mut buf)
                    .await
                    .map_err(|_| ProbeError::DaemonUnavailable)?;
                if read == 0 {
                    return Err(ProbeError::ProtocolError(
                        "Docker socket closed before sending full body.".to_owned(),
                    ));
                }
                buf.truncate(read);
                *remaining -= read;
                Ok(Some(buf))
            }
            BodyStreamMode::UntilEof => {
                if !self.pending.is_empty() {
                    let n = self.pending.len().min(cap);
                    let out: Vec<u8> = self.pending.drain(..n).collect();
                    return Ok(Some(out));
                }
                let mut buf = vec![0u8; cap];
                let read = self
                    .stream
                    .read(&mut buf)
                    .await
                    .map_err(|_| ProbeError::DaemonUnavailable)?;
                if read == 0 {
                    return Ok(None);
                }
                buf.truncate(read);
                Ok(Some(buf))
            }
            BodyStreamMode::Chunked {
                remaining_in_chunk,
                need_trailing_crlf,
                eof,
            } => {
                let mut scratch = [0u8; 8192];
                if *eof {
                    return Ok(None);
                }
                if *need_trailing_crlf {
                    while self.pending.len() < 2 {
                        let read = self
                            .stream
                            .read(&mut scratch)
                            .await
                            .map_err(|_| ProbeError::DaemonUnavailable)?;
                        if read == 0 {
                            return Err(ProbeError::ProtocolError(
                                "Docker socket closed mid-chunk payload.".to_owned(),
                            ));
                        }
                        self.pending.extend_from_slice(&scratch[..read]);
                    }
                    if &self.pending[..2] != b"\r\n" {
                        return Err(ProbeError::ProtocolError(
                            "Missing CRLF after HTTP chunk.".to_owned(),
                        ));
                    }
                    self.pending.drain(..2);
                    *need_trailing_crlf = false;
                }

                if *remaining_in_chunk == 0 {
                    let line_end = loop {
                        if let Some(pos) = self.pending.windows(2).position(|w| w == b"\r\n") {
                            break pos;
                        }
                        if self.pending.len() > 256 {
                            return Err(ProbeError::ProtocolError(
                                "Invalid HTTP chunk header.".to_owned(),
                            ));
                        }
                        let read = self
                            .stream
                            .read(&mut scratch)
                            .await
                            .map_err(|_| ProbeError::DaemonUnavailable)?;
                        if read == 0 {
                            return Err(ProbeError::ProtocolError(
                                "Docker socket closed mid-chunk header.".to_owned(),
                            ));
                        }
                        self.pending.extend_from_slice(&scratch[..read]);
                    };
                    let chunk_size = parse_chunk_size_line(&self.pending[..line_end])?;
                    self.pending.drain(..line_end + 2);
                    if chunk_size == 0 {
                        *eof = true;
                        return Ok(None);
                    }
                    *remaining_in_chunk = chunk_size;
                }

                let take = (*remaining_in_chunk).min(cap);
                if !self.pending.is_empty() {
                    let n = self.pending.len().min(take);
                    let out: Vec<u8> = self.pending.drain(..n).collect();
                    *remaining_in_chunk -= n;
                    if *remaining_in_chunk == 0 {
                        *need_trailing_crlf = true;
                    }
                    return Ok(Some(out));
                }

                let mut buf = vec![0u8; take];
                let read = self
                    .stream
                    .read(&mut buf)
                    .await
                    .map_err(|_| ProbeError::DaemonUnavailable)?;
                if read == 0 {
                    return Err(ProbeError::ProtocolError(
                        "Docker socket closed mid-chunk payload.".to_owned(),
                    ));
                }
                buf.truncate(read);
                *remaining_in_chunk -= read;
                if *remaining_in_chunk == 0 {
                    *need_trailing_crlf = true;
                }
                Ok(Some(buf))
            }
        }
    }

    pub async fn read_all_bounded(&mut self, max_bytes: usize) -> Result<Vec<u8>, ProbeError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_body_bytes(8192).await? {
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return Err(ProbeError::ProtocolError(
                    "Docker response exceeded byte limit.".to_owned(),
                ));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

pub async fn open_get_stream(
    socket: &VerifiedSocket,
    request_path: &str,
    handshake_deadline: Instant,
) -> Result<(u16, HttpBodyReader), ProbeError> {
    let remaining = handshake_deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(ProbeError::Timeout)?;

    let (stream, parsed, initial_body) = tokio::time::timeout(
        remaining,
        open_http_connection(socket, "GET", request_path, ""),
    )
    .await
    .map_err(|_| ProbeError::Timeout)??;

    Ok((
        parsed.status,
        HttpBodyReader::from_parts(stream, &parsed, initial_body),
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

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

struct ParsedHeaders {
    status: u16,
    content_length: Option<usize>,
    chunked: bool,
}

fn parse_headers(header_text: &str) -> Result<ParsedHeaders, ProbeError> {
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| ProbeError::ProtocolError("Missing HTTP status line.".to_owned()))?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| ProbeError::ProtocolError("Missing HTTP version.".to_owned()))?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(ProbeError::ProtocolError(
            "Unsupported HTTP response version.".to_owned(),
        ));
    }
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| ProbeError::ProtocolError("Invalid HTTP status code.".to_owned()))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;

    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(ProbeError::ProtocolError(
                "Malformed HTTP header line.".to_owned(),
            ));
        };
        let lower = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if lower == "content-length" {
            let parsed = value.parse::<usize>().map_err(|_| {
                ProbeError::ProtocolError("Invalid Content-Length header.".to_owned())
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(ProbeError::ProtocolError(
                    "Conflicting Content-Length headers.".to_owned(),
                ));
            }
            content_length = Some(parsed);
        } else if lower == "transfer-encoding"
            && value
                .split(',')
                .any(|item| item.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }

    if chunked && content_length.is_some() {
        return Err(ProbeError::ProtocolError(
            "Ambiguous Content-Length with chunked Transfer-Encoding.".to_owned(),
        ));
    }

    Ok(ParsedHeaders {
        status,
        content_length,
        chunked,
    })
}

async fn read_exact_length_body(
    stream: &mut UnixStream,
    initial: &[u8],
    content_length: usize,
    max_body_bytes: usize,
) -> Result<Vec<u8>, ProbeError> {
    if content_length > max_body_bytes {
        return Err(ProbeError::ProtocolError(
            "Docker response exceeded byte limit.".to_owned(),
        ));
    }
    if initial.len() > content_length {
        return Ok(initial[..content_length].to_vec());
    }
    let mut body = Vec::with_capacity(content_length);
    body.extend_from_slice(initial);
    let mut buf = [0u8; 8192];
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(buf.len());
        let read = stream
            .read(&mut buf[..to_read])
            .await
            .map_err(|_| ProbeError::DaemonUnavailable)?;
        if read == 0 {
            return Err(ProbeError::ProtocolError(
                "Docker socket closed before sending full body.".to_owned(),
            ));
        }
        body.extend_from_slice(&buf[..read]);
    }
    Ok(body)
}

async fn read_eof_body(
    stream: &mut UnixStream,
    initial: &[u8],
    max_body_bytes: usize,
) -> Result<Vec<u8>, ProbeError> {
    if initial.len() > max_body_bytes {
        return Err(ProbeError::ProtocolError(
            "Docker response exceeded byte limit.".to_owned(),
        ));
    }
    let mut body = Vec::with_capacity(initial.len().min(max_body_bytes));
    body.extend_from_slice(initial);
    let mut buf = [0u8; 8192];
    loop {
        let read = stream
            .read(&mut buf)
            .await
            .map_err(|_| ProbeError::DaemonUnavailable)?;
        if read == 0 {
            return Ok(body);
        }
        if body.len() + read > max_body_bytes {
            return Err(ProbeError::ProtocolError(
                "Docker response exceeded byte limit.".to_owned(),
            ));
        }
        body.extend_from_slice(&buf[..read]);
    }
}

async fn read_chunked_body(
    stream: &mut UnixStream,
    initial: &[u8],
    max_body_bytes: usize,
) -> Result<Vec<u8>, ProbeError> {
    let mut pending = initial.to_vec();
    let mut out = Vec::new();
    let mut scratch = [0u8; 8192];

    loop {
        let line_end = loop {
            if let Some(pos) = pending.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if pending.len() > 256 {
                return Err(ProbeError::ProtocolError(
                    "Invalid HTTP chunk header.".to_owned(),
                ));
            }
            let read = stream
                .read(&mut scratch)
                .await
                .map_err(|_| ProbeError::DaemonUnavailable)?;
            if read == 0 {
                return Err(ProbeError::ProtocolError(
                    "Docker socket closed mid-chunk header.".to_owned(),
                ));
            }
            pending.extend_from_slice(&scratch[..read]);
        };

        let chunk_size = parse_chunk_size_line(&pending[..line_end])?;
        pending.drain(..line_end + 2);

        if chunk_size == 0 {
            return Ok(out);
        }

        if out.len().saturating_add(chunk_size) > max_body_bytes {
            return Err(ProbeError::ProtocolError(
                "Docker chunked response exceeded byte limit.".to_owned(),
            ));
        }

        while pending.len() < chunk_size + 2 {
            let read = stream
                .read(&mut scratch)
                .await
                .map_err(|_| ProbeError::DaemonUnavailable)?;
            if read == 0 {
                return Err(ProbeError::ProtocolError(
                    "Docker socket closed mid-chunk payload.".to_owned(),
                ));
            }
            pending.extend_from_slice(&scratch[..read]);
            if out.len() + pending.len() > max_body_bytes + 256 {
                return Err(ProbeError::ProtocolError(
                    "Docker chunked response exceeded byte limit.".to_owned(),
                ));
            }
        }

        if &pending[chunk_size..chunk_size + 2] != b"\r\n" {
            return Err(ProbeError::ProtocolError(
                "Missing CRLF after HTTP chunk.".to_owned(),
            ));
        }
        out.extend_from_slice(&pending[..chunk_size]);
        pending.drain(..chunk_size + 2);
    }
}

pub fn default_deadline() -> Instant {
    Instant::now() + Duration::from_millis(1_500)
}

pub fn action_deadline() -> Instant {
    Instant::now() + Duration::from_secs(15)
}

fn parse_chunk_size_line(line: &[u8]) -> Result<usize, ProbeError> {
    let header_line = std::str::from_utf8(line)
        .map_err(|_| ProbeError::ProtocolError("Invalid UTF-8 in chunk size.".to_owned()))?;
    let hex_part = header_line.split(';').next().unwrap_or("").trim();
    usize::from_str_radix(hex_part, 16)
        .map_err(|_| ProbeError::ProtocolError("Invalid hex chunk size.".to_owned()))
}
