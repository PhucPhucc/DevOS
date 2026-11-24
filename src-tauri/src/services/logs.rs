use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use serde::Serialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::repositories::services::env::is_denied_env_name;

pub const MAX_RUN_LOG_BYTES: usize = 1_048_576;
pub const MAX_RUN_LOG_LINES: usize = 8_192;
pub const MAX_LINE_BYTES: usize = 4_096;
pub const MAX_RETAINED_TERMINAL_RUNS: usize = 8;
pub const MAX_TOTAL_TERMINAL_LOG_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_EVICTED_RUN_IDS: usize = 256;
pub const DEFAULT_LOG_QUERY_LIMIT: u16 = 500;
pub const MAX_LOG_QUERY_LIMIT: u16 = 1_000;
pub const PARTIAL_LINE_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
pub const LOG_POST_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);

const READ_CHUNK_BYTES: usize = 8_192;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LogStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LogBufferStatus {
    Available,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LogUnavailableReason {
    Evicted,
    PreviousSession,
    LeftRunning,
    SupervisorUnavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceLogEntryDto {
    pub sequence: u64,
    pub timestamp: String,
    pub stream: LogStream,
    pub text: String,
    pub truncated: bool,
    pub redacted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceRunLogsDto {
    pub service_id: String,
    pub run_id: String,
    pub status: LogBufferStatus,
    pub unavailable_reason: Option<LogUnavailableReason>,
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

impl ServiceRunLogsDto {
    pub fn unavailable(service_id: String, run_id: String, reason: LogUnavailableReason) -> Self {
        Self {
            service_id,
            run_id,
            status: LogBufferStatus::Unavailable,
            unavailable_reason: Some(reason),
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogQueryCursor {
    pub after_sequence: Option<u64>,
    pub before_sequence: Option<u64>,
    pub limit: usize,
}

impl LogQueryCursor {
    pub fn validate(
        after_sequence: Option<u64>,
        before_sequence: Option<u64>,
        limit: Option<u16>,
    ) -> Result<Self, &'static str> {
        if after_sequence.is_some() && before_sequence.is_some() {
            return Err("Specify at most one of afterSequence or beforeSequence.");
        }
        let clamped_limit = limit
            .unwrap_or(DEFAULT_LOG_QUERY_LIMIT)
            .clamp(1, MAX_LOG_QUERY_LIMIT) as usize;
        Ok(Self {
            after_sequence,
            before_sequence,
            limit: clamped_limit,
        })
    }
}

pub struct RunLogBuffer {
    service_id: String,
    run_id: String,
    entries: VecDeque<ServiceLogEntryDto>,
    next_sequence: u64,
    retained_bytes: usize,
    dropped_lines: u64,
    dropped_bytes: u64,
    truncated_lines: u64,
    redacted_count: u64,
}

impl RunLogBuffer {
    pub fn new(service_id: String, run_id: String) -> Self {
        Self {
            service_id,
            run_id,
            entries: VecDeque::new(),
            next_sequence: 1,
            retained_bytes: 0,
            dropped_lines: 0,
            dropped_bytes: 0,
            truncated_lines: 0,
            redacted_count: 0,
        }
    }

    pub fn service_id(&self) -> &str {
        &self.service_id
    }

    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    pub fn push_processed_line(
        &mut self,
        stream: LogStream,
        raw_text: &str,
        truncated: bool,
        in_pem_private_key: &mut bool,
    ) {
        self.push_processed_line_at(
            stream,
            raw_text,
            truncated,
            in_pem_private_key,
            utc_timestamp_now(),
        );
    }

    fn push_processed_line_at(
        &mut self,
        stream: LogStream,
        raw_text: &str,
        mut truncated: bool,
        in_pem_private_key: &mut bool,
        timestamp: String,
    ) {
        let sanitized = sanitize_log_line(raw_text);
        let (mut text, redacted) = redact_log_line(&sanitized, in_pem_private_key);
        if text.len() > MAX_LINE_BYTES {
            let split = floor_char_boundary(&text, MAX_LINE_BYTES);
            text.truncate(split);
            truncated = true;
        }

        let byte_len = text.len();
        while !self.entries.is_empty()
            && (self.retained_bytes + byte_len > MAX_RUN_LOG_BYTES
                || self.entries.len() >= MAX_RUN_LOG_LINES)
        {
            if let Some(evicted) = self.entries.pop_front() {
                self.retained_bytes = self.retained_bytes.saturating_sub(evicted.text.len());
                self.dropped_lines = self.dropped_lines.saturating_add(1);
                self.dropped_bytes = self.dropped_bytes.saturating_add(evicted.text.len() as u64);
            }
        }

        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        if truncated {
            self.truncated_lines = self.truncated_lines.saturating_add(1);
        }
        if redacted {
            self.redacted_count = self.redacted_count.saturating_add(1);
        }
        self.retained_bytes += byte_len;
        self.entries.push_back(ServiceLogEntryDto {
            sequence,
            timestamp,
            stream,
            text,
            truncated,
            redacted,
        });
    }

    pub fn query(&self, cursor: LogQueryCursor) -> ServiceRunLogsDto {
        let first_retained_sequence = self.entries.front().map(|e| e.sequence);
        let last_sequence = self.next_sequence.saturating_sub(1);

        let (entries, has_more_before, gap_before_cursor) =
            if let Some(before_seq) = cursor.before_sequence {
                let end_idx = self.entries.partition_point(|e| e.sequence < before_seq);
                let start_idx = end_idx.saturating_sub(cursor.limit);
                let slice: Vec<ServiceLogEntryDto> = self
                    .entries
                    .iter()
                    .skip(start_idx)
                    .take(end_idx - start_idx)
                    .cloned()
                    .collect();
                let has_more = slice
                    .first()
                    .and_then(|first| first_retained_sequence.map(|f| f < first.sequence))
                    .unwrap_or(false);
                (slice, has_more, false)
            } else {
                let after = cursor.after_sequence.unwrap_or(0);
                let first_match_idx = self.entries.partition_point(|e| e.sequence <= after);
                let total_matching = self.entries.len().saturating_sub(first_match_idx);
                let skip_for_limit = total_matching.saturating_sub(cursor.limit);
                let start_idx = first_match_idx + skip_for_limit;
                let slice: Vec<ServiceLogEntryDto> =
                    self.entries.iter().skip(start_idx).cloned().collect();
                let has_more = slice
                    .first()
                    .and_then(|first| first_retained_sequence.map(|f| f < first.sequence))
                    .unwrap_or(false);
                let gap = match cursor.after_sequence {
                    Some(cursor_after) => match slice.first() {
                        Some(first) => first.sequence > cursor_after.saturating_add(1),
                        None => last_sequence > cursor_after,
                    },
                    None => false,
                };
                (slice, has_more, gap)
            };

        ServiceRunLogsDto {
            service_id: self.service_id.clone(),
            run_id: self.run_id.clone(),
            status: LogBufferStatus::Available,
            unavailable_reason: None,
            entries,
            first_retained_sequence,
            last_sequence,
            has_more_before,
            gap_before_cursor,
            retained_bytes: self.retained_bytes,
            max_bytes: MAX_RUN_LOG_BYTES,
            dropped_lines: self.dropped_lines,
            dropped_bytes: self.dropped_bytes,
            truncated_lines: self.truncated_lines,
            redacted_count: self.redacted_count,
        }
    }
}

pub struct StreamFramer {
    stream: LogStream,
    pending: Vec<u8>,
    saw_cr: bool,
    overwrite_on_next_byte: bool,
    in_pem_private_key: bool,
}

impl StreamFramer {
    pub fn new(stream: LogStream) -> Self {
        Self {
            stream,
            pending: Vec::new(),
            saw_cr: false,
            overwrite_on_next_byte: false,
            in_pem_private_key: false,
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn ingest(&mut self, bytes: &[u8], buffer: &StdMutex<RunLogBuffer>) {
        for &byte in bytes {
            if self.saw_cr {
                self.saw_cr = false;
                if byte == b'\n' {
                    self.overwrite_on_next_byte = false;
                    self.emit_complete_line(buffer);
                    continue;
                }
                self.overwrite_on_next_byte = true;
            }

            match byte {
                b'\n' => {
                    self.overwrite_on_next_byte = false;
                    self.emit_complete_line(buffer);
                }
                b'\r' => {
                    self.saw_cr = true;
                }
                _ => {
                    if self.overwrite_on_next_byte {
                        self.pending.clear();
                        self.overwrite_on_next_byte = false;
                    }
                    if self.pending.len() >= MAX_LINE_BYTES {
                        self.emit_split_chunk(buffer);
                    }
                    self.pending.push(byte);
                }
            }
        }
    }

    pub fn flush_idle(&mut self, buffer: &StdMutex<RunLogBuffer>) {
        if self.pending.is_empty() {
            self.saw_cr = false;
            self.overwrite_on_next_byte = false;
            return;
        }
        let split_at = utf8_safe_prefix_len(&self.pending);
        if split_at == 0 {
            return;
        }
        let remainder = self.pending.split_off(split_at);
        let text = String::from_utf8_lossy(&self.pending);
        if let Ok(mut guard) = buffer.lock() {
            guard.push_processed_line(self.stream, &text, false, &mut self.in_pem_private_key);
        }
        self.pending = remainder;
        self.saw_cr = false;
        self.overwrite_on_next_byte = false;
    }

    pub fn flush_eof(&mut self, buffer: &StdMutex<RunLogBuffer>) {
        self.saw_cr = false;
        self.overwrite_on_next_byte = false;
        if self.pending.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(&self.pending);
        if let Ok(mut guard) = buffer.lock() {
            guard.push_processed_line(self.stream, &text, false, &mut self.in_pem_private_key);
        }
        self.pending.clear();
    }

    fn emit_complete_line(&mut self, buffer: &StdMutex<RunLogBuffer>) {
        let text = String::from_utf8_lossy(&self.pending);
        if let Ok(mut guard) = buffer.lock() {
            guard.push_processed_line(self.stream, &text, false, &mut self.in_pem_private_key);
        }
        self.pending.clear();
    }

    fn emit_split_chunk(&mut self, buffer: &StdMutex<RunLogBuffer>) {
        let split_at = utf8_safe_prefix_len(&self.pending);
        let split_at = if split_at == 0 {
            self.pending.len()
        } else {
            split_at
        };
        let remainder = self.pending.split_off(split_at);
        let text = String::from_utf8_lossy(&self.pending);
        if let Ok(mut guard) = buffer.lock() {
            guard.push_processed_line(self.stream, &text, true, &mut self.in_pem_private_key);
        }
        self.pending = remainder;
    }
}

/// Returns the prefix length excluding a trailing `1..=3` byte incomplete UTF-8 codepoint starter.
fn utf8_safe_prefix_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    let tail_start = len.saturating_sub(3);
    for idx in tail_start..len {
        if let Err(err) = std::str::from_utf8(&bytes[idx..])
            && err.error_len().is_none()
        {
            return idx + err.valid_up_to();
        }
    }
    len
}

fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    if max_bytes >= text.len() {
        return text.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn utc_timestamp_now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

pub async fn read_stream_loop(
    mut receiver: tokio::net::unix::pipe::Receiver,
    stream: LogStream,
    buffer: Arc<StdMutex<RunLogBuffer>>,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    use std::{future::Future, pin::Pin, task::Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    let mut framer = StreamFramer::new(stream);
    let mut chunk = [0u8; READ_CHUNK_BYTES];

    loop {
        if *cancel_rx.borrow_and_update() {
            framer.flush_eof(&buffer);
            break;
        }

        enum Step {
            CancelWake,
            SenderDropped,
            Read(std::io::Result<usize>),
            IdleFlush,
        }

        let step = {
            let mut cancel_fut = Box::pin(cancel_rx.changed());
            let mut idle_fut = framer
                .has_pending()
                .then(|| Box::pin(tokio::time::sleep(PARTIAL_LINE_FLUSH_INTERVAL)));

            std::future::poll_fn(|cx| {
                if let Poll::Ready(res) = cancel_fut.as_mut().poll(cx) {
                    return Poll::Ready(if res.is_err() {
                        Step::SenderDropped
                    } else {
                        Step::CancelWake
                    });
                }

                let mut read_buf = ReadBuf::new(&mut chunk);
                match Pin::new(&mut receiver).poll_read(cx, &mut read_buf) {
                    Poll::Ready(Ok(())) => {
                        return Poll::Ready(Step::Read(Ok(read_buf.filled().len())));
                    }
                    Poll::Ready(Err(err)) => return Poll::Ready(Step::Read(Err(err))),
                    Poll::Pending => {}
                }

                if let Some(sleep) = idle_fut.as_mut()
                    && sleep.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(Step::IdleFlush);
                }

                Poll::Pending
            })
            .await
        };

        match step {
            Step::CancelWake => continue,
            Step::SenderDropped => {
                framer.flush_eof(&buffer);
                break;
            }
            Step::Read(Ok(0)) => {
                framer.flush_eof(&buffer);
                break;
            }
            Step::Read(Ok(n)) => {
                framer.ingest(&chunk[..n], &buffer);
            }
            Step::Read(Err(err)) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Step::Read(Err(_)) => {
                framer.flush_eof(&buffer);
                break;
            }
            Step::IdleFlush => {
                framer.flush_idle(&buffer);
            }
        }
    }
}

#[derive(Default)]
pub struct LogRetentionStore {
    inner: StdMutex<RetentionInner>,
}

#[derive(Default)]
struct RetentionInner {
    active_runs: HashMap<String, Arc<StdMutex<RunLogBuffer>>>,
    terminal_order: VecDeque<String>,
    terminal_runs: HashMap<String, Arc<StdMutex<RunLogBuffer>>>,
    evicted_order: VecDeque<String>,
    evicted_set: HashSet<String>,
}

impl LogRetentionStore {
    pub fn register_run(&self, service_id: &str, run_id: &str) -> Arc<StdMutex<RunLogBuffer>> {
        let buffer = Arc::new(StdMutex::new(RunLogBuffer::new(
            service_id.to_owned(),
            run_id.to_owned(),
        )));
        let mut inner = self.inner.lock().unwrap();
        inner
            .active_runs
            .insert(run_id.to_owned(), Arc::clone(&buffer));
        buffer
    }

    pub fn mark_terminal(&self, run_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(buffer) = inner.active_runs.remove(run_id) else {
            return;
        };
        inner.terminal_runs.insert(run_id.to_owned(), buffer);
        inner.terminal_order.push_back(run_id.to_owned());
        inner.enforce_terminal_caps();
    }

    pub fn get_buffer(&self, run_id: &str) -> Option<Arc<StdMutex<RunLogBuffer>>> {
        let inner = self.inner.lock().unwrap();
        inner
            .active_runs
            .get(run_id)
            .or_else(|| inner.terminal_runs.get(run_id))
            .cloned()
    }

    pub fn was_evicted(&self, run_id: &str) -> bool {
        self.inner.lock().unwrap().evicted_set.contains(run_id)
    }

    pub fn purge_service(&self, service_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.purge_matching(|svc_id| svc_id == service_id);
    }

    pub fn purge_services(&self, service_ids: &HashSet<String>) {
        if service_ids.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        inner.purge_matching(|svc_id| service_ids.contains(svc_id));
    }

    pub fn clear_all(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.active_runs.clear();
        inner.terminal_order.clear();
        inner.terminal_runs.clear();
        inner.evicted_order.clear();
        inner.evicted_set.clear();
    }
}

impl RetentionInner {
    fn total_terminal_bytes(&self) -> usize {
        self.terminal_runs
            .values()
            .map(|buf| buf.lock().map(|g| g.retained_bytes()).unwrap_or(0))
            .sum()
    }

    fn enforce_terminal_caps(&mut self) {
        while self.terminal_order.len() > MAX_RETAINED_TERMINAL_RUNS
            || (self.terminal_order.len() > 1
                && self.total_terminal_bytes() > MAX_TOTAL_TERMINAL_LOG_BYTES)
        {
            let Some(oldest_run_id) = self.terminal_order.pop_front() else {
                break;
            };
            if self.terminal_runs.remove(&oldest_run_id).is_some() {
                self.record_evicted(oldest_run_id);
            }
        }
        // Note: a single run is already bounded to <= 1 MiB (< 4 MiB), so `terminal_order.len() == 1`
        // can never exceed `MAX_TOTAL_TERMINAL_LOG_BYTES`.
    }

    fn record_evicted(&mut self, run_id: String) {
        if self.evicted_set.insert(run_id.clone()) {
            self.evicted_order.push_back(run_id);
            while self.evicted_order.len() > MAX_EVICTED_RUN_IDS {
                if let Some(removed) = self.evicted_order.pop_front() {
                    self.evicted_set.remove(&removed);
                }
            }
        }
    }

    fn purge_matching(&mut self, matches_service: impl Fn(&str) -> bool) {
        let mut removed_runs = HashSet::new();
        self.active_runs.retain(|run_id, buf| {
            let remove = buf
                .lock()
                .map(|g| matches_service(g.service_id()))
                .unwrap_or(false);
            if remove {
                removed_runs.insert(run_id.clone());
            }
            !remove
        });
        self.terminal_runs.retain(|run_id, buf| {
            let remove = buf
                .lock()
                .map(|g| matches_service(g.service_id()))
                .unwrap_or(false);
            if remove {
                removed_runs.insert(run_id.clone());
            }
            !remove
        });
        if !removed_runs.is_empty() {
            self.terminal_order.retain(|id| !removed_runs.contains(id));
        }
    }
}

/// Strips ANSI CSI/OSC/DCS/SOS/PM/APC & 2-byte ESC sequences and C0/C1 controls,
/// preserves printable UTF-8 + `\t`, and escapes Unicode bidi controls.
pub fn sanitize_log_line(raw: &str) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        Esc,
        EscIntermediate,
        Csi,
        OscOrString,
        StringEsc,
    }

    let mut out = String::with_capacity(raw.len());
    let mut state = State::Normal;

    for ch in raw.chars() {
        match state {
            State::Normal => match ch {
                '\x1b' => state = State::Esc,
                '\u{009b}' => state = State::Csi,
                '\u{009d}' | '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                    state = State::OscOrString;
                }
                '\t' => out.push('\t'),
                '\u{061c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}' => {
                    out.extend(ch.escape_unicode());
                }
                _ if ch.is_control() => {}
                _ => out.push(ch),
            },
            State::Esc => match ch {
                '[' => state = State::Csi,
                ']' | 'P' | 'X' | '^' | '_' => state = State::OscOrString,
                '\x20'..='\x2f' => state = State::EscIntermediate,
                '\x30'..='\x7e' => state = State::Normal,
                _ => state = State::Normal,
            },
            State::EscIntermediate => match ch {
                '\x20'..='\x2f' => {}
                _ => state = State::Normal,
            },
            State::Csi => match ch {
                '\x20'..='\x3f' => {}
                '\x40'..='\x7e' => state = State::Normal,
                '\x1b' => state = State::Esc,
                _ => state = State::Normal,
            },
            State::OscOrString => match ch {
                '\x07' | '\u{009c}' => state = State::Normal,
                '\x1b' => state = State::StringEsc,
                _ => {}
            },
            State::StringEsc => match ch {
                '\\' => state = State::Normal,
                '[' => state = State::Csi,
                ']' | 'P' | 'X' | '^' | '_' => state = State::OscOrString,
                _ => state = State::Normal,
            },
        }
    }

    out
}

/// Stateless best-effort secret redaction. Never reads `.env` files or host secret values.
pub fn redact_log_line(input: &str, in_pem_private_key: &mut bool) -> (String, bool) {
    if let Some(pem_redacted) = redact_pem_line(input, in_pem_private_key) {
        return (pem_redacted, true);
    }

    let mut current = input.to_owned();
    let mut redacted = false;

    if redact_url_userinfo_in_place(&mut current) {
        redacted = true;
    }
    if redact_auth_headers_in_place(&mut current) {
        redacted = true;
    }
    if redact_standalone_bearer_in_place(&mut current) {
        redacted = true;
    }
    if redact_known_token_prefixes_in_place(&mut current) {
        redacted = true;
    }
    if redact_denied_key_equals_in_place(&mut current) {
        redacted = true;
    }
    if redact_denied_colon_kv_in_place(&mut current) {
        redacted = true;
    }

    (current, redacted)
}

fn redact_pem_line(input: &str, in_pem_private_key: &mut bool) -> Option<String> {
    if let Some(begin_idx) = input.find("-----BEGIN ")
        && let Some(rel_end) = input[begin_idx..].find("PRIVATE KEY-----")
    {
        let header_end = begin_idx + rel_end + "PRIVATE KEY-----".len();
        let has_end = input[header_end..].contains("-----END ")
            && input[header_end..].contains("PRIVATE KEY-----");
        *in_pem_private_key = !has_end;
        let prefix = &input[..begin_idx];
        return Some(if has_end {
            format!(
                "{prefix}-----BEGIN [REDACTED PRIVATE KEY]----- -----END [REDACTED PRIVATE KEY]-----"
            )
        } else {
            format!("{prefix}-----BEGIN [REDACTED PRIVATE KEY]-----")
        });
    }

    if *in_pem_private_key {
        if input.contains("-----END ") && input.contains("PRIVATE KEY-----") {
            *in_pem_private_key = false;
            return Some("-----END [REDACTED PRIVATE KEY]-----".to_owned());
        }
        return Some("[REDACTED PRIVATE KEY]".to_owned());
    }

    None
}

fn redact_url_userinfo_in_place(text: &mut String) -> bool {
    const SCHEMES: &[&str] = &[
        "http",
        "https",
        "postgres",
        "postgresql",
        "mysql",
        "redis",
        "rediss",
        "mongodb",
        "mongodb+srv",
        "amqp",
        "amqps",
    ];

    let mut changed = false;
    let mut search_from = 0usize;

    while let Some(rel) = text[search_from..].find("://") {
        let sep_idx = search_from + rel;
        let scheme_start = text[..sep_idx]
            .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '+'))
            .map_or(0, |idx| idx + 1);
        let scheme = &text[scheme_start..sep_idx];
        let auth_start = sep_idx + 3;

        if !SCHEMES.iter().any(|s| scheme.eq_ignore_ascii_case(s)) {
            search_from = auth_start;
            continue;
        }

        let rest = &text[auth_start..];
        let auth_len = rest
            .find(|ch: char| {
                matches!(ch, '/' | '?' | '#' | '"' | '\'' | ')' | '>' | ',' | ';')
                    || ch.is_whitespace()
            })
            .unwrap_or(rest.len());
        let authority = &rest[..auth_len];

        let bracket_pos = authority.find('[').unwrap_or(authority.len());
        if let Some(at_rel) = authority[..bracket_pos].rfind('@') {
            let userinfo = &authority[..at_rel];
            if !userinfo.is_empty() && userinfo != "[REDACTED]" {
                let replace_end = auth_start + at_rel;
                text.replace_range(auth_start..replace_end, "[REDACTED]");
                changed = true;
                search_from = auth_start + "[REDACTED]@".len();
                continue;
            }
        }

        search_from = auth_start + auth_len;
    }

    changed
}

fn redact_auth_headers_in_place(text: &mut String) -> bool {
    const HEADERS: &[(&str, bool)] = &[
        ("authorization:", true),
        ("proxy-authorization:", true),
        ("cookie:", false),
        ("set-cookie:", false),
        ("x-api-key:", false),
    ];

    let mut changed = false;
    let mut pos = 0usize;

    while pos < text.len() {
        let lower_tail = text[pos..].to_ascii_lowercase();
        let mut earliest: Option<(usize, usize, bool)> = None;

        for &(header, has_auth_scheme) in HEADERS {
            let mut offset = 0usize;
            while let Some(found) = lower_tail[offset..].find(header) {
                let abs = pos + offset + found;
                let boundary_ok = abs == 0
                    || !text[..abs]
                        .chars()
                        .next_back()
                        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
                if boundary_ok {
                    if earliest.is_none_or(|(best_abs, _, _)| abs < best_abs) {
                        earliest = Some((abs, header.len(), has_auth_scheme));
                    }
                    break;
                }
                offset += found + header.len();
            }
        }

        let Some((hdr_idx, hdr_len, has_auth_scheme)) = earliest else {
            break;
        };

        let mut val_start = hdr_idx + hdr_len;
        while let Some(ch) = text[val_start..].chars().next() {
            if ch == ' ' || ch == '\t' {
                val_start += ch.len_utf8();
            } else {
                break;
            }
        }

        if has_auth_scheme {
            for scheme in ["bearer", "basic", "token"] {
                if text[val_start..].len() > scheme.len()
                    && text[val_start..val_start + scheme.len()].eq_ignore_ascii_case(scheme)
                {
                    let after_scheme = val_start + scheme.len();
                    if text[after_scheme..]
                        .chars()
                        .next()
                        .is_some_and(|c| c == ' ' || c == '\t')
                    {
                        val_start = after_scheme;
                        while let Some(ch) = text[val_start..].chars().next() {
                            if ch == ' ' || ch == '\t' {
                                val_start += ch.len_utf8();
                            } else {
                                break;
                            }
                        }
                        break;
                    }
                }
            }
        }

        let val_end = if has_auth_scheme {
            text[val_start..]
                .find(|ch: char| {
                    matches!(ch, '"' | '\'' | ',' | ';' | ')' | ']' | '}') || ch.is_whitespace()
                })
                .map_or(text.len(), |rel| val_start + rel)
        } else {
            text[val_start..]
                .find(['"', '\''])
                .map_or(text.len(), |rel| val_start + rel)
        };

        let candidate = text[val_start..val_end].trim_end();
        let trimmed_end = val_start + candidate.len();
        if !candidate.is_empty() && candidate != "[REDACTED]" {
            text.replace_range(val_start..trimmed_end, "[REDACTED]");
            changed = true;
            pos = val_start + "[REDACTED]".len();
        } else {
            pos = trimmed_end.max(hdr_idx + hdr_len);
        }
    }

    changed
}

fn redact_standalone_bearer_in_place(text: &mut String) -> bool {
    let mut changed = false;
    let mut search_from = 0usize;

    while search_from < text.len() {
        let lower = text[search_from..].to_ascii_lowercase();
        let Some(rel) = lower.find("bearer ") else {
            break;
        };
        let idx = search_from + rel;
        let boundary_ok = idx == 0
            || !text[..idx]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
        let mut tok_start = idx + "bearer ".len();
        while text[tok_start..].starts_with(' ') {
            tok_start += 1;
        }
        if !boundary_ok {
            search_from = tok_start;
            continue;
        }
        let tok_len = text[tok_start..]
            .bytes()
            .take_while(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'-' | b'=')
            })
            .count();
        if tok_len >= 20 && &text[tok_start..tok_start + tok_len] != "[REDACTED]" {
            text.replace_range(tok_start..tok_start + tok_len, "[REDACTED]");
            changed = true;
            search_from = tok_start + "[REDACTED]".len();
        } else {
            search_from = tok_start + tok_len.max(1);
        }
    }

    changed
}

fn redact_known_token_prefixes_in_place(text: &mut String) -> bool {
    struct PrefixRule {
        prefix: &'static str,
        min_tail: usize,
        exact_tail: Option<usize>,
        allow_upper_only: bool,
    }

    const RULES: &[PrefixRule] = &[
        PrefixRule {
            prefix: "github_pat_",
            min_tail: 8,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "ghp_",
            min_tail: 16,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "gho_",
            min_tail: 16,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "ghu_",
            min_tail: 16,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "ghs_",
            min_tail: 16,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "ghr_",
            min_tail: 16,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "sk-ant-",
            min_tail: 12,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "sk-proj-",
            min_tail: 12,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "sk_live_",
            min_tail: 12,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "sk_test_",
            min_tail: 12,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "rk_live_",
            min_tail: 12,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "rk_test_",
            min_tail: 12,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "AKIA",
            min_tail: 16,
            exact_tail: Some(16),
            allow_upper_only: true,
        },
        PrefixRule {
            prefix: "ASIA",
            min_tail: 16,
            exact_tail: Some(16),
            allow_upper_only: true,
        },
        PrefixRule {
            prefix: "AIza",
            min_tail: 30,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "xoxb-",
            min_tail: 10,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "xoxp-",
            min_tail: 10,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "xoxa-",
            min_tail: 10,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "xoxr-",
            min_tail: 10,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "npm_",
            min_tail: 16,
            exact_tail: None,
            allow_upper_only: false,
        },
        PrefixRule {
            prefix: "pypi-",
            min_tail: 12,
            exact_tail: None,
            allow_upper_only: false,
        },
    ];

    let mut changed = false;

    for rule in RULES {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find(rule.prefix) {
            let start = search_from + rel;
            let left_ok = start == 0
                || !text[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
            let tail_start = start + rule.prefix.len();
            if !left_ok {
                search_from = tail_start;
                continue;
            }

            let tail_len = text[tail_start..]
                .bytes()
                .take_while(|b| {
                    if rule.allow_upper_only {
                        b.is_ascii_uppercase() || b.is_ascii_digit()
                    } else {
                        b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-'
                    }
                })
                .count();

            let matches_len = match rule.exact_tail {
                Some(exact) => {
                    tail_len == exact
                        && !text[tail_start + tail_len..]
                            .chars()
                            .next()
                            .is_some_and(|ch| ch.is_ascii_alphanumeric())
                }
                None => tail_len >= rule.min_tail,
            };

            if matches_len {
                let end = tail_start + tail_len;
                text.replace_range(start..end, "[REDACTED]");
                changed = true;
                search_from = start + "[REDACTED]".len();
            } else {
                search_from = tail_start;
            }
        }
    }

    changed
}

fn normalize_secret_key_candidate(raw_key: &str) -> String {
    raw_key
        .trim_start_matches('-')
        .chars()
        .map(|ch| if ch == '-' || ch == '.' { '_' } else { ch })
        .collect()
}

fn redact_denied_key_equals_in_place(text: &mut String) -> bool {
    let mut changed = false;
    let mut search_from = 0usize;

    while let Some(rel) = text[search_from..].find('=') {
        let eq_idx = search_from + rel;
        let key_start = text[..eq_idx]
            .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')))
            .map_or(0, |idx| idx + 1);
        let raw_key = &text[key_start..eq_idx];
        let boundary_char = if key_start == 0 {
            None
        } else {
            text[..key_start].chars().next_back()
        };
        let boundary_ok = match boundary_char {
            None => true,
            Some(ch) => {
                ch.is_whitespace()
                    || matches!(ch, '?' | '&' | ';' | ',' | '(' | '[' | '{' | '"' | '\'')
            }
        };

        let norm_key = normalize_secret_key_candidate(raw_key);
        let val_start = eq_idx + 1;
        if !boundary_ok || norm_key.is_empty() || !is_denied_env_name(&norm_key) {
            search_from = val_start;
            continue;
        }

        let is_query_param = matches!(boundary_char, Some('?' | '&'));
        if let Some((replace_range, next_pos)) =
            find_value_redaction_span(text, val_start, is_query_param)
        {
            text.replace_range(replace_range, "[REDACTED]");
            changed = true;
            search_from = next_pos;
        } else {
            search_from = val_start;
        }
    }

    changed
}

fn redact_denied_colon_kv_in_place(text: &mut String) -> bool {
    let mut changed = false;
    let mut search_from = 0usize;

    while let Some(rel) = text[search_from..].find(':') {
        let colon_idx = search_from + rel;
        let after_colon = colon_idx + 1;
        if text[after_colon..].starts_with("//") {
            search_from = after_colon + 2;
            continue;
        }

        let left = &text[..colon_idx];
        let (raw_key, boundary_ok) = if let Some(stripped_quote) =
            left.strip_suffix('"').or_else(|| left.strip_suffix('\''))
        {
            let quote_char = left.chars().next_back().unwrap();
            if let Some(open_idx) = stripped_quote.rfind(quote_char) {
                (&stripped_quote[open_idx + 1..], true)
            } else {
                ("", false)
            }
        } else {
            let key_start = left
                .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')))
                .map_or(0, |idx| idx + 1);
            let prev = if key_start == 0 {
                None
            } else {
                left[..key_start].chars().next_back()
            };
            let ok = prev
                .is_none_or(|ch| ch.is_whitespace() || matches!(ch, '{' | ',' | ';' | '(' | '['));
            (&left[key_start..], ok)
        };

        let norm_key = normalize_secret_key_candidate(raw_key);
        if !boundary_ok || norm_key.is_empty() || !is_denied_env_name(&norm_key) {
            search_from = after_colon;
            continue;
        }

        let mut val_start = after_colon;
        while let Some(ch) = text[val_start..].chars().next() {
            if ch == ' ' || ch == '\t' {
                val_start += ch.len_utf8();
            } else {
                break;
            }
        }

        if let Some((replace_range, next_pos)) = find_colon_value_span(text, val_start) {
            text.replace_range(replace_range, "[REDACTED]");
            changed = true;
            search_from = next_pos;
        } else {
            search_from = after_colon;
        }
    }

    changed
}

fn find_value_redaction_span(
    text: &str,
    val_start: usize,
    is_query_param: bool,
) -> Option<(std::ops::Range<usize>, usize)> {
    let rest = text.get(val_start..)?;
    if rest.is_empty() {
        return None;
    }

    let first_char = rest.chars().next()?;
    if (first_char == '"' || first_char == '\'') && !is_query_param {
        let content_start = val_start + 1;
        let end_rel = find_closing_quote(&text[content_start..], first_char)?;
        let content_end = content_start + end_rel;
        let inner = &text[content_start..content_end];
        if inner.is_empty() || inner == "[REDACTED]" {
            return None;
        }
        let next_pos = content_start + "[REDACTED]".len() + 1;
        return Some((content_start..content_end, next_pos));
    }

    let end_rel = if is_query_param {
        rest.find(|ch: char| {
            matches!(ch, '&' | '#' | '"' | '\'' | ')' | ']' | '>') || ch.is_whitespace()
        })
        .unwrap_or(rest.len())
    } else {
        rest.find(|ch: char| {
            matches!(ch, ';' | ',' | ')' | ']' | '}' | '"' | '\'') || ch.is_whitespace()
        })
        .unwrap_or(rest.len())
    };

    let candidate = &rest[..end_rel];
    if candidate.is_empty() || candidate == "[REDACTED]" {
        return None;
    }
    let next_pos = val_start + "[REDACTED]".len();
    Some((val_start..val_start + end_rel, next_pos))
}

fn find_colon_value_span(text: &str, val_start: usize) -> Option<(std::ops::Range<usize>, usize)> {
    let rest = text.get(val_start..)?;
    if rest.is_empty() {
        return None;
    }
    let first_char = rest.chars().next()?;
    if first_char == '"' || first_char == '\'' {
        let content_start = val_start + 1;
        let end_rel = find_closing_quote(&text[content_start..], first_char)?;
        let content_end = content_start + end_rel;
        let inner = &text[content_start..content_end];
        if inner.is_empty() || inner == "[REDACTED]" {
            return None;
        }
        let next_pos = content_start + "[REDACTED]".len() + 1;
        return Some((content_start..content_end, next_pos));
    }
    if matches!(first_char, '{' | '[' | '}' | ']' | ',') {
        return None;
    }
    let end_rel = rest
        .find(|ch: char| matches!(ch, ',' | '}' | ']' | ')' | ';') || ch.is_whitespace())
        .unwrap_or(rest.len());
    let candidate = &rest[..end_rel];
    if candidate.is_empty()
        || candidate == "[REDACTED]"
        || matches!(candidate, "null" | "true" | "false" | "None")
    {
        return None;
    }
    let next_pos = val_start + "[REDACTED]".len();
    Some((val_start..val_start + end_rel, next_pos))
}

fn find_closing_quote(s: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote {
            return Some(idx);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn sanitizer_strips_ansi_osc_controls_and_escapes_bidi_while_keeping_tabs() {
        let raw = "\x1b[32mREADY\x1b[0m\tport=5173\x08\x07 \x1b]8;;https://evil.example\x1b\\link\x1b]8;;\x07 \x1bP1$r\x1b\\bidi=\u{202e}safe\u{2066}end";
        let cleaned = sanitize_log_line(raw);
        assert_eq!(
            cleaned,
            "READY\tport=5173 link bidi=\\u{202e}safe\\u{2066}end"
        );
    }

    #[test]
    fn redactor_scrubs_urls_headers_tokens_pem_and_denied_keys_without_touching_normal_logs() {
        let mut pem = false;
        let (normal, r0) = redact_log_line(
            "VITE v6.0.0 ready at http://localhost:5173/ and http://[::1]:8080/a@b",
            &mut pem,
        );
        assert!(!r0);
        assert_eq!(
            normal,
            "VITE v6.0.0 ready at http://localhost:5173/ and http://[::1]:8080/a@b"
        );

        let (url_red, r1) = redact_log_line(
            "db=postgres://app:s3cr3t@127.0.0.1:5432/dev cache=redis://:pw123@[::1]:6379/0",
            &mut pem,
        );
        assert!(r1);
        assert!(!url_red.contains("s3cr3t"));
        assert!(!url_red.contains("pw123"));
        assert!(
            url_red.contains("postgres://[REDACTED]@127.0.0.1:5432/dev")
                || url_red.contains("db=[REDACTED]")
        );

        let (pure_url, r_url) = redact_log_line(
            "Connected to postgresql://admin:topsecret@localhost:5432/main and mongodb+srv://u:p@cluster.local/db",
            &mut pem,
        );
        assert!(r_url);
        assert_eq!(
            pure_url,
            "Connected to postgresql://[REDACTED]@localhost:5432/main and mongodb+srv://[REDACTED]@cluster.local/db"
        );

        let (hdr_red, r2) = redact_log_line(
            "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload Cookie: sid=xyz987",
            &mut pem,
        );
        assert!(r2);
        assert!(!hdr_red.contains("eyJhbGciOi"));
        assert!(!hdr_red.contains("xyz987"));
        assert!(hdr_red.starts_with("Authorization: Bearer [REDACTED]"));

        let (tok_red, r3) = redact_log_line(
            "gh=ghp_1234567890abcdef123456 aws=AKIAIOSFODNN7EXAMPLE sk=sk-ant-api03-abcdefghijklm",
            &mut pem,
        );
        assert!(r3);
        assert!(!tok_red.contains("ghp_1234"));
        assert!(!tok_red.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!tok_red.contains("sk-ant-api03"));

        let (kv_red, r4) = redact_log_line(
            "--api-key=secret123 GET /cb?code=1&client_secret=shh&ok=2 {\"accessToken\":\"tok_val\",\"count\":3}",
            &mut pem,
        );
        assert!(r4);
        assert_eq!(
            kv_red,
            "--api-key=[REDACTED] GET /cb?code=1&client_secret=[REDACTED]&ok=2 {\"accessToken\":\"[REDACTED]\",\"count\":3}"
        );

        let (p1, rp1) = redact_log_line("-----BEGIN RSA PRIVATE KEY-----", &mut pem);
        assert!(rp1 && pem);
        assert_eq!(p1, "-----BEGIN [REDACTED PRIVATE KEY]-----");
        let (p2, rp2) = redact_log_line("MIIEpAIBAAKCAQEAsecretbase64body==", &mut pem);
        assert!(rp2 && pem);
        assert_eq!(p2, "[REDACTED PRIVATE KEY]");
        let (p3, rp3) = redact_log_line("-----END RSA PRIVATE KEY-----", &mut pem);
        assert!(rp3 && !pem);
        assert_eq!(p3, "-----END [REDACTED PRIVATE KEY]-----");
    }

    #[test]
    fn framer_preserves_split_multibyte_utf8_normalizes_crlf_and_overwrites_bare_cr() {
        let buf = StdMutex::new(RunLogBuffer::new("svc-1".into(), "run-1".into()));
        let mut framer = StreamFramer::new(LogStream::Stdout);

        // Split 4-byte emoji 🚀 (F0 9F 9A 80) and 3-byte Vietnamese 'ệ' (E1 BB 87) across chunks,
        // plus split CRLF across chunks, plus bare \r progress overwrite.
        let rocket = "🚀".as_bytes();
        let viet = "ệ".as_bytes();
        framer.ingest(&rocket[..2], &buf);
        framer.flush_idle(&buf); // Incomplete UTF-8 starter alone must NOT emit U+FFFD!
        assert_eq!(buf.lock().unwrap().entries.len(), 0);

        framer.ingest(&rocket[2..], &buf);
        framer.ingest(&viet[..1], &buf);
        framer.ingest(&viet[1..], &buf);
        framer.ingest(b"\r", &buf);
        framer.ingest(b"\n", &buf);

        framer.ingest(b"Building 10%\rBuilding 50%\rBuilding 100%\r\n", &buf);
        framer.ingest(b"Invalid byte: \xffdone", &buf);
        framer.flush_eof(&buf);

        let snap = buf
            .lock()
            .unwrap()
            .query(LogQueryCursor::validate(None, None, None).unwrap());
        assert_eq!(snap.entries.len(), 3);
        assert_eq!(snap.entries[0].text, "🚀ệ");
        assert!(!snap.entries[0].truncated);
        assert_eq!(snap.entries[1].text, "Building 100%");
        assert_eq!(snap.entries[2].text, "Invalid byte: \u{fffd}done");
    }

    #[test]
    fn framer_splits_64kib_single_line_at_4kib_and_counts_truncated_lines() {
        let buf = StdMutex::new(RunLogBuffer::new("svc-1".into(), "run-1".into()));
        let mut framer = StreamFramer::new(LogStream::Stderr);

        let line = vec![b'A'; 65_536];
        framer.ingest(&line, &buf);
        framer.ingest(b"\n", &buf);

        let snap = buf
            .lock()
            .unwrap()
            .query(LogQueryCursor::validate(None, None, None).unwrap());
        assert_eq!(snap.entries.len(), 16);
        // First 15 chunks were forced-split before seeing `\n`; the 16th 4096-byte chunk terminated at `\n`.
        assert_eq!(snap.truncated_lines, 15);
        assert!(
            snap.entries[..15]
                .iter()
                .all(|e| e.truncated && e.text.len() == 4_096)
        );
        assert!(!snap.entries[15].truncated);
        assert_eq!(snap.entries[15].text.len(), 4_096);
        assert_eq!(snap.retained_bytes, 65_536);
    }

    #[test]
    fn ring_buffer_enforces_both_1mib_byte_cap_and_8192_line_cap_with_cursor_semantics() {
        let buf = StdMutex::new(RunLogBuffer::new("svc-1".into(), "run-1".into()));
        let mut framer = StreamFramer::new(LogStream::Stdout);

        // 1. Flood > 8,192 empty lines (`0` text bytes each) -> capped at 8,192 entries.
        let empty_flood = vec![b'\n'; 10_000];
        framer.ingest(&empty_flood, &buf);
        {
            let guard = buf.lock().unwrap();
            assert_eq!(guard.entries.len(), MAX_RUN_LOG_LINES);
            assert_eq!(guard.dropped_lines, 10_000 - MAX_RUN_LOG_LINES as u64);
            assert_eq!(guard.dropped_bytes, 0);
        }

        // 2. Flood > 1 MiB (`600` lines * `2_048` bytes = 1.2 MiB) -> capped <= 1_048_576 bytes.
        let mut payload = vec![b'x'; 2_048];
        payload.push(b'\n');
        for _ in 0..600 {
            framer.ingest(&payload, &buf);
        }

        let guard = buf.lock().unwrap();
        assert!(guard.retained_bytes <= MAX_RUN_LOG_BYTES);
        assert_eq!(guard.entries.len(), 512); // 512 * 2048 == 1,048,576 exact!
        assert!(guard.dropped_bytes > 0);

        // Initial tail query (`limit = 100`): no cursor -> `gap_before_cursor = false`, `has_more_before = true`.
        let initial = guard.query(LogQueryCursor::validate(None, None, Some(100)).unwrap());
        assert_eq!(initial.entries.len(), 100);
        assert!(initial.has_more_before);
        assert!(!initial.gap_before_cursor);
        assert_eq!(
            initial.entries.last().unwrap().sequence,
            initial.last_sequence
        );

        // Backward pagination (`before_sequence`).
        let first_in_initial = initial.entries[0].sequence;
        let earlier =
            guard.query(LogQueryCursor::validate(None, Some(first_in_initial), Some(100)).unwrap());
        assert_eq!(earlier.entries.len(), 100);
        assert_eq!(
            earlier.entries.last().unwrap().sequence,
            first_in_initial - 1
        );
        assert!(earlier.has_more_before);

        // Incremental poll where > limit lines arrived since `after_sequence` -> `gap_before_cursor = true`.
        let stale_cursor = initial.first_retained_sequence.unwrap();
        let burst =
            guard.query(LogQueryCursor::validate(Some(stale_cursor), None, Some(50)).unwrap());
        assert_eq!(burst.entries.len(), 50);
        assert!(burst.gap_before_cursor);
        assert_eq!(
            burst.entries.last().unwrap().sequence,
            initial.last_sequence
        );

        // Reject both cursors simultaneously.
        assert!(LogQueryCursor::validate(Some(1), Some(10), None).is_err());
    }

    #[test]
    fn retention_store_enforces_8_runs_and_4mib_and_purges_by_service() {
        let store = LogRetentionStore::default();
        for idx in 0..10 {
            let run_id = format!("run-{idx}");
            let svc_id = if idx % 2 == 0 { "svc-even" } else { "svc-odd" };
            let buf = store.register_run(svc_id, &run_id);
            let mut pem = false;
            buf.lock()
                .unwrap()
                .push_processed_line(LogStream::Stdout, "hello", false, &mut pem);
            store.mark_terminal(&run_id);
        }

        // Oldest 2 (`run-0`, `run-1`) must be evicted by `MAX_RETAINED_TERMINAL_RUNS = 8`.
        assert!(store.get_buffer("run-0").is_none());
        assert!(store.was_evicted("run-0"));
        assert!(store.get_buffer("run-1").is_none());
        assert!(store.was_evicted("run-1"));
        assert!(store.get_buffer("run-2").is_some());
        assert!(store.get_buffer("run-9").is_some());

        // Purge `svc-even` removes `run-2, 4, 6, 8` while preserving `svc-odd`.
        store.purge_service("svc-even");
        assert!(store.get_buffer("run-2").is_none());
        assert!(store.get_buffer("run-8").is_none());
        assert!(store.get_buffer("run-3").is_some());

        // Purge project services set removes `svc-odd`.
        store.purge_services(&HashSet::from(["svc-odd".to_owned()]));
        assert!(store.get_buffer("run-3").is_none());

        // 5 terminal runs * 1 MiB = 5 MiB (> 4 MiB cap) evicts oldest run even under 8-run cap.
        let store_bytes = LogRetentionStore::default();
        let chunk_4k = "z".repeat(MAX_LINE_BYTES);
        for idx in 0..5 {
            let run_id = format!("heavy-{idx}");
            let buf = store_bytes.register_run("svc-heavy", &run_id);
            {
                let mut guard = buf.lock().unwrap();
                let mut pem = false;
                for _ in 0..(MAX_RUN_LOG_BYTES / MAX_LINE_BYTES) {
                    guard.push_processed_line(LogStream::Stdout, &chunk_4k, false, &mut pem);
                }
                assert_eq!(guard.retained_bytes(), MAX_RUN_LOG_BYTES);
            }
            store_bytes.mark_terminal(&run_id);
        }
        assert!(store_bytes.get_buffer("heavy-0").is_none());
        assert!(store_bytes.was_evicted("heavy-0"));
        assert!(store_bytes.get_buffer("heavy-1").is_some());
        assert!(store_bytes.get_buffer("heavy-4").is_some());
    }
}
