use std::{
    collections::{HashMap, HashSet, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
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
pub const MAX_PEM_BLOCK_LINES: u16 = 256;
pub const PANIC_REDACTED_PLACEHOLDER: &str = "[log line omitted due to internal processing error]";
#[cfg(test)]
pub const TEST_REDACT_PANIC_SENTINEL: &str = "__DEVOS_TEST_INJECT_REDACT_PANIC__";

#[cfg(target_os = "linux")]
const READ_CHUNK_BYTES: usize = 8_192;
#[cfg(target_os = "linux")]
const COOP_YIELD_LINES: usize = 256;
const SPLIT_BOUNDARY_CARRY_BYTES: usize = 64;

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
        let (text, is_truncated, redacted) =
            prepare_log_entry(raw_text, truncated, in_pem_private_key);
        let timestamp = utc_timestamp_now();
        self.push_prepared_entry(stream, text, is_truncated, redacted, timestamp);
    }

    pub fn push_prepared_entry(
        &mut self,
        stream: LogStream,
        mut text: String,
        truncated: bool,
        redacted: bool,
        timestamp: String,
    ) {
        if text.capacity() > MAX_LINE_BYTES + 256 {
            text.shrink_to_fit();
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
                let has_more = match slice.first() {
                    Some(first) => first_retained_sequence.is_some_and(|f| f < first.sequence),
                    None => first_retained_sequence.is_some_and(|first| {
                        first <= last_sequence
                            && cursor.after_sequence.is_some_and(|after| after >= first)
                    }),
                };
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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PemBlockPhase {
    #[default]
    Idle,
    Headers,
    Body,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PemRedactState {
    phase: PemBlockPhase,
    lines_remaining: u16,
}

impl PemRedactState {
    fn from_bool(in_pem: bool) -> Self {
        if in_pem {
            Self {
                phase: PemBlockPhase::Headers,
                lines_remaining: MAX_PEM_BLOCK_LINES,
            }
        } else {
            Self::default()
        }
    }

    fn is_active(&self) -> bool {
        self.phase != PemBlockPhase::Idle && self.lines_remaining > 0
    }

    fn enter(&mut self) {
        self.phase = PemBlockPhase::Headers;
        self.lines_remaining = MAX_PEM_BLOCK_LINES;
    }

    fn reset(&mut self) {
        self.phase = PemBlockPhase::Idle;
        self.lines_remaining = 0;
    }
}

pub struct StreamFramer {
    stream: LogStream,
    pending: Vec<u8>,
    saw_cr: bool,
    overwrite_on_next_byte: bool,
    pem_state: PemRedactState,
    split_tail: String,
}

impl StreamFramer {
    pub fn new(stream: LogStream) -> Self {
        Self {
            stream,
            pending: Vec::new(),
            saw_cr: false,
            overwrite_on_next_byte: false,
            pem_state: PemRedactState::default(),
            split_tail: String::new(),
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn ingest(&mut self, bytes: &[u8], buffer: &StdMutex<RunLogBuffer>) -> usize {
        let mut chunk_timestamp: Option<String> = None;
        let mut emitted = 0usize;

        for &byte in bytes {
            if self.saw_cr {
                self.saw_cr = false;
                if byte == b'\n' {
                    self.overwrite_on_next_byte = false;
                    self.emit_complete_line(buffer, &mut chunk_timestamp);
                    emitted += 1;
                    continue;
                }
                self.overwrite_on_next_byte = true;
            }

            match byte {
                b'\n' => {
                    self.overwrite_on_next_byte = false;
                    self.emit_complete_line(buffer, &mut chunk_timestamp);
                    emitted += 1;
                }
                b'\r' => {
                    self.saw_cr = true;
                }
                _ => {
                    if self.overwrite_on_next_byte {
                        self.pending.clear();
                        self.split_tail.clear();
                        self.overwrite_on_next_byte = false;
                    }
                    if self.pending.len() >= MAX_LINE_BYTES {
                        self.emit_split_chunk(buffer, &mut chunk_timestamp);
                        emitted += 1;
                    }
                    self.pending.push(byte);
                }
            }
        }

        emitted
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
        let prepared = {
            let raw_text = String::from_utf8_lossy(&self.pending).into_owned();
            self.prepare_framed_chunk(&raw_text, false, true)
        };
        self.pending = remainder;
        self.saw_cr = false;
        self.overwrite_on_next_byte = false;
        self.push_prepared_to_buffer(prepared, buffer, None);
    }

    pub fn flush_eof(&mut self, buffer: &StdMutex<RunLogBuffer>) {
        self.saw_cr = false;
        self.overwrite_on_next_byte = false;
        if self.pending.is_empty() {
            self.split_tail.clear();
            return;
        }
        let prepared = {
            let raw_text = String::from_utf8_lossy(&self.pending).into_owned();
            self.prepare_framed_chunk(&raw_text, false, false)
        };
        self.pending.clear();
        self.split_tail.clear();
        self.push_prepared_to_buffer(prepared, buffer, None);
    }

    fn emit_complete_line(
        &mut self,
        buffer: &StdMutex<RunLogBuffer>,
        chunk_timestamp: &mut Option<String>,
    ) {
        let prepared = {
            let raw_text = String::from_utf8_lossy(&self.pending).into_owned();
            self.prepare_framed_chunk(&raw_text, false, false)
        };
        self.pending.clear();
        self.split_tail.clear();
        let ts = chunk_timestamp
            .get_or_insert_with(utc_timestamp_now)
            .clone();
        self.push_prepared_to_buffer(prepared, buffer, Some(ts));
    }

    fn emit_split_chunk(
        &mut self,
        buffer: &StdMutex<RunLogBuffer>,
        chunk_timestamp: &mut Option<String>,
    ) {
        let split_at = utf8_safe_prefix_len(&self.pending);
        let split_at = if split_at == 0 {
            self.pending.len()
        } else {
            split_at
        };
        let remainder = self.pending.split_off(split_at);
        let prepared = {
            let raw_text = String::from_utf8_lossy(&self.pending).into_owned();
            self.prepare_framed_chunk(&raw_text, true, true)
        };
        self.pending = remainder;
        let ts = chunk_timestamp
            .get_or_insert_with(utc_timestamp_now)
            .clone();
        self.push_prepared_to_buffer(prepared, buffer, Some(ts));
    }

    fn prepare_framed_chunk(
        &mut self,
        raw_text: &str,
        truncated: bool,
        keep_tail: bool,
    ) -> (String, bool, bool) {
        let prev_tail = std::mem::take(&mut self.split_tail);
        let initial_pem = self.pem_state;

        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut local_pem = initial_pem;
            let sanitized = sanitize_log_line(raw_text);

            let (mut text, redacted) = if !prev_tail.is_empty()
                && let Some(boundary_redacted) =
                    redact_split_pem_boundary(&prev_tail, &sanitized, &mut local_pem)
            {
                (boundary_redacted, true)
            } else {
                redact_log_line_with_state(&sanitized, &mut local_pem)
            };

            let next_tail = if keep_tail {
                update_split_tail(&prev_tail, &sanitized)
            } else {
                String::new()
            };

            let mut is_truncated = truncated;
            if text.len() > MAX_LINE_BYTES {
                let split = floor_char_boundary(&text, MAX_LINE_BYTES);
                text.truncate(split);
                is_truncated = true;
            }
            if text.capacity() > MAX_LINE_BYTES + 256 {
                text.shrink_to_fit();
            }

            (text, is_truncated, redacted, local_pem, next_tail)
        }));

        match outcome {
            Ok((text, is_truncated, redacted, next_pem, next_tail)) => {
                self.pem_state = next_pem;
                self.split_tail = next_tail;
                (text, is_truncated, redacted)
            }
            Err(_) => {
                let joined_raw = if prev_tail.is_empty() {
                    raw_text.to_owned()
                } else {
                    format!("{prev_tail}{raw_text}")
                };
                if let Some((_, header_end)) =
                    find_pem_private_key_marker(&joined_raw, "-----BEGIN ")
                {
                    if find_pem_private_key_marker(&joined_raw[header_end..], "-----END ").is_some()
                    {
                        self.pem_state.reset();
                    } else {
                        self.pem_state.enter();
                    }
                } else {
                    self.pem_state = initial_pem;
                }
                self.split_tail.clear();
                (PANIC_REDACTED_PLACEHOLDER.to_owned(), truncated, true)
            }
        }
    }

    fn push_prepared_to_buffer(
        &self,
        (text, truncated, redacted): (String, bool, bool),
        buffer: &StdMutex<RunLogBuffer>,
        preformatted_timestamp: Option<String>,
    ) {
        let timestamp = preformatted_timestamp.unwrap_or_else(utc_timestamp_now);
        let mut guard = lock_run_buffer(buffer);
        guard.push_prepared_entry(self.stream, text, truncated, redacted, timestamp);
    }

    #[cfg(target_os = "linux")]
    fn run_contained(
        &mut self,
        buffer: &StdMutex<RunLogBuffer>,
        op: impl FnOnce(&mut Self, &StdMutex<RunLogBuffer>),
    ) {
        if catch_unwind(AssertUnwindSafe(|| op(self, buffer))).is_err() {
            self.pending.clear();
            self.split_tail.clear();
            self.saw_cr = false;
            self.overwrite_on_next_byte = false;
            self.push_prepared_to_buffer(
                (PANIC_REDACTED_PLACEHOLDER.to_owned(), false, true),
                buffer,
                None,
            );
        }
    }
}

fn lock_run_buffer(buffer: &StdMutex<RunLogBuffer>) -> std::sync::MutexGuard<'_, RunLogBuffer> {
    buffer.lock().unwrap_or_else(|e| e.into_inner())
}

fn prepare_log_entry(
    raw_text: &str,
    truncated: bool,
    in_pem_private_key: &mut bool,
) -> (String, bool, bool) {
    let initial_pem = PemRedactState::from_bool(*in_pem_private_key);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let mut local_pem = initial_pem;
        let sanitized = sanitize_log_line(raw_text);
        let (mut text, redacted) = redact_log_line_with_state(&sanitized, &mut local_pem);
        let mut is_truncated = truncated;
        if text.len() > MAX_LINE_BYTES {
            let split = floor_char_boundary(&text, MAX_LINE_BYTES);
            text.truncate(split);
            is_truncated = true;
        }
        if text.capacity() > MAX_LINE_BYTES + 256 {
            text.shrink_to_fit();
        }
        (text, is_truncated, redacted, local_pem)
    }));

    match outcome {
        Ok((text, is_truncated, redacted, next_pem)) => {
            *in_pem_private_key = next_pem.is_active();
            (text, is_truncated, redacted)
        }
        Err(_) => {
            if let Some((_, header_end)) = find_pem_private_key_marker(raw_text, "-----BEGIN ")
                && find_pem_private_key_marker(&raw_text[header_end..], "-----END ").is_none()
            {
                *in_pem_private_key = true;
            } else {
                *in_pem_private_key = initial_pem.is_active();
            }
            (PANIC_REDACTED_PLACEHOLDER.to_owned(), truncated, true)
        }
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

#[cfg(target_os = "linux")]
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
    let mut lines_since_yield = 0usize;

    loop {
        if *cancel_rx.borrow_and_update() {
            framer.run_contained(&buffer, |f, b| f.flush_eof(b));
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
                framer.run_contained(&buffer, |f, b| f.flush_eof(b));
                break;
            }
            Step::Read(Ok(0)) => {
                framer.run_contained(&buffer, |f, b| f.flush_eof(b));
                break;
            }
            Step::Read(Ok(n)) => {
                let mut emitted = 0usize;
                framer.run_contained(&buffer, |f, b| {
                    emitted = f.ingest(&chunk[..n], b);
                });
                lines_since_yield = lines_since_yield.saturating_add(emitted);
                if lines_since_yield >= COOP_YIELD_LINES {
                    lines_since_yield = 0;
                    tokio::task::yield_now().await;
                }
            }
            Step::Read(Err(err)) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Step::Read(Err(_)) => {
                framer.run_contained(&buffer, |f, b| f.flush_eof(b));
                break;
            }
            Step::IdleFlush => {
                framer.run_contained(&buffer, |f, b| f.flush_idle(b));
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
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RetentionInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn register_run(&self, service_id: &str, run_id: &str) -> Arc<StdMutex<RunLogBuffer>> {
        let buffer = Arc::new(StdMutex::new(RunLogBuffer::new(
            service_id.to_owned(),
            run_id.to_owned(),
        )));
        let mut inner = self.lock_inner();
        inner
            .active_runs
            .insert(run_id.to_owned(), Arc::clone(&buffer));
        buffer
    }

    pub fn mark_terminal(&self, run_id: &str) {
        let mut inner = self.lock_inner();
        let Some(buffer) = inner.active_runs.remove(run_id) else {
            return;
        };
        inner.terminal_runs.insert(run_id.to_owned(), buffer);
        inner.terminal_order.push_back(run_id.to_owned());
        inner.enforce_terminal_caps();
    }

    pub fn get_buffer(&self, run_id: &str) -> Option<Arc<StdMutex<RunLogBuffer>>> {
        let inner = self.lock_inner();
        inner
            .active_runs
            .get(run_id)
            .or_else(|| inner.terminal_runs.get(run_id))
            .cloned()
    }

    pub fn was_evicted(&self, run_id: &str) -> bool {
        self.lock_inner().evicted_set.contains(run_id)
    }

    pub fn purge_service(&self, service_id: &str) {
        let mut inner = self.lock_inner();
        inner.purge_matching(|svc_id| svc_id == service_id);
    }

    pub fn purge_services(&self, service_ids: &HashSet<String>) {
        if service_ids.is_empty() {
            return;
        }
        let mut inner = self.lock_inner();
        inner.purge_matching(|svc_id| service_ids.contains(svc_id));
    }

    pub fn clear_all(&self) {
        let mut inner = self.lock_inner();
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
            .map(|buf| lock_run_buffer(buf).retained_bytes())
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
            let remove = matches_service(lock_run_buffer(buf).service_id());
            if remove {
                removed_runs.insert(run_id.clone());
            }
            !remove
        });
        self.terminal_runs.retain(|run_id, buf| {
            let remove = matches_service(lock_run_buffer(buf).service_id());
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

/// Best-effort secret redaction with bounded PEM continuation state. Never reads `.env` files or host secret values.
pub fn redact_log_line(input: &str, in_pem_private_key: &mut bool) -> (String, bool) {
    let mut state = PemRedactState::from_bool(*in_pem_private_key);
    let out = redact_log_line_with_state(input, &mut state);
    *in_pem_private_key = state.is_active();
    out
}

fn redact_log_line_with_state(input: &str, pem_state: &mut PemRedactState) -> (String, bool) {
    #[cfg(test)]
    if input.contains(TEST_REDACT_PANIC_SENTINEL) {
        panic!("injected test panic in redact_log_line");
    }

    if let Some(pem_redacted) = redact_pem_line_with_state(input, pem_state) {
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

fn find_pem_private_key_marker(input: &str, opener: &str) -> Option<(usize, usize)> {
    let mut search_from = 0usize;
    while let Some(rel) = input[search_from..].find(opener) {
        let start = search_from + rel;
        let mid_start = start + opener.len();
        let rest = &input[mid_start..];
        let max_scan = floor_char_boundary(rest, 64);
        if let Some(pk_rel) = rest[..max_scan].find("PRIVATE KEY") {
            let mid = &rest[..pk_rel];
            let valid_mid = mid.len() <= 48
                && mid.bytes().all(|b| {
                    b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b' ' | b'-')
                });
            if valid_mid {
                let after_pk = mid_start + pk_rel + "PRIVATE KEY".len();
                if input[after_pk..].starts_with(" BLOCK-----") {
                    return Some((start, after_pk + " BLOCK-----".len()));
                }
                if input[after_pk..].starts_with("-----") {
                    return Some((start, after_pk + "-----".len()));
                }
            }
        }
        search_from = mid_start;
    }
    None
}

fn update_split_tail(prev_tail: &str, current_chunk: &str) -> String {
    let mut combined = String::with_capacity(prev_tail.len() + SPLIT_BOUNDARY_CARRY_BYTES);
    combined.push_str(prev_tail);
    if current_chunk.len() <= SPLIT_BOUNDARY_CARRY_BYTES {
        combined.push_str(current_chunk);
    } else {
        let mut start = current_chunk.len() - SPLIT_BOUNDARY_CARRY_BYTES;
        while start < current_chunk.len() && !current_chunk.is_char_boundary(start) {
            start += 1;
        }
        combined.push_str(&current_chunk[start..]);
    }
    if combined.len() <= SPLIT_BOUNDARY_CARRY_BYTES {
        return combined;
    }
    let mut trim_from = combined.len() - SPLIT_BOUNDARY_CARRY_BYTES;
    while trim_from < combined.len() && !combined.is_char_boundary(trim_from) {
        trim_from += 1;
    }
    combined[trim_from..].to_owned()
}

fn redact_split_pem_boundary(
    prev_tail: &str,
    sanitized: &str,
    pem_state: &mut PemRedactState,
) -> Option<String> {
    #[cfg(test)]
    if sanitized.contains(TEST_REDACT_PANIC_SENTINEL) {
        panic!("injected test panic in redact_split_pem_boundary");
    }

    let head_len = floor_char_boundary(sanitized, SPLIT_BOUNDARY_CARRY_BYTES);
    let mut joined = String::with_capacity(prev_tail.len() + head_len);
    joined.push_str(prev_tail);
    joined.push_str(&sanitized[..head_len]);
    let tail_len = prev_tail.len();

    if let Some((m_start, m_end)) = find_pem_private_key_marker(&joined, "-----BEGIN ")
        && m_start < tail_len
        && m_end > tail_len
    {
        let chunk_after = m_end - tail_len;
        let has_end = find_pem_private_key_marker(&sanitized[chunk_after..], "-----END ").is_some();
        if has_end {
            pem_state.reset();
            return Some(
                "-----BEGIN [REDACTED PRIVATE KEY]----- -----END [REDACTED PRIVATE KEY]-----"
                    .to_owned(),
            );
        }
        pem_state.enter();
        return Some("-----BEGIN [REDACTED PRIVATE KEY]-----".to_owned());
    }

    if pem_state.is_active()
        && let Some((m_start, m_end)) = find_pem_private_key_marker(&joined, "-----END ")
        && m_start < tail_len
        && m_end > tail_len
    {
        pem_state.reset();
        return Some("-----END [REDACTED PRIVATE KEY]-----".to_owned());
    }

    None
}

fn is_base64_alphabet(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/'
}

fn is_valid_pem_armor_header(input: &str) -> bool {
    let trimmed = input.trim_start_matches([' ', '\t']);
    let Some(colon_idx) = trimmed.find(':') else {
        return false;
    };
    let key = &trimmed[..colon_idx];
    let val = &trimmed[colon_idx + 1..];
    if key.is_empty() || key.len() > 32 || !val.starts_with([' ', '\t']) {
        return false;
    }
    if !val.bytes().all(|b| matches!(b, 0x20..=0x7e | b'\t')) {
        return false;
    }
    let key_bytes = key.as_bytes();
    if !key_bytes[0].is_ascii_alphabetic()
        || !key_bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        return false;
    }
    key.contains('-')
        || ["version", "comment", "messageid", "hash", "charset"]
            .iter()
            .any(|known| key.eq_ignore_ascii_case(known))
}

fn is_valid_pem_base64_line(input: &str) -> bool {
    let trimmed = input.trim_matches([' ', '\t']);
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes.len() == 5 && bytes[0] == b'=' {
        return bytes[1..].iter().all(|b| is_base64_alphabet(*b));
    }
    let eq_count = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if eq_count > 2 || bytes.len() <= eq_count {
        return false;
    }
    let body = &bytes[..bytes.len() - eq_count];
    body.len() >= 2 && body.iter().all(|b| is_base64_alphabet(*b))
}

fn redact_pem_line_with_state(input: &str, pem_state: &mut PemRedactState) -> Option<String> {
    if let Some((begin_idx, header_end)) = find_pem_private_key_marker(input, "-----BEGIN ") {
        let has_end = find_pem_private_key_marker(&input[header_end..], "-----END ").is_some();
        if has_end {
            pem_state.reset();
        } else {
            pem_state.enter();
        }
        let prefix = &input[..begin_idx];
        return Some(if has_end {
            format!(
                "{prefix}-----BEGIN [REDACTED PRIVATE KEY]----- -----END [REDACTED PRIVATE KEY]-----"
            )
        } else {
            format!("{prefix}-----BEGIN [REDACTED PRIVATE KEY]-----")
        });
    }

    if pem_state.is_active() {
        if find_pem_private_key_marker(input, "-----END ").is_some() {
            pem_state.reset();
            return Some("-----END [REDACTED PRIVATE KEY]-----".to_owned());
        }

        let valid_continuation = match pem_state.phase {
            PemBlockPhase::Idle => false,
            PemBlockPhase::Headers => {
                if input.trim_matches([' ', '\t']).is_empty() {
                    pem_state.phase = PemBlockPhase::Body;
                    true
                } else if is_valid_pem_armor_header(input) {
                    true
                } else if is_valid_pem_base64_line(input) {
                    pem_state.phase = PemBlockPhase::Body;
                    true
                } else {
                    false
                }
            }
            PemBlockPhase::Body => is_valid_pem_base64_line(input),
        };

        if valid_continuation {
            pem_state.lines_remaining = pem_state.lines_remaining.saturating_sub(1);
            if pem_state.lines_remaining == 0 {
                pem_state.reset();
            }
            return Some("[REDACTED PRIVATE KEY]".to_owned());
        }

        pem_state.reset();
    } else {
        pem_state.reset();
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
        let scheme_start = rfind_after_char(&text[..sep_idx], |ch| {
            !(ch.is_ascii_alphanumeric() || ch == '+')
        });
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

fn find_ascii_case_insensitive(haystack: &str, needle_lower_ascii: &[u8]) -> Option<usize> {
    debug_assert!(!needle_lower_ascii.is_empty());
    let bytes = haystack.as_bytes();
    if bytes.len() < needle_lower_ascii.len() {
        return None;
    }
    let first_lower = needle_lower_ascii[0];
    let first_upper = first_lower.to_ascii_uppercase();
    let max_start = bytes.len() - needle_lower_ascii.len();
    let mut idx = 0usize;
    while idx <= max_start {
        let b = bytes[idx];
        if (b == first_lower || b == first_upper)
            && bytes[idx..idx + needle_lower_ascii.len()].eq_ignore_ascii_case(needle_lower_ascii)
        {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

fn match_header_colon_end(text: &str, hdr_idx: usize, name_len: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut after_name = hdr_idx + name_len;
    if hdr_idx > 0 && matches!(bytes[hdr_idx - 1], b'"' | b'\'') {
        let quote = bytes[hdr_idx - 1];
        if hdr_idx >= 2
            && bytes[hdr_idx - 2] == b'\\'
            && bytes.get(after_name..after_name + 2)
                == Some(if quote == b'"' { b"\\\"" } else { b"\\'" })
        {
            after_name += 2;
        } else if bytes.get(after_name) == Some(&quote) {
            after_name += 1;
        }
    }
    while matches!(bytes.get(after_name), Some(b' ' | b'\t')) {
        after_name += 1;
    }
    if bytes.get(after_name) != Some(&b':') {
        return None;
    }
    let after_colon = after_name + 1;
    if bytes.get(after_colon..after_colon + 2) == Some(b"//") {
        return None;
    }
    Some(after_colon)
}

fn skip_auth_scheme_prefix(text: &str, mut val_start: usize, limit_end: usize) -> usize {
    for scheme in ["bearer", "basic", "token"] {
        if val_start + scheme.len() < limit_end
            && text
                .get(val_start..val_start + scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
        {
            let after_scheme = val_start + scheme.len();
            if text[after_scheme..limit_end]
                .chars()
                .next()
                .is_some_and(|c| c == ' ' || c == '\t')
            {
                val_start = after_scheme;
                while let Some(ch) = text[val_start..limit_end].chars().next() {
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
    val_start
}

fn redact_auth_headers_in_place(text: &mut String) -> bool {
    const HEADERS: &[(&[u8], bool)] = &[
        (b"authorization", true),
        (b"proxy-authorization", true),
        (b"cookie", false),
        (b"set-cookie", false),
        (b"x-api-key", false),
    ];

    let mut changed = false;
    let mut pos = 0usize;

    while pos < text.len() {
        if !text.as_bytes()[pos..].contains(&b':') {
            break;
        }
        let mut earliest: Option<(usize, usize, bool)> = None;

        for &(header, has_auth_scheme) in HEADERS {
            let mut offset = pos;
            while offset < text.len() {
                let Some(found) = find_ascii_case_insensitive(&text[offset..], header) else {
                    break;
                };
                let abs = offset + found;
                let boundary_ok = abs == 0
                    || !text[..abs]
                        .chars()
                        .next_back()
                        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
                if boundary_ok
                    && let Some(after_colon) = match_header_colon_end(text, abs, header.len())
                {
                    if earliest.is_none_or(|(best_abs, _, _)| abs < best_abs) {
                        earliest = Some((abs, after_colon, has_auth_scheme));
                    }
                    break;
                }
                offset = abs + header.len();
            }
        }

        let Some((hdr_idx, after_colon, has_auth_scheme)) = earliest else {
            break;
        };

        let mut val_start = after_colon;
        while let Some(ch) = text[val_start..].chars().next() {
            if ch == ' ' || ch == '\t' {
                val_start += ch.len_utf8();
            } else {
                break;
            }
        }

        let mut closing_quote_idx: Option<usize> = None;
        if let Some(first_ch) = text[val_start..].chars().next()
            && (first_ch == '"' || first_ch == '\'')
        {
            let content_start = val_start + 1;
            closing_quote_idx =
                find_closing_quote(&text[content_start..], first_ch).map(|rel| content_start + rel);
            val_start = content_start;
            let bound = closing_quote_idx.unwrap_or(text.len());
            while let Some(ch) = text[val_start..bound].chars().next() {
                if ch == ' ' || ch == '\t' {
                    val_start += ch.len_utf8();
                } else {
                    break;
                }
            }
            if has_auth_scheme {
                val_start = skip_auth_scheme_prefix(text, val_start, bound);
            }
        } else {
            if has_auth_scheme {
                val_start = skip_auth_scheme_prefix(text, val_start, text.len());
            }
            if let Some(first_ch) = text[val_start..].chars().next()
                && (first_ch == '"' || first_ch == '\'')
            {
                let content_start = val_start + 1;
                closing_quote_idx = find_closing_quote(&text[content_start..], first_ch)
                    .map(|rel| content_start + rel);
                val_start = content_start;
            }
        }

        let val_end = if let Some(q_end) = closing_quote_idx {
            q_end
        } else if has_auth_scheme {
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
            let old_len = trimmed_end - val_start;
            text.replace_range(val_start..trimmed_end, "[REDACTED]");
            changed = true;
            pos = match closing_quote_idx {
                Some(q_end) => q_end - old_len + "[REDACTED]".len() + 1,
                None => val_start + "[REDACTED]".len(),
            };
        } else {
            pos = match closing_quote_idx {
                Some(q_end) => q_end + 1,
                None => trimmed_end.max(after_colon).max(hdr_idx + 1),
            };
        }
    }

    changed
}

fn redact_standalone_bearer_in_place(text: &mut String) -> bool {
    let mut changed = false;
    let mut search_from = 0usize;

    while search_from < text.len() {
        let Some(rel) = find_ascii_case_insensitive(&text[search_from..], b"bearer ") else {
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
            let advance = if tok_len > 0 {
                tok_len
            } else {
                text[tok_start..].chars().next().map_or(0, char::len_utf8)
            };
            search_from = tok_start + advance;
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
    let trimmed = raw_key.trim_start_matches('-');
    let mut out = String::with_capacity(trimmed.len() + 4);
    let mut chars = trimmed.chars().peekable();
    let mut prev_raw: Option<char> = None;
    let mut prev_was_lower_run = false;

    while let Some(ch) = chars.next() {
        if ch == '-' || ch == '.' || ch == '_' {
            if !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
            prev_raw = Some('_');
            prev_was_lower_run = false;
            continue;
        }

        if ch.is_ascii_uppercase() {
            let next_is_lower = chars.peek().is_some_and(char::is_ascii_lowercase);
            let need_underscore = match prev_raw {
                Some(p) if p.is_ascii_lowercase() => true,
                Some(p) if p.is_ascii_digit() && (prev_was_lower_run || next_is_lower) => true,
                Some(p) if p.is_ascii_uppercase() && next_is_lower => true,
                _ => false,
            };
            if need_underscore && !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
            out.push(ch);
            prev_raw = Some(ch);
            prev_was_lower_run = false;
        } else if ch.is_ascii_lowercase() {
            out.push(ch.to_ascii_uppercase());
            prev_raw = Some(ch);
            prev_was_lower_run = true;
        } else if ch.is_ascii_digit() {
            out.push(ch);
            prev_raw = Some(ch);
        } else {
            out.push(ch);
            prev_raw = Some(ch);
            prev_was_lower_run = false;
        }
    }

    out
}

fn rfind_after_char(s: &str, pred: impl Fn(char) -> bool) -> usize {
    s.char_indices()
        .rev()
        .find(|&(_, ch)| pred(ch))
        .map_or(0, |(idx, ch)| idx + ch.len_utf8())
}

fn redact_denied_key_equals_in_place(text: &mut String) -> bool {
    let mut changed = false;
    let mut search_from = 0usize;

    while let Some(rel) = text[search_from..].find('=') {
        let eq_idx = search_from + rel;
        let key_start = rfind_after_char(&text[..eq_idx], |ch| {
            !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        });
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
            let key_start = rfind_after_char(left, |ch| {
                !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
            });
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

fn is_already_redacted_auth_value(s: &str) -> bool {
    let trimmed = s.trim_matches([' ', '\t']);
    if trimmed == "[REDACTED]" {
        return true;
    }
    for scheme in ["bearer", "basic", "token"] {
        if trimmed.len() > scheme.len()
            && trimmed
                .get(..scheme.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(scheme))
        {
            let rest = trimmed[scheme.len()..].trim_start_matches([' ', '\t']);
            if rest == "[REDACTED]" || rest == "\"[REDACTED]\"" || rest == "'[REDACTED]'" {
                return true;
            }
        }
    }
    false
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
        if inner.is_empty() || is_already_redacted_auth_value(inner) {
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
    if ["bearer", "basic", "token"]
        .iter()
        .any(|scheme| candidate.eq_ignore_ascii_case(scheme))
    {
        let after_scheme = rest[end_rel..].trim_start_matches([' ', '\t']);
        if after_scheme.starts_with("[REDACTED]")
            || after_scheme.starts_with("\"[REDACTED]\"")
            || after_scheme.starts_with("'[REDACTED]'")
        {
            return None;
        }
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

    #[test]
    fn repro_f01_site1_url_userinfo_multibyte_before_scheme() {
        let mut pem = false;
        let line = "Khởi động máy chủ tại “http://localhost:5173” 🚀";
        let (out, redacted) = redact_log_line(line, &mut pem);
        assert!(!redacted);
        assert_eq!(out, line);

        let (secret_out, secret_redacted) = redact_log_line(
            "Kết nối 🚀“postgres://dev:bí_mật@127.0.0.1:5432/app”",
            &mut pem,
        );
        assert!(secret_redacted);
        assert_eq!(
            secret_out,
            "Kết nối 🚀“postgres://[REDACTED]@127.0.0.1:5432/app”"
        );
    }

    #[test]
    fn repro_f01_site2_auth_header_multibyte_value() {
        let mut pem = false;
        let (out, redacted) =
            redact_log_line("Tiêu đề 🚀 Authorization: 🚀“bí_mật_token”", &mut pem);
        assert!(redacted);
        assert!(!out.contains("bí_mật_token"));
        assert_eq!(out, "Tiêu đề 🚀 Authorization: [REDACTED]");
    }

    #[test]
    fn repro_f01_site3_standalone_bearer_multibyte_token() {
        let mut pem = false;
        let line = "Xác thực Bearer “🚀_không_phải_jwt” hoàn tất";
        let (out, redacted) = redact_log_line(line, &mut pem);
        assert!(!redacted);
        assert_eq!(out, line);
    }

    #[test]
    fn repro_f01_site4_denied_key_equals_multibyte_before_eq() {
        let mut pem = false;
        let line = "Khởi tạo “tên=devos” 🚀API_KEY=không_khớp";
        let (out, redacted) = redact_log_line(line, &mut pem);
        assert!(!redacted);
        assert_eq!(out, line);

        let (secret_out, secret_redacted) =
            redact_log_line("Cấu hình\u{00a0}API_KEY=shh_bí_mật 🚀", &mut pem);
        assert!(secret_redacted);
        assert_eq!(secret_out, "Cấu hình\u{00a0}API_KEY=[REDACTED] 🚀");
    }

    #[test]
    fn repro_f01_site5_denied_colon_kv_multibyte_before_colon() {
        let mut pem = false;
        let line = "Lỗi: kết nối “trạng_thái”: sẵn sàng 🚀";
        let (out, redacted) = redact_log_line(line, &mut pem);
        assert!(!redacted);
        assert_eq!(out, line);
    }

    #[test]
    fn poisoned_run_log_buffer_and_retention_store_recover_and_purge_without_panicking() {
        let store = Arc::new(LogRetentionStore::default());
        let buf = store.register_run("svc-poison", "run-poison");

        // Poison the RunLogBuffer mutex directly on a worker thread.
        let buf_for_poison = Arc::clone(&buf);
        let _ = std::thread::spawn(move || {
            let mut guard = buf_for_poison.lock().unwrap();
            let mut pem = false;
            guard.push_processed_line(LogStream::Stdout, "before-poison", false, &mut pem);
            panic!("intentional RunLogBuffer mutex poison");
        })
        .join();
        assert!(buf.lock().is_err());

        // Poison the LogRetentionStore mutex as well.
        let store_for_poison = Arc::clone(&store);
        let _ = std::thread::spawn(move || {
            let _guard = store_for_poison.inner.lock().unwrap();
            panic!("intentional LogRetentionStore mutex poison");
        })
        .join();
        assert!(store.inner.lock().is_err());

        // StreamFramer must still record lines into a poisoned buffer AND contain redaction panics fail-closed.
        let mut framer = StreamFramer::new(LogStream::Stdout);
        let panic_line = format!(
            "-----BEGIN RSA PRIVATE KEY----- {TEST_REDACT_PANIC_SENTINEL} API_KEY=leak_me\n"
        );
        framer.ingest(panic_line.as_bytes(), &buf);
        framer.ingest(b"MIIEpAIBAAKCAQEAsecretpembody==\n", &buf);
        framer.ingest(b"-----END RSA PRIVATE KEY-----\n", &buf);
        framer.ingest("Sau khi hồi phục 🚀\n".as_bytes(), &buf);

        let fetched = store
            .get_buffer("run-poison")
            .expect("poisoned store must still return active buffer");
        let snap =
            lock_run_buffer(&fetched).query(LogQueryCursor::validate(None, None, None).unwrap());
        assert_eq!(snap.entries.len(), 5);
        assert_eq!(snap.entries[0].text, "before-poison");
        assert_eq!(snap.entries[1].text, PANIC_REDACTED_PLACEHOLDER);
        assert!(snap.entries[1].redacted);
        assert_eq!(snap.entries[2].text, "[REDACTED PRIVATE KEY]");
        assert!(snap.entries[2].redacted);
        assert_eq!(snap.entries[3].text, "-----END [REDACTED PRIVATE KEY]-----");
        assert_eq!(snap.entries[4].text, "Sau khi hồi phục 🚀");
        assert!(
            snap.entries.iter().all(
                |e| !e.text.contains("leak_me") && !e.text.contains(TEST_REDACT_PANIC_SENTINEL)
            )
        );

        // Terminal retention accounting and service/project purges must succeed on poisoned buffers.
        store.mark_terminal("run-poison");
        assert!(store.lock_inner().total_terminal_bytes() > 0);
        store.purge_service("svc-poison");
        assert!(store.get_buffer("run-poison").is_none());
    }

    #[test]
    fn utf8_fuzz_property_sanitize_and_redact_never_panic_across_multibyte_and_delimiters() {
        struct SplitMix64(u64);
        impl SplitMix64 {
            fn next_u64(&mut self) -> u64 {
                self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^ (z >> 31)
            }

            fn next_usize(&mut self, upper_exclusive: usize) -> usize {
                (self.next_u64() as usize) % upper_exclusive
            }
        }

        const TOKENS: &[&str] = &[
            "",
            " ",
            "\t",
            "\u{00a0}",
            ":",
            "=",
            "://",
            "http://",
            "https://",
            "postgres://",
            "mongodb+srv://",
            "@",
            "[::1]",
            "/",
            "?",
            "&",
            ";",
            ",",
            "\"",
            "'",
            "\\",
            "“",
            "”",
            "‘",
            "’",
            "•",
            "→",
            "：",
            "Lỗi",
            "tên",
            "mật_khẩu",
            "trạng_thái",
            "é",
            "ñ",
            "接続",
            "🚀",
            "🔑",
            "🦀",
            "\u{202e}",
            "\u{2066}",
            "\u{009b}31m",
            "\u{009d}8;;x\x07",
            "\x1b[32m",
            "\x1b]0;title\x1b\\",
            "Authorization:",
            "Proxy-Authorization:",
            "Cookie:",
            "Set-Cookie:",
            "X-Api-Key:",
            "Bearer",
            "Bearer ",
            "Basic ",
            "Token ",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "ghp_1234567890abcdef1234",
            "AKIAIOSFODNN7EXAMPLE",
            "API_KEY",
            "client_secret",
            "accessToken",
            "--api-key",
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----END RSA PRIVATE KEY-----",
        ];

        // 1. Deterministic exhaustive triples around critical delimiters and multi-byte tokens.
        let critical = [
            "“",
            "”",
            "Lỗi",
            "tên",
            "🚀",
            "\u{00a0}",
            ":",
            "=",
            "://",
            "http://u:p@h",
            "Authorization: ",
            "Bearer ",
            "API_KEY",
            "\"",
            "'",
        ];
        let mut pem = false;
        for a in critical {
            for b in critical {
                for c in critical {
                    let line = format!("{a}{b}{c}");
                    let clean = sanitize_log_line(&line);
                    let _ = redact_log_line(&clean, &mut pem);
                    let _ = redact_log_line(&line, &mut pem);
                }
            }
        }

        // 2. 5,000 seeded randomized multi-byte + delimiter lines and arbitrary byte-split framing.
        let mut rng = SplitMix64(0xD370_5F01_2026_0330);
        let buf = StdMutex::new(RunLogBuffer::new("svc-fuzz".into(), "run-fuzz".into()));
        let mut framer = StreamFramer::new(LogStream::Stdout);
        let mut raw_pem = false;

        for idx in 0..5_000 {
            let count = rng.next_usize(24);
            let mut line = String::new();
            for _ in 0..count {
                line.push_str(TOKENS[rng.next_usize(TOKENS.len())]);
            }
            let sanitized = sanitize_log_line(&line);
            let (redacted_clean, _) = redact_log_line(&sanitized, &mut pem);
            let (redacted_raw, _) = redact_log_line(&line, &mut raw_pem);
            assert!(redacted_clean.is_char_boundary(redacted_clean.len()));
            assert!(redacted_raw.is_char_boundary(redacted_raw.len()));

            // Exercise StreamFramer chunk splitting at arbitrary mid-UTF-8 byte boundaries too.
            if idx % 10 == 0 {
                let mut bytes = line.into_bytes();
                if rng.next_usize(4) == 0 {
                    bytes.push(0xff);
                }
                bytes.push(b'\n');
                let mut offset = 0usize;
                while offset < bytes.len() {
                    let step = 1 + rng.next_usize(7);
                    let end = (offset + step).min(bytes.len());
                    framer.ingest(&bytes[offset..end], &buf);
                    if rng.next_usize(8) == 0 {
                        framer.flush_idle(&buf);
                    }
                    offset = end;
                }
            }
        }
        framer.flush_eof(&buf);
        assert!(lock_run_buffer(&buf).next_sequence > 1);
    }

    #[test]
    fn quoted_auth_headers_json_auth_and_camel_case_secret_keys_are_redacted_while_preserving_env()
    {
        let mut pem = false;

        // 1. Quoted header values (`Authorization: "Basic ..."`, `Authorization: 'Token ...'`, `Cookie: "..."`)
        let (quoted_hdr, r1) = redact_log_line(
            "Authorization: \"Basic dXNlcjpwYXNz\" Proxy-Authorization: 'Token s3cr3t' Cookie: \"sid=abc; role=admin\" ok=1",
            &mut pem,
        );
        assert!(r1);
        assert_eq!(
            quoted_hdr,
            "Authorization: \"Basic [REDACTED]\" Proxy-Authorization: 'Token [REDACTED]' Cookie: \"[REDACTED]\" ok=1"
        );

        // 2. JSON / quoted header names (`"authorization": ...`, `'x-api-key': ...`, `"set-cookie": ...`)
        let (json_hdr, r2) = redact_log_line(
            "{\"authorization\": \"Bearer short_tok\", 'x-api-key': 'k_123', \"set-cookie\": \"id=99\", \"status\": 200}",
            &mut pem,
        );
        assert!(r2);
        assert_eq!(
            json_hdr,
            "{\"authorization\": \"Bearer [REDACTED]\", 'x-api-key': '[REDACTED]', \"set-cookie\": \"[REDACTED]\", \"status\": 200}"
        );

        // 3. `camelCase` and `a0A` secret keys in JSON and `key=value`, while keeping `env=production` untouched!
        assert_eq!(normalize_secret_key_candidate("privateKey"), "PRIVATE_KEY");
        assert_eq!(normalize_secret_key_candidate("accessKey"), "ACCESS_KEY");
        assert_eq!(normalize_secret_key_candidate("authKey"), "AUTH_KEY");
        assert_eq!(normalize_secret_key_candidate("sessionId"), "SESSION_ID");
        assert_eq!(normalize_secret_key_candidate("sessionKey"), "SESSION_KEY");
        assert_eq!(
            normalize_secret_key_candidate("databaseUrl"),
            "DATABASE_URL"
        );
        assert_eq!(normalize_secret_key_candidate("redisUrl"), "REDIS_URL");
        assert_eq!(
            normalize_secret_key_candidate("oauth2AccessKey"),
            "OAUTH2_ACCESS_KEY"
        );

        let (camel_out, r3) = redact_log_line(
            "env=production {\"privateKey\":\"pk_1\",\"accessKey\":\"ak_2\",\"authKey\":\"au_3\",\"sessionId\":\"s_4\",\"sessionKey\":\"sk_5\",\"databaseUrl\":\"sqlite://mem\",\"redisUrl\":\"tcp://cache\",\"oauth2AccessKey\":\"oa_6\",\"port\":3000}",
            &mut pem,
        );
        assert!(r3);
        assert!(camel_out.starts_with("env=production "));
        for leaked in [
            "pk_1",
            "ak_2",
            "au_3",
            "s_4",
            "sk_5",
            "sqlite://mem",
            "tcp://cache",
            "oa_6",
        ] {
            assert!(
                !camel_out.contains(leaked),
                "leaked {leaked} in {camel_out}"
            );
        }
        assert!(camel_out.contains("\"port\":3000"));
    }

    #[test]
    fn pem_and_pgp_blocks_handle_split_headers_unclosed_error_lines_and_256_line_cap() {
        // 1. PGP PRIVATE KEY BLOCK with RFC-4880 armor headers, blank line, base64, and `=CRC24` checksum.
        let pgp_buf = StdMutex::new(RunLogBuffer::new("svc-pgp".into(), "run-pgp".into()));
        let mut pgp_framer = StreamFramer::new(LogStream::Stdout);
        pgp_framer.ingest(
            b"-----BEGIN PGP PRIVATE KEY BLOCK-----\n\
              Version: GnuPG v2\n\
              \n\
              lQdGBGY1234BEACsecretpgpbody+/0123==\n\
              =twTO\n\
              -----END PGP PRIVATE KEY BLOCK-----\n\
              Server ready on port 4000\n",
            &pgp_buf,
        );
        let pgp_snap = pgp_buf
            .lock()
            .unwrap()
            .query(LogQueryCursor::validate(None, None, None).unwrap());
        assert_eq!(pgp_snap.entries.len(), 7);
        assert_eq!(
            pgp_snap.entries[0].text,
            "-----BEGIN [REDACTED PRIVATE KEY]-----"
        );
        for entry in &pgp_snap.entries[1..5] {
            assert_eq!(entry.text, "[REDACTED PRIVATE KEY]");
            assert!(entry.redacted);
        }
        assert_eq!(
            pgp_snap.entries[5].text,
            "-----END [REDACTED PRIVATE KEY]-----"
        );
        assert_eq!(pgp_snap.entries[6].text, "Server ready on port 4000");
        assert!(!pgp_snap.entries[6].redacted);

        // 2. PEM header split across 4,096B forced chunk boundary AND 250ms idle flush boundary.
        let split_buf = StdMutex::new(RunLogBuffer::new("svc-split".into(), "run-split".into()));
        let mut split_framer = StreamFramer::new(LogStream::Stderr);
        let prefix_len = MAX_LINE_BYTES - "-----BEGIN RSA ".len();
        let mut first_4k = "P".repeat(prefix_len);
        first_4k.push_str("-----BEGIN RSA ");
        assert_eq!(first_4k.len(), MAX_LINE_BYTES);
        split_framer.ingest(first_4k.as_bytes(), &split_buf);
        split_framer.ingest(
            b"PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-256-CBC,AABB\n\nMIIEpAIBAAKCAQEAsecret4ksplit==\n-----END RSA ",
            &split_buf,
        );
        split_framer.flush_idle(&split_buf);
        split_framer.ingest(b"PRIVATE KEY-----\nafter-split-ok\n", &split_buf);

        let split_snap = split_buf
            .lock()
            .unwrap()
            .query(LogQueryCursor::validate(None, None, None).unwrap());
        let all_split_text: Vec<&str> =
            split_snap.entries.iter().map(|e| e.text.as_str()).collect();
        assert!(
            all_split_text
                .iter()
                .all(|t| !t.contains("secret4ksplit") && !t.contains("AES-256-CBC")),
            "split PEM header leaked body: {all_split_text:?}"
        );
        assert_eq!(*all_split_text.last().unwrap(), "after-split-ok");

        // 3. Unclosed error message `Error: expected -----BEGIN PRIVATE KEY-----` exits PEM mode immediately
        //    on the next normal log line without blacking out subsequent logs!
        let err_buf = StdMutex::new(RunLogBuffer::new("svc-err".into(), "run-err".into()));
        let mut err_framer = StreamFramer::new(LogStream::Stderr);
        err_framer.ingest(
            b"Error: expected -----BEGIN PRIVATE KEY-----\n\
              INFO listening on http://127.0.0.1:5173\n\
              env=development ready\n",
            &err_buf,
        );
        let err_snap = err_buf
            .lock()
            .unwrap()
            .query(LogQueryCursor::validate(None, None, None).unwrap());
        assert_eq!(err_snap.entries.len(), 3);
        assert_eq!(
            err_snap.entries[0].text,
            "Error: expected -----BEGIN [REDACTED PRIVATE KEY]-----"
        );
        assert_eq!(
            err_snap.entries[1].text,
            "INFO listening on http://127.0.0.1:5173"
        );
        assert!(!err_snap.entries[1].redacted);
        assert_eq!(err_snap.entries[2].text, "env=development ready");
        assert!(!err_snap.entries[2].redacted);

        // 4. Unclosed base64 stream after `-----BEGIN PRIVATE KEY-----` is bounded to `MAX_PEM_BLOCK_LINES` (256).
        let cap_buf = StdMutex::new(RunLogBuffer::new("svc-cap".into(), "run-cap".into()));
        let mut cap_framer = StreamFramer::new(LogStream::Stdout);
        cap_framer.ingest(b"-----BEGIN PRIVATE KEY-----\n", &cap_buf);
        for _ in 0..260 {
            cap_framer.ingest(b"MIIEpAIBAAKCAQEAvalidbase64line0123456789==\n", &cap_buf);
        }
        let cap_snap = cap_buf
            .lock()
            .unwrap()
            .query(LogQueryCursor::validate(None, None, Some(500)).unwrap());
        assert_eq!(cap_snap.entries.len(), 261);
        assert!(cap_snap.entries[1..=256].iter().all(|e| e.redacted));
        assert!(!cap_snap.entries[257].redacted);
    }

    #[test]
    fn incremental_empty_after_sequence_cursor_preserves_has_more_before_and_shrinks_oversized_capacity()
     {
        let buf = StdMutex::new(RunLogBuffer::new("svc-cur".into(), "run-cur".into()));
        let mut framer = StreamFramer::new(LogStream::Stdout);

        // Empty buffer (`0` lines) -> `has_more_before = false` on both initial and `after_sequence`.
        {
            let guard = buf.lock().unwrap();
            let empty_init = guard.query(LogQueryCursor::validate(None, None, None).unwrap());
            assert!(!empty_init.has_more_before);
            let empty_after = guard.query(LogQueryCursor::validate(Some(0), None, None).unwrap());
            assert!(!empty_after.has_more_before);
        }

        // Ingest `3,900` raw UTF-8 bytes of `\u{202e}` (`< 4,096` so 1 framed line, expanding ~2.67x to
        // `10,400` bytes during sanitization before truncating at 4 KiB) and verify `shrink_to_fit()`
        // bounds `String` capacity to `<= MAX_LINE_BYTES + 256`.
        let mut bidi_flood = "\u{202e}".repeat(1_300);
        bidi_flood.push('\n');
        framer.ingest(bidi_flood.as_bytes(), &buf);
        framer.ingest(b"second-line\n", &buf);

        let guard = buf.lock().unwrap();
        assert!(guard.entries[0].truncated);
        assert!(
            guard.entries[0].text.capacity() <= MAX_LINE_BYTES + 256,
            "expected shrunk capacity <= {}, got {}",
            MAX_LINE_BYTES + 256,
            guard.entries[0].text.capacity()
        );

        // Idle incremental tail poll (`afterSequence == lastSequence == 2`) returns `entries = []`
        // with `has_more_before = true` because sequences `1..=2` remain retained before the cursor.
        let idle_tail = guard.query(LogQueryCursor::validate(Some(2), None, Some(500)).unwrap());
        assert!(idle_tail.entries.is_empty());
        assert_eq!(idle_tail.first_retained_sequence, Some(1));
        assert_eq!(idle_tail.last_sequence, 2);
        assert!(idle_tail.has_more_before);
        assert!(!idle_tail.gap_before_cursor);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_stream_loop_yields_cooperatively_during_short_line_flood() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (mut sender, receiver) = tokio::net::unix::pipe::pipe().unwrap();
            let buffer = Arc::new(StdMutex::new(RunLogBuffer::new(
                "svc-coop".into(),
                "run-coop".into(),
            )));
            let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);

            let sibling_ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sibling_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let ticks_ref = Arc::clone(&sibling_ticks);
            let done_ref = Arc::clone(&sibling_done);
            let sibling = tokio::spawn(async move {
                while !done_ref.load(std::sync::atomic::Ordering::Relaxed) {
                    ticks_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            });

            let reader_buf = Arc::clone(&buffer);
            let reader = tokio::spawn(async move {
                read_stream_loop(receiver, LogStream::Stdout, reader_buf, cancel_rx).await;
            });

            use tokio::io::AsyncWriteExt;
            let flood_chunk = b"x\n".repeat(4_096); // 8 KiB = 4,096 lines per chunk
            for _ in 0..8 {
                sender.write_all(&flood_chunk).await.unwrap();
            }
            drop(sender);

            reader.await.unwrap();
            sibling_done.store(true, std::sync::atomic::Ordering::Relaxed);
            sibling.await.unwrap();

            assert!(
                sibling_ticks.load(std::sync::atomic::Ordering::Relaxed) >= 4,
                "expected sibling task to be scheduled repeatedly during 32k-line flood"
            );
            let snap = lock_run_buffer(&buffer)
                .query(LogQueryCursor::validate(None, None, Some(10)).unwrap());
            assert_eq!(snap.last_sequence, 32_768);
        });
    }
}
