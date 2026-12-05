use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};

use crate::{
    containers::http_framing::{HttpBodyReader, ProbeError},
    services::{
        lease::{ObserverLease, race_with_cancel},
        logs::{
            LogBufferStatus, LogQueryCursor, LogStream, MAX_RUN_LOG_BYTES,
            PARTIAL_LINE_FLUSH_INTERVAL, RunLogBuffer, ServiceLogEntryDto, StreamFramer,
        },
    },
};

pub const MAX_CONTAINER_LOG_SESSIONS: usize = 5;
pub const CONTAINER_LOG_OBSERVER_LEASE: Duration = Duration::from_secs(8);
pub const MAX_DOCKER_MULTIPLEX_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const INITIAL_LOG_TAIL_LINES: usize = 1_000;
const INITIAL_SETTLE_TIMEOUT: Duration = Duration::from_millis(90);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ContainerLogUnavailableReason {
    NotFound,
    SocketUnavailable,
    PermissionDenied,
    MalformedStream,
    DaemonError,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerLogsDto {
    pub container_id: String,
    pub session_id: String,
    pub active: bool,
    pub status: LogBufferStatus,
    pub unavailable_reason: Option<ContainerLogUnavailableReason>,
    pub stream_error: Option<String>,
    pub entries: Vec<ServiceLogEntryDto>,
    pub first_retained_sequence: Option<u64>,
    pub last_sequence: u64,
    pub has_more_before: bool,
    pub gap_before_cursor: bool,
    pub retained_bytes: usize,
    pub max_bytes: usize,
    pub dropped_lines: u64,
    pub dropped_bytes: u64,
    pub truncated_lines: u64,
    pub redacted_count: u64,
}

impl ContainerLogsDto {
    pub fn unavailable(
        container_id: String,
        session_id: String,
        reason: ContainerLogUnavailableReason,
        stream_error: Option<String>,
    ) -> Self {
        Self {
            container_id,
            session_id,
            active: false,
            status: LogBufferStatus::Unavailable,
            unavailable_reason: Some(reason),
            stream_error,
            entries: Vec::new(),
            first_retained_sequence: None,
            last_sequence: 0,
            has_more_before: false,
            gap_before_cursor: false,
            retained_bytes: 0,
            max_bytes: MAX_RUN_LOG_BYTES,
            dropped_lines: 0,
            dropped_bytes: 0,
            truncated_lines: 0,
            redacted_count: 0,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct MultiplexDemuxer {
    header_buf: [u8; 8],
    header_len: usize,
    current_stream: Option<LogStream>,
    remaining_payload: usize,
}

impl MultiplexDemuxer {
    pub fn feed(
        &mut self,
        mut bytes: &[u8],
        stdout_framer: &mut StreamFramer,
        stderr_framer: &mut StreamFramer,
        buffer: &StdMutex<RunLogBuffer>,
    ) -> Result<usize, &'static str> {
        let mut lines_written = 0;
        while !bytes.is_empty() {
            if self.remaining_payload == 0 {
                let needed = 8 - self.header_len;
                let take = needed.min(bytes.len());
                self.header_buf[self.header_len..self.header_len + take]
                    .copy_from_slice(&bytes[..take]);
                self.header_len += take;
                bytes = &bytes[take..];

                if self.header_len < 8 {
                    break;
                }

                let stream = match self.header_buf[0] {
                    0 | 1 => LogStream::Stdout,
                    2 | 3 => LogStream::Stderr,
                    _ => {
                        return Err(
                            "Docker multiplexed log header contained an invalid stream ID.",
                        );
                    }
                };
                if self.header_buf[1..4] != [0, 0, 0] {
                    return Err("Docker multiplexed log header contained non-zero reserved bytes.");
                }
                let payload_len = u32::from_be_bytes([
                    self.header_buf[4],
                    self.header_buf[5],
                    self.header_buf[6],
                    self.header_buf[7],
                ]) as usize;
                if payload_len > MAX_DOCKER_MULTIPLEX_FRAME_BYTES {
                    return Err("Docker multiplexed log frame exceeded the 4 MiB safety limit.");
                }

                self.header_len = 0;
                if payload_len > 0 {
                    self.current_stream = Some(stream);
                    self.remaining_payload = payload_len;
                }
            } else {
                let take = bytes.len().min(self.remaining_payload);
                let chunk = &bytes[..take];
                match self.current_stream.unwrap_or(LogStream::Stdout) {
                    LogStream::Stdout => lines_written += stdout_framer.ingest(chunk, buffer),
                    LogStream::Stderr => lines_written += stderr_framer.ingest(chunk, buffer),
                }
                bytes = &bytes[take..];
                self.remaining_payload -= take;
                if self.remaining_payload == 0 {
                    self.current_stream = None;
                }
            }
        }
        Ok(lines_written)
    }
}

pub(crate) struct ContainerLogSession {
    pub container_id: String,
    pub session_id: String,
    pub buffer: Arc<StdMutex<RunLogBuffer>>,
    pub lease: Arc<ObserverLease>,
    active: AtomicBool,
    idle_expired: AtomicBool,
    initial_settled: AtomicBool,
    initial_notify: Notify,
    stream_error: StdMutex<Option<String>>,
    unavailable_reason: StdMutex<Option<ContainerLogUnavailableReason>>,
    cancel_tx: watch::Sender<bool>,
}

impl ContainerLogSession {
    fn new(container_id: String, session_id: String, lease_duration: Duration) -> Self {
        let buffer = Arc::new(StdMutex::new(RunLogBuffer::new(
            container_id.clone(),
            session_id.clone(),
        )));
        let lease = Arc::new(ObserverLease::new(lease_duration));
        lease.refresh();
        let (cancel_tx, _) = watch::channel(false);
        Self {
            container_id,
            session_id,
            buffer,
            lease,
            active: AtomicBool::new(true),
            idle_expired: AtomicBool::new(false),
            initial_settled: AtomicBool::new(false),
            initial_notify: Notify::new(),
            stream_error: StdMutex::new(None),
            unavailable_reason: StdMutex::new(None),
            cancel_tx,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn needs_reopen(&self) -> bool {
        self.idle_expired.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }

    fn mark_initial_settled(&self) {
        if !self.initial_settled.swap(true, Ordering::AcqRel) {
            self.initial_notify.notify_waiters();
        }
    }

    async fn wait_initial_settle(&self) {
        if self.initial_settled.load(Ordering::Acquire) {
            return;
        }
        let notified = self.initial_notify.notified();
        if self.initial_settled.load(Ordering::Acquire) {
            return;
        }
        let _ = tokio::time::timeout(INITIAL_SETTLE_TIMEOUT, notified).await;
    }

    fn query(&self, cursor: LogQueryCursor) -> ContainerLogsDto {
        let stream_error = self
            .stream_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let unavailable_reason = *self
            .unavailable_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dto = {
            let guard = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
            guard.query(cursor)
        };
        if let Some(reason) = unavailable_reason
            && dto.entries.is_empty()
            && dto.last_sequence == 0
        {
            return ContainerLogsDto::unavailable(
                self.container_id.clone(),
                self.session_id.clone(),
                reason,
                stream_error,
            );
        }
        ContainerLogsDto {
            container_id: self.container_id.clone(),
            session_id: self.session_id.clone(),
            active: self.is_active(),
            status: dto.status,
            unavailable_reason: None,
            stream_error,
            entries: dto.entries,
            first_retained_sequence: dto.first_retained_sequence,
            last_sequence: dto.last_sequence,
            has_more_before: dto.has_more_before,
            gap_before_cursor: dto.gap_before_cursor,
            retained_bytes: dto.retained_bytes,
            max_bytes: dto.max_bytes,
            dropped_lines: dto.dropped_lines,
            dropped_bytes: dto.dropped_bytes,
            truncated_lines: dto.truncated_lines,
            redacted_count: dto.redacted_count,
        }
    }
}

pub(crate) fn spawn_log_reader_task(
    session: Arc<ContainerLogSession>,
    reader: HttpBodyReader,
    tty: bool,
    lease_poll_interval: Duration,
) {
    let mut cancel_rx = session.cancel_tx.subscribe();
    tokio::spawn(async move {
        run_log_stream_loop(session, reader, tty, lease_poll_interval, &mut cancel_rx).await;
    });
}

async fn run_log_stream_loop(
    session: Arc<ContainerLogSession>,
    mut reader: HttpBodyReader,
    tty: bool,
    lease_poll_interval: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) {
    let mut demuxer = MultiplexDemuxer::default();
    let mut stdout_framer = StreamFramer::new(LogStream::Stdout);
    let mut stderr_framer = StreamFramer::new(LogStream::Stderr);
    let check_step = lease_poll_interval
        .min(PARTIAL_LINE_FLUSH_INTERVAL)
        .max(Duration::from_millis(10));
    let mut saw_first_payload = false;

    loop {
        if *cancel_rx.borrow() {
            stdout_framer.flush_eof(&session.buffer);
            stderr_framer.flush_eof(&session.buffer);
            session.active.store(false, Ordering::Release);
            session.mark_initial_settled();
            return;
        }
        if !session.lease.is_observed_now() {
            stdout_framer.flush_eof(&session.buffer);
            stderr_framer.flush_eof(&session.buffer);
            session.idle_expired.store(true, Ordering::Release);
            session.active.store(false, Ordering::Release);
            session.mark_initial_settled();
            return;
        }

        let sleep_dur = if saw_first_payload {
            check_step
        } else {
            check_step.min(Duration::from_millis(40))
        };

        let Some(timed) = race_with_cancel(
            tokio::time::timeout(sleep_dur, reader.next_body_bytes(8192)),
            cancel_rx,
        )
        .await
        else {
            stdout_framer.flush_eof(&session.buffer);
            stderr_framer.flush_eof(&session.buffer);
            session.active.store(false, Ordering::Release);
            session.mark_initial_settled();
            return;
        };

        match timed {
            Ok(Ok(Some(bytes))) => {
                if !bytes.is_empty() {
                    saw_first_payload = true;
                }
                if tty {
                    let lines = stdout_framer.ingest(&bytes, &session.buffer);
                    if lines > 0 {
                        session.mark_initial_settled();
                    }
                } else {
                    match demuxer.feed(
                        &bytes,
                        &mut stdout_framer,
                        &mut stderr_framer,
                        &session.buffer,
                    ) {
                        Ok(lines) => {
                            if lines > 0 {
                                session.mark_initial_settled();
                            }
                        }
                        Err(msg) => {
                            *session
                                .stream_error
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(msg.to_owned());
                            *session
                                .unavailable_reason
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) =
                                Some(ContainerLogUnavailableReason::MalformedStream);
                            stdout_framer.flush_eof(&session.buffer);
                            stderr_framer.flush_eof(&session.buffer);
                            session.active.store(false, Ordering::Release);
                            session.mark_initial_settled();
                            return;
                        }
                    }
                }
            }
            Ok(Ok(None)) => {
                stdout_framer.flush_eof(&session.buffer);
                stderr_framer.flush_eof(&session.buffer);
                session.active.store(false, Ordering::Release);
                session.mark_initial_settled();
                return;
            }
            Ok(Err(err)) => {
                let (reason, msg) = map_stream_probe_error(err);
                *session
                    .stream_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(msg);
                *session
                    .unavailable_reason
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(reason);
                stdout_framer.flush_eof(&session.buffer);
                stderr_framer.flush_eof(&session.buffer);
                session.active.store(false, Ordering::Release);
                session.mark_initial_settled();
                return;
            }
            Err(_) => {
                let mut flushed = false;
                if stdout_framer.has_pending() {
                    stdout_framer.flush_idle(&session.buffer);
                    flushed = true;
                }
                if stderr_framer.has_pending() {
                    stderr_framer.flush_idle(&session.buffer);
                    flushed = true;
                }
                if saw_first_payload || flushed {
                    session.mark_initial_settled();
                }
                if !session.lease.is_observed_now() {
                    stdout_framer.flush_eof(&session.buffer);
                    stderr_framer.flush_eof(&session.buffer);
                    session.idle_expired.store(true, Ordering::Release);
                    session.active.store(false, Ordering::Release);
                    session.mark_initial_settled();
                    return;
                }
            }
        }
    }
}

fn map_stream_probe_error(err: ProbeError) -> (ContainerLogUnavailableReason, String) {
    match err {
        ProbeError::NotFound => (
            ContainerLogUnavailableReason::NotFound,
            "Container no longer exists in Docker.".to_owned(),
        ),
        ProbeError::PermissionDenied => (
            ContainerLogUnavailableReason::PermissionDenied,
            #[cfg(windows)]
            "Permission denied reading container logs from the Docker Desktop named pipe."
                .to_owned(),
            #[cfg(not(windows))]
            "Permission denied reading container logs from the Docker socket.".to_owned(),
        ),
        ProbeError::SocketMissing | ProbeError::DaemonUnavailable | ProbeError::Timeout => (
            ContainerLogUnavailableReason::SocketUnavailable,
            "Docker log stream disconnected because the daemon became unavailable.".to_owned(),
        ),
        ProbeError::UnsupportedSocket(_) | ProbeError::ProtocolError(_) => (
            ContainerLogUnavailableReason::MalformedStream,
            "Docker returned a malformed container log stream.".to_owned(),
        ),
        ProbeError::HttpStatus(code) => (
            ContainerLogUnavailableReason::DaemonError,
            format!("Docker daemon returned HTTP {code} while streaming logs."),
        ),
    }
}

struct LogManagerInner {
    next_session_seq: u64,
    lru_order: VecDeque<String>,
    sessions: HashMap<String, Arc<ContainerLogSession>>,
    lease_duration: Duration,
}

impl LogManagerInner {
    fn new(lease_duration: Duration) -> Self {
        Self {
            next_session_seq: 0,
            lru_order: VecDeque::new(),
            sessions: HashMap::new(),
            lease_duration,
        }
    }

    fn touch_lru(&mut self, container_id: &str) {
        self.lru_order.retain(|id| id != container_id);
        self.lru_order.push_back(container_id.to_owned());
    }

    fn remove_session(&mut self, container_id: &str) -> Option<Arc<ContainerLogSession>> {
        self.lru_order.retain(|id| id != container_id);
        self.sessions.remove(container_id)
    }
}

pub(crate) struct ContainerLogManager {
    inner: AsyncMutex<LogManagerInner>,
}

impl Default for ContainerLogManager {
    fn default() -> Self {
        Self::new(CONTAINER_LOG_OBSERVER_LEASE)
    }
}

impl ContainerLogManager {
    pub fn new(lease_duration: Duration) -> Self {
        Self {
            inner: AsyncMutex::new(LogManagerInner::new(lease_duration)),
        }
    }

    pub async fn clear_all(&self) {
        let sessions = {
            let mut inner = self.inner.lock().await;
            inner.lru_order.clear();
            inner.sessions.drain().map(|(_, s)| s).collect::<Vec<_>>()
        };
        for session in sessions {
            session.cancel();
        }
    }

    pub async fn invalidate_container(&self, container_id: &str) {
        let removed = {
            let mut inner = self.inner.lock().await;
            inner.remove_session(container_id)
        };
        if let Some(session) = removed {
            session.cancel();
        }
    }

    pub async fn existing_session_if_valid(
        &self,
        container_id: &str,
    ) -> Option<Arc<ContainerLogSession>> {
        let mut inner = self.inner.lock().await;
        if let Some(session) = inner.sessions.get(container_id).cloned() {
            if !session.needs_reopen() {
                session.lease.refresh();
                inner.touch_lru(container_id);
                return Some(session);
            }
            if let Some(expired) = inner.remove_session(container_id) {
                expired.cancel();
            }
        }
        None
    }

    pub async fn install_and_spawn(
        &self,
        container_id: String,
        reader: HttpBodyReader,
        tty: bool,
    ) -> Arc<ContainerLogSession> {
        let (session, evicted, lease_duration) = {
            let mut inner = self.inner.lock().await;
            let stale = inner.remove_session(&container_id);
            if let Some(prev) = stale {
                prev.cancel();
            }

            let mut evicted = Vec::new();
            while inner.sessions.len() >= MAX_CONTAINER_LOG_SESSIONS {
                if let Some(oldest_id) = inner.lru_order.pop_front()
                    && let Some(old) = inner.sessions.remove(&oldest_id)
                {
                    evicted.push(old);
                } else {
                    break;
                }
            }

            inner.next_session_seq = inner.next_session_seq.saturating_add(1);
            let session_id = format!("clog-{}", inner.next_session_seq);
            let lease_duration = inner.lease_duration;
            let session = Arc::new(ContainerLogSession::new(
                container_id.clone(),
                session_id,
                lease_duration,
            ));
            inner
                .sessions
                .insert(container_id.clone(), Arc::clone(&session));
            inner.lru_order.push_back(container_id);
            (session, evicted, lease_duration)
        };

        for old in evicted {
            old.cancel();
        }
        spawn_log_reader_task(Arc::clone(&session), reader, tty, lease_duration);
        session.wait_initial_settle().await;
        session
    }

    pub async fn query_session(
        &self,
        session: &Arc<ContainerLogSession>,
        client_session_id: Option<&str>,
        cursor: LogQueryCursor,
    ) -> ContainerLogsDto {
        session.lease.refresh();
        let effective_cursor = match client_session_id {
            Some(cid) if cid != session.session_id => LogQueryCursor {
                after_sequence: None,
                before_sequence: None,
                limit: cursor.limit,
            },
            _ => cursor,
        };
        session.query(effective_cursor)
    }

    #[cfg(test)]
    pub async fn session_count(&self) -> usize {
        self.inner.lock().await.sessions.len()
    }

    #[cfg(test)]
    pub async fn has_session(&self, container_id: &str) -> bool {
        self.inner.lock().await.sessions.contains_key(container_id)
    }
}
