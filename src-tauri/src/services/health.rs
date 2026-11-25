use std::{
    future::{Future, poll_fn},
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    pin::{Pin, pin},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::{Duration, Instant},
};

use gtk::gio::{
    self, Cancellable, InetAddress, InetSocketAddress, NetworkAddress, SocketClient,
    TlsClientConnection, prelude::*,
};
use serde::Serialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{Notify, watch},
};

use crate::repositories::services::validation::validate_health_url;

pub const PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(750);
pub const MAX_PROBE_RESPONSE_BYTES: usize = 4_096;
pub const INITIAL_PROBE_DELAY: Duration = Duration::from_millis(250);
pub const BOOT_PROBE_INTERVAL: Duration = Duration::from_millis(1_000);
pub const STEADY_PROBE_INTERVAL: Duration = Duration::from_millis(2_000);
pub const BOOT_CONNECTION_REFUSED_RETRIES: u32 = 4;
pub const OBSERVER_LEASE_DURATION: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceHealthStatus {
    Checking,
    Healthy,
    Unhealthy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HealthFailureReason {
    ConnectionRefused,
    TimedOut,
    HttpStatus,
    RedirectBlocked,
    InvalidHttpResponse,
    TlsUntrusted,
    TlsUnavailable,
    TlsError,
    ConnectionFailed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHealthDto {
    pub status: ServiceHealthStatus,
    pub checked_at: Option<String>,
    pub last_healthy_at: Option<String>,
    pub http_status: Option<u16>,
    pub latency_ms: Option<u64>,
    pub consecutive_failures: u32,
    pub failure_reason: Option<HealthFailureReason>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeScheme {
    Http,
    Https,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetHost {
    Localhost,
    Ipv4Loopback,
    Ipv6Loopback,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedHealthTarget {
    pub scheme: ProbeScheme,
    pub host: TargetHost,
    pub port: u16,
    pub addrs: Vec<SocketAddr>,
    pub request_bytes: Vec<u8>,
}

impl VerifiedHealthTarget {
    /// Parses and pins a user-configured loopback HTTP(S) health URL deterministically in-process
    /// per RFC 6761 §6.3 without invoking OS DNS/NSS resolution.
    pub fn parse(raw_url: &str) -> Option<Self> {
        let normalized = validate_health_url(Some(raw_url)).ok()??;
        let url = tauri::Url::parse(&normalized).ok()?;

        let scheme = match url.scheme() {
            "http" => ProbeScheme::Http,
            "https" => ProbeScheme::Https,
            _ => return None,
        };
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return None;
        }
        let port = url.port_or_known_default().filter(|&p| p > 0)?;

        let (host, base_host_str, addrs) = match url.host_str()? {
            "127.0.0.1" => (
                TargetHost::Ipv4Loopback,
                "127.0.0.1",
                vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))],
            ),
            "[::1]" => (
                TargetHost::Ipv6Loopback,
                "[::1]",
                vec![SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::LOCALHOST,
                    port,
                    0,
                    0,
                ))],
            ),
            "localhost" => (
                TargetHost::Localhost,
                "localhost",
                vec![
                    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)),
                    SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0)),
                ],
            ),
            _ => return None,
        };

        if addrs.is_empty() || addrs.iter().any(|addr| !addr.ip().is_loopback()) {
            return None;
        }

        let default_port = match scheme {
            ProbeScheme::Http => 80,
            ProbeScheme::Https => 443,
        };
        let host_header = if port == default_port {
            base_host_str.to_owned()
        } else {
            format!("{base_host_str}:{port}")
        };

        let path = if url.path().is_empty() {
            "/"
        } else {
            url.path()
        };
        let request_target = match url.query() {
            Some(query) => format!("{path}?{query}"),
            None => path.to_owned(),
        };

        if has_http_wire_control_or_space(&request_target)
            || has_http_wire_control_or_space(&host_header)
        {
            return None;
        }

        let request = format!(
            "GET {request_target} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             User-Agent: DevOS-HealthProbe/0.2\r\n\
             Accept: */*\r\n\
             Connection: close\r\n\r\n"
        );

        Some(Self {
            scheme,
            host,
            port,
            addrs,
            request_bytes: request.into_bytes(),
        })
    }
}

fn has_http_wire_control_or_space(value: &str) -> bool {
    value.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeOutcome {
    Healthy {
        http_status: u16,
        latency_ms: u64,
    },
    Unhealthy {
        failure_reason: HealthFailureReason,
        http_status: Option<u16>,
        latency_ms: Option<u64>,
    },
}

impl ProbeOutcome {
    pub fn unhealthy(
        failure_reason: HealthFailureReason,
        http_status: Option<u16>,
        latency_ms: Option<u64>,
    ) -> Self {
        Self::Unhealthy {
            failure_reason,
            http_status,
            latency_ms,
        }
    }
}

#[derive(Debug)]
pub struct RunHealthState {
    status: ServiceHealthStatus,
    checked_at: Option<String>,
    last_healthy_at: Option<String>,
    http_status: Option<u16>,
    latency_ms: Option<u64>,
    consecutive_failures: u32,
    failure_reason: Option<HealthFailureReason>,
}

impl Default for RunHealthState {
    fn default() -> Self {
        Self::new_checking()
    }
}

impl RunHealthState {
    pub fn new_checking() -> Self {
        Self {
            status: ServiceHealthStatus::Checking,
            checked_at: None,
            last_healthy_at: None,
            http_status: None,
            latency_ms: None,
            consecutive_failures: 0,
            failure_reason: None,
        }
    }

    pub fn record_outcome(&mut self, outcome: ProbeOutcome, checked_at: String) {
        match outcome {
            ProbeOutcome::Healthy {
                http_status,
                latency_ms,
            } => {
                self.status = ServiceHealthStatus::Healthy;
                self.last_healthy_at = Some(checked_at.clone());
                self.checked_at = Some(checked_at);
                self.http_status = Some(http_status);
                self.latency_ms = Some(latency_ms);
                self.consecutive_failures = 0;
                self.failure_reason = None;
            }
            ProbeOutcome::Unhealthy {
                failure_reason,
                http_status,
                latency_ms,
            } => {
                self.status = ServiceHealthStatus::Unhealthy;
                self.checked_at = Some(checked_at);
                self.http_status = http_status;
                self.latency_ms = latency_ms;
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.failure_reason = Some(failure_reason);
            }
        }
    }

    pub fn is_unhealthy_without_prior_success(&self) -> bool {
        self.last_healthy_at.is_none()
    }

    pub fn to_dto(&self) -> ServiceHealthDto {
        ServiceHealthDto {
            status: self.status,
            checked_at: self.checked_at.clone(),
            last_healthy_at: self.last_healthy_at.clone(),
            http_status: self.http_status,
            latency_ms: self.latency_ms,
            consecutive_failures: self.consecutive_failures,
            failure_reason: self.failure_reason,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HealthProbeSchedule {
    pub initial_delay: Duration,
    pub boot_interval: Duration,
    pub steady_interval: Duration,
    pub boot_refused_retries: u32,
}

impl Default for HealthProbeSchedule {
    fn default() -> Self {
        Self {
            initial_delay: INITIAL_PROBE_DELAY,
            boot_interval: BOOT_PROBE_INTERVAL,
            steady_interval: STEADY_PROBE_INTERVAL,
            boot_refused_retries: BOOT_CONNECTION_REFUSED_RETRIES,
        }
    }
}

pub struct ObserverLease {
    state: StdMutex<ObserverLeaseState>,
    notify: Notify,
}

struct ObserverLeaseState {
    last_observed_at: Option<tokio::time::Instant>,
    lease_duration: Duration,
}

impl Default for ObserverLease {
    fn default() -> Self {
        Self::new(OBSERVER_LEASE_DURATION)
    }
}

impl ObserverLease {
    pub fn new(lease_duration: Duration) -> Self {
        Self {
            state: StdMutex::new(ObserverLeaseState {
                last_observed_at: None,
                lease_duration,
            }),
            notify: Notify::new(),
        }
    }

    pub fn refresh(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.last_observed_at = Some(tokio::time::Instant::now());
        }
        self.notify.notify_waiters();
    }

    pub fn is_observed_now(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(last) = state.last_observed_at else {
            return false;
        };
        tokio::time::Instant::now().saturating_duration_since(last) <= state.lease_duration
    }

    #[cfg(test)]
    pub fn set_lease_duration_for_test(&self, duration: Duration) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lease_duration = duration;
    }

    pub async fn wait_until_observed_or_cancelled(
        &self,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        loop {
            let notified = self.notify.notified();
            if *cancel_rx.borrow() {
                return false;
            }
            if self.is_observed_now() {
                return true;
            }
            if race_with_cancel(notified, cancel_rx).await.is_none() {
                return false;
            }
        }
    }
}

pub trait HealthProber: Send + Sync + 'static {
    fn probe<'a>(
        &'a self,
        target: &'a VerifiedHealthTarget,
    ) -> Pin<Box<dyn Future<Output = ProbeOutcome> + Send + 'a>>;
}

pub struct LoopbackHttpProber {
    pub probe_timeout: Duration,
    pub connect_timeout: Duration,
}

impl Default for LoopbackHttpProber {
    fn default() -> Self {
        Self {
            probe_timeout: PROBE_TIMEOUT,
            connect_timeout: CONNECT_TIMEOUT,
        }
    }
}

impl HealthProber for LoopbackHttpProber {
    fn probe<'a>(
        &'a self,
        target: &'a VerifiedHealthTarget,
    ) -> Pin<Box<dyn Future<Output = ProbeOutcome> + Send + 'a>> {
        Box::pin(async move {
            match target.scheme {
                ProbeScheme::Http => {
                    probe_http_loopback(target, self.probe_timeout, self.connect_timeout).await
                }
                ProbeScheme::Https => {
                    probe_https_loopback_gio(target, self.probe_timeout, self.connect_timeout).await
                }
            }
        })
    }
}

pub async fn run_health_probe_loop(
    raw_health_url: String,
    health_state: Arc<StdMutex<RunHealthState>>,
    observer_lease: Arc<ObserverLease>,
    prober: Arc<dyn HealthProber>,
    schedule: HealthProbeSchedule,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let Some(target) = VerifiedHealthTarget::parse(&raw_health_url) else {
        let mut state = health_state.lock().unwrap_or_else(|e| e.into_inner());
        state.record_outcome(
            ProbeOutcome::unhealthy(HealthFailureReason::ConnectionFailed, None, None),
            utc_now_string(),
        );
        return;
    };

    if !sleep_or_cancel(schedule.initial_delay, &mut cancel_rx).await {
        return;
    }

    let mut boot_refused_count: u32 = 0;

    loop {
        if !observer_lease
            .wait_until_observed_or_cancelled(&mut cancel_rx)
            .await
        {
            return;
        }

        let Some(outcome) = race_with_cancel(prober.probe(&target), &mut cancel_rx).await else {
            return;
        };

        if *cancel_rx.borrow() {
            return;
        }

        let next_delay = {
            let mut state = health_state.lock().unwrap_or_else(|e| e.into_inner());
            let before_had_healthy = !state.is_unhealthy_without_prior_success();
            state.record_outcome(outcome, utc_now_string());
            match outcome {
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::ConnectionRefused,
                    ..
                } if !before_had_healthy && boot_refused_count < schedule.boot_refused_retries => {
                    boot_refused_count += 1;
                    schedule.boot_interval
                }
                _ => schedule.steady_interval,
            }
        };

        if !sleep_or_cancel(next_delay, &mut cancel_rx).await {
            return;
        }
    }
}

async fn sleep_or_cancel(duration: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    if *cancel_rx.borrow() {
        return false;
    }
    if duration.is_zero() {
        return true;
    }
    race_with_cancel(tokio::time::sleep(duration), cancel_rx)
        .await
        .is_some()
}

pub(crate) async fn race_with_cancel<T, F: Future<Output = T>>(
    fut: F,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Option<T> {
    if *cancel_rx.borrow() {
        return None;
    }
    let mut fut = pin!(fut);
    let mut cancelled = pin!(cancel_rx.wait_for(|&flag| flag));
    poll_fn(|cx| {
        if cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        if let Poll::Ready(output) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(output));
        }
        Poll::Pending
    })
    .await
}

fn utc_now_string() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandidateConnectFailure {
    Refused,
    UnreachableFamily,
    TimedOut,
    Failed,
}

async fn probe_http_loopback(
    target: &VerifiedHealthTarget,
    probe_timeout: Duration,
    connect_timeout: Duration,
) -> ProbeOutcome {
    let started = Instant::now();
    let total_deadline = tokio::time::Instant::from_std(started + probe_timeout);
    let mut saw_refused = false;
    let mut saw_timeout = false;

    for (index, &addr) in target.addrs.iter().enumerate() {
        assert!(
            addr.ip().is_loopback(),
            "health prober attempted non-loopback socket address"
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
            exchange_http11_over_tokio(stream, &target.request_bytes),
        )
        .await;

        let latency_ms = started.elapsed().as_millis() as u64;
        return match io_result {
            Ok(Ok(status_code)) => classify_http_status(status_code, latency_ms),
            Ok(Err(HttpWireError::Malformed)) => ProbeOutcome::unhealthy(
                HealthFailureReason::InvalidHttpResponse,
                None,
                Some(latency_ms),
            ),
            Ok(Err(HttpWireError::Io(err))) => {
                let reason = if err.kind() == io::ErrorKind::TimedOut {
                    HealthFailureReason::TimedOut
                } else {
                    HealthFailureReason::ConnectionFailed
                };
                ProbeOutcome::unhealthy(reason, None, Some(latency_ms))
            }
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

enum HttpWireError {
    Malformed,
    Io(io::Error),
}

async fn exchange_http11_over_tokio(
    mut stream: TcpStream,
    request_bytes: &[u8],
) -> Result<u16, HttpWireError> {
    stream
        .write_all(request_bytes)
        .await
        .map_err(HttpWireError::Io)?;
    stream.flush().await.map_err(HttpWireError::Io)?;

    let mut buffer = Vec::with_capacity(256);
    let mut scratch = [0u8; 512];
    loop {
        if let Some(newline_pos) = buffer.iter().position(|&b| b == b'\n') {
            drop(stream);
            return parse_http_status_line(&buffer[..=newline_pos]).ok_or(HttpWireError::Malformed);
        }
        if buffer.len() >= 9 && !has_valid_http1x_prefix(&buffer) {
            return Err(HttpWireError::Malformed);
        }
        if buffer.len() >= MAX_PROBE_RESPONSE_BYTES {
            return Err(HttpWireError::Malformed);
        }
        let max_read = scratch.len().min(MAX_PROBE_RESPONSE_BYTES - buffer.len());
        let n = stream
            .read(&mut scratch[..max_read])
            .await
            .map_err(HttpWireError::Io)?;
        if n == 0 {
            return parse_http_status_line(&buffer).ok_or(HttpWireError::Malformed);
        }
        buffer.extend_from_slice(&scratch[..n]);
    }
}

struct CancelGioOnDrop {
    cancellable: Cancellable,
    disarmed: bool,
}

impl CancelGioOnDrop {
    fn new(cancellable: Cancellable) -> Self {
        Self {
            cancellable,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for CancelGioOnDrop {
    fn drop(&mut self) {
        if !self.disarmed {
            self.cancellable.cancel();
        }
    }
}

struct ScopeGuard<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for ScopeGuard<F> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

async fn probe_https_loopback_gio(
    target: &VerifiedHealthTarget,
    probe_timeout: Duration,
    connect_timeout: Duration,
) -> ProbeOutcome {
    #[cfg(test)]
    {
        probe_https_loopback_gio_for_test(target, probe_timeout, connect_timeout, None)
            .await
            .0
    }
    #[cfg(not(test))]
    {
        let started = Instant::now();
        let cancellable = Cancellable::new();
        let mut cancel_guard = CancelGioOnDrop::new(cancellable.clone());
        let target_cloned = target.clone();

        let blocking = tauri::async_runtime::spawn_blocking(move || {
            probe_https_loopback_gio_blocking(
                &target_cloned,
                started,
                probe_timeout,
                connect_timeout,
                &cancellable,
            )
        });

        match tokio::time::timeout(probe_timeout, blocking).await {
            Ok(Ok(outcome)) => {
                cancel_guard.disarm();
                outcome
            }
            Ok(Err(_)) => ProbeOutcome::unhealthy(
                HealthFailureReason::ConnectionFailed,
                None,
                Some(started.elapsed().as_millis() as u64),
            ),
            Err(_) => {
                drop(cancel_guard);
                ProbeOutcome::unhealthy(
                    HealthFailureReason::TimedOut,
                    None,
                    Some(started.elapsed().as_millis() as u64),
                )
            }
        }
    }
}

#[cfg(test)]
async fn probe_https_loopback_gio_for_test(
    target: &VerifiedHealthTarget,
    probe_timeout: Duration,
    connect_timeout: Duration,
    ca_anchor_path: Option<std::path::PathBuf>,
) -> (ProbeOutcome, gtk::glib::WeakRef<Cancellable>) {
    let started = Instant::now();
    let cancellable = Cancellable::new();
    let weak_cancellable = cancellable.downgrade();
    let mut cancel_guard = CancelGioOnDrop::new(cancellable.clone());
    let target_cloned = target.clone();

    let blocking = tauri::async_runtime::spawn_blocking(move || {
        let custom_db = ca_anchor_path.as_deref().map(|path| {
            gio::TlsFileDatabase::new(path)
                .expect("test CA PEM must load into gio::TlsFileDatabase")
        });
        let tls_db_ref = custom_db
            .as_ref()
            .map(|db| db.upcast_ref::<gio::TlsDatabase>());
        probe_https_loopback_gio_blocking(
            &target_cloned,
            started,
            probe_timeout,
            connect_timeout,
            &cancellable,
            tls_db_ref,
        )
    });

    let outcome = match tokio::time::timeout(probe_timeout, blocking).await {
        Ok(Ok(outcome)) => {
            cancel_guard.disarm();
            drop(cancel_guard);
            outcome
        }
        Ok(Err(_)) => ProbeOutcome::unhealthy(
            HealthFailureReason::ConnectionFailed,
            None,
            Some(started.elapsed().as_millis() as u64),
        ),
        Err(_) => {
            drop(cancel_guard);
            ProbeOutcome::unhealthy(
                HealthFailureReason::TimedOut,
                None,
                Some(started.elapsed().as_millis() as u64),
            )
        }
    };

    (outcome, weak_cancellable)
}

fn run_with_attempt_cancellable<T, F>(
    outer_cancellable: &Cancellable,
    attempt_budget: Duration,
    op: F,
) -> T
where
    F: FnOnce(&Cancellable) -> T,
{
    let attempt_cancellable = Cancellable::new();
    let forward_cancel = attempt_cancellable.clone();
    let handler_id = outer_cancellable.connect_cancelled(move |_| {
        forward_cancel.cancel();
    });
    let _disconnect_guard = ScopeGuard(Some(|| {
        if let Some(id) = handler_id {
            outer_cancellable.disconnect_cancelled(id);
        }
    }));

    let timer_cancel = attempt_cancellable.clone();
    let timer_handle = tauri::async_runtime::spawn(async move {
        tokio::time::sleep(attempt_budget).await;
        timer_cancel.cancel();
    });
    let _abort_guard = ScopeGuard(Some(|| {
        timer_handle.abort();
    }));

    op(&attempt_cancellable)
}

fn probe_https_loopback_gio_blocking(
    target: &VerifiedHealthTarget,
    started: Instant,
    probe_timeout: Duration,
    connect_timeout: Duration,
    outer_cancellable: &Cancellable,
    #[cfg(test)] tls_database: Option<&gio::TlsDatabase>,
) -> ProbeOutcome {
    let mut saw_refused = false;
    let mut saw_timeout = false;

    for (index, &addr) in target.addrs.iter().enumerate() {
        assert!(
            addr.ip().is_loopback(),
            "HTTPS health prober attempted non-loopback socket address"
        );
        let remaining = probe_timeout.saturating_sub(started.elapsed());
        if outer_cancellable.is_cancelled() || remaining.is_zero() {
            return ProbeOutcome::unhealthy(
                HealthFailureReason::TimedOut,
                None,
                Some(started.elapsed().as_millis() as u64),
            );
        }

        let inet_addr = InetAddress::from(addr.ip());
        let socket_addr = InetSocketAddress::new(&inet_addr, addr.port());

        let client = SocketClient::new();
        client.set_enable_proxy(false);
        client.set_tls(false);
        let attempt_budget = if index + 1 < target.addrs.len() {
            connect_timeout.min(remaining)
        } else {
            remaining
        };
        let ceiling_secs = attempt_budget
            .as_secs()
            .saturating_add(1)
            .min(u64::from(u32::MAX)) as u32;
        client.set_timeout(ceiling_secs.max(1));

        let tcp_conn = match run_with_attempt_cancellable(
            outer_cancellable,
            attempt_budget,
            |attempt_cancellable| {
                gio::prelude::SocketClientExt::connect(
                    &client,
                    &socket_addr,
                    Some(attempt_cancellable),
                )
            },
        ) {
            Ok(conn) => conn,
            Err(err) => {
                if err.matches(gio::IOErrorEnum::Cancelled)
                    || err.matches(gio::IOErrorEnum::TimedOut)
                {
                    saw_timeout = true;
                    if index + 1 < target.addrs.len() && !outer_cancellable.is_cancelled() {
                        continue;
                    }
                    return ProbeOutcome::unhealthy(
                        HealthFailureReason::TimedOut,
                        None,
                        Some(started.elapsed().as_millis() as u64),
                    );
                }
                if err.matches(gio::IOErrorEnum::ConnectionRefused) {
                    saw_refused = true;
                    continue;
                }
                if err.matches(gio::IOErrorEnum::NetworkUnreachable)
                    || err.matches(gio::IOErrorEnum::HostUnreachable)
                    || err.matches(gio::IOErrorEnum::NotSupported)
                    || err.matches(gio::IOErrorEnum::InvalidArgument)
                {
                    continue;
                }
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
        };

        let tls_conn_res = match target.host {
            TargetHost::Localhost => {
                let identity = NetworkAddress::new("localhost", target.port);
                TlsClientConnection::new(&tcp_conn, Some(&identity))
            }
            TargetHost::Ipv4Loopback | TargetHost::Ipv6Loopback => {
                TlsClientConnection::new(&tcp_conn, Some(&socket_addr))
            }
        };

        let tls_conn = match tls_conn_res {
            Ok(conn) => conn,
            Err(err) => {
                let latency_ms = started.elapsed().as_millis() as u64;
                let _ = tcp_conn.close(Some(outer_cancellable));
                let reason = classify_gio_tls_error(&err, false);
                return ProbeOutcome::unhealthy(reason, None, Some(latency_ms));
            }
        };

        #[cfg(test)]
        if let Some(db) = tls_database {
            tls_conn.set_database(Some(db));
        }

        let cert_rejected = Arc::new(AtomicBool::new(false));
        let cert_rejected_hook = Arc::clone(&cert_rejected);
        tls_conn.connect_accept_certificate(move |_conn, _peer_cert, _errors| {
            cert_rejected_hook.store(true, Ordering::SeqCst);
            false
        });
        tls_conn.set_advertised_protocols(["http/1.1"]);

        if let Err(err) = tls_conn.handshake(Some(outer_cancellable)) {
            let latency_ms = started.elapsed().as_millis() as u64;
            let _ = tls_conn.close(Some(outer_cancellable));
            let reason = classify_gio_tls_error(&err, cert_rejected.load(Ordering::SeqCst));
            return ProbeOutcome::unhealthy(reason, None, Some(latency_ms));
        }

        let out_stream = tls_conn.output_stream();
        if let Err(err) = out_stream.write_all(&target.request_bytes, Some(outer_cancellable)) {
            let latency_ms = started.elapsed().as_millis() as u64;
            let _ = tls_conn.close(Some(outer_cancellable));
            let reason = classify_gio_post_handshake_error(&err);
            return ProbeOutcome::unhealthy(reason, None, Some(latency_ms));
        }
        let _ = out_stream.flush(Some(outer_cancellable));

        let in_stream = tls_conn.input_stream();
        let mut buffer = Vec::with_capacity(256);
        let mut scratch = [0u8; 512];
        loop {
            if let Some(newline_pos) = buffer.iter().position(|&b| b == b'\n') {
                let latency_ms = started.elapsed().as_millis() as u64;
                let _ = tls_conn.close(Some(outer_cancellable));
                return match parse_http_status_line(&buffer[..=newline_pos]) {
                    Some(code) => classify_http_status(code, latency_ms),
                    None => ProbeOutcome::unhealthy(
                        HealthFailureReason::InvalidHttpResponse,
                        None,
                        Some(latency_ms),
                    ),
                };
            }
            if buffer.len() >= 9 && !has_valid_http1x_prefix(&buffer) {
                let latency_ms = started.elapsed().as_millis() as u64;
                let _ = tls_conn.close(Some(outer_cancellable));
                return ProbeOutcome::unhealthy(
                    HealthFailureReason::InvalidHttpResponse,
                    None,
                    Some(latency_ms),
                );
            }
            if buffer.len() >= MAX_PROBE_RESPONSE_BYTES {
                let latency_ms = started.elapsed().as_millis() as u64;
                let _ = tls_conn.close(Some(outer_cancellable));
                return ProbeOutcome::unhealthy(
                    HealthFailureReason::InvalidHttpResponse,
                    None,
                    Some(latency_ms),
                );
            }
            let max_read = scratch.len().min(MAX_PROBE_RESPONSE_BYTES - buffer.len());
            match in_stream.read(&mut scratch[..max_read], Some(outer_cancellable)) {
                Ok(0) => {
                    let latency_ms = started.elapsed().as_millis() as u64;
                    let _ = tls_conn.close(Some(outer_cancellable));
                    return match parse_http_status_line(&buffer) {
                        Some(code) => classify_http_status(code, latency_ms),
                        None => ProbeOutcome::unhealthy(
                            HealthFailureReason::InvalidHttpResponse,
                            None,
                            Some(latency_ms),
                        ),
                    };
                }
                Ok(n) => buffer.extend_from_slice(&scratch[..n]),
                Err(err) => {
                    let latency_ms = started.elapsed().as_millis() as u64;
                    let _ = tls_conn.close(Some(outer_cancellable));
                    let reason = classify_gio_post_handshake_error(&err);
                    return ProbeOutcome::unhealthy(reason, None, Some(latency_ms));
                }
            }
        }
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

fn classify_io_connect_error(err: &io::Error) -> CandidateConnectFailure {
    if err.kind() == io::ErrorKind::ConnectionRefused {
        return CandidateConnectFailure::Refused;
    }
    if err.kind() == io::ErrorKind::TimedOut {
        return CandidateConnectFailure::TimedOut;
    }
    if matches!(
        err.raw_os_error(),
        Some(
            libc::EADDRNOTAVAIL
                | libc::ENETUNREACH
                | libc::EHOSTUNREACH
                | libc::EAFNOSUPPORT
                | libc::EPROTONOSUPPORT
        )
    ) {
        return CandidateConnectFailure::UnreachableFamily;
    }
    CandidateConnectFailure::Failed
}

fn classify_gio_tls_error(err: &gtk::glib::Error, cert_rejected: bool) -> HealthFailureReason {
    if cert_rejected
        || err.matches(gio::TlsError::BadCertificate)
        || err.matches(gio::TlsError::CertificateRequired)
    {
        return HealthFailureReason::TlsUntrusted;
    }
    if err.matches(gio::TlsError::Unavailable) {
        return HealthFailureReason::TlsUnavailable;
    }
    if err.matches(gio::IOErrorEnum::Cancelled) || err.matches(gio::IOErrorEnum::TimedOut) {
        return HealthFailureReason::TimedOut;
    }
    let lower = err.message().to_ascii_lowercase();
    if lower.contains("tls support is not available") {
        return HealthFailureReason::TlsUnavailable;
    }
    if lower.contains("unacceptable tls certificate") || lower.contains("certificate") {
        return HealthFailureReason::TlsUntrusted;
    }
    HealthFailureReason::TlsError
}

fn classify_gio_post_handshake_error(err: &gtk::glib::Error) -> HealthFailureReason {
    if err.matches(gio::IOErrorEnum::Cancelled) || err.matches(gio::IOErrorEnum::TimedOut) {
        return HealthFailureReason::TimedOut;
    }
    if err.matches(gio::TlsError::BadCertificate) {
        return HealthFailureReason::TlsUntrusted;
    }
    if err.matches(gio::TlsError::Eof)
        || err.matches(gio::TlsError::Misc)
        || err.matches(gio::TlsError::NotTls)
        || err.matches(gio::TlsError::Handshake)
    {
        return HealthFailureReason::TlsError;
    }
    HealthFailureReason::ConnectionFailed
}

pub fn classify_http_status(status_code: u16, latency_ms: u64) -> ProbeOutcome {
    match status_code {
        200..=299 => ProbeOutcome::Healthy {
            http_status: status_code,
            latency_ms,
        },
        300..=399 => ProbeOutcome::unhealthy(
            HealthFailureReason::RedirectBlocked,
            Some(status_code),
            Some(latency_ms),
        ),
        100..=199 | 400..=599 => ProbeOutcome::unhealthy(
            HealthFailureReason::HttpStatus,
            Some(status_code),
            Some(latency_ms),
        ),
        _ => ProbeOutcome::unhealthy(
            HealthFailureReason::InvalidHttpResponse,
            None,
            Some(latency_ms),
        ),
    }
}

fn has_valid_http1x_prefix(bytes: &[u8]) -> bool {
    bytes.starts_with(b"HTTP/1.1 ") || bytes.starts_with(b"HTTP/1.0 ")
}

pub fn parse_http_status_line(raw_line: &[u8]) -> Option<u16> {
    let mut line = raw_line;
    if let Some(stripped) = line.strip_suffix(b"\n") {
        line = stripped;
    }
    if let Some(stripped) = line.strip_suffix(b"\r") {
        line = stripped;
    }
    if line.len() < 12 || !has_valid_http1x_prefix(line) {
        return None;
    }
    let code_bytes = &line[9..12];
    if !code_bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if line.len() > 12 && line[12] != b' ' {
        return None;
    }
    let code = std::str::from_utf8(code_bytes).ok()?.parse::<u16>().ok()?;
    (100..=599).contains(&code).then_some(code)
}

#[cfg(test)]
mod tests {
    use std::{process::Command as StdCommand, sync::atomic::AtomicUsize};

    use gtk::gio::{SocketListener, TlsCertificate, TlsServerConnection};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn verified_target_pins_rfc6761_loopback_and_builds_hermetic_http11_request() {
        assert_eq!(PROBE_TIMEOUT, Duration::from_millis(1_500));
        assert_eq!(CONNECT_TIMEOUT, Duration::from_millis(750));
        assert_eq!(MAX_PROBE_RESPONSE_BYTES, 4_096);
        assert_eq!(OBSERVER_LEASE_DURATION, Duration::from_secs(8));

        let v4 = VerifiedHealthTarget::parse("http://127.0.0.1:3000/ready?probe=1").unwrap();
        assert_eq!(v4.scheme, ProbeScheme::Http);
        assert_eq!(v4.host, TargetHost::Ipv4Loopback);
        assert_eq!(v4.port, 3000);
        assert_eq!(
            v4.addrs,
            vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 3000))]
        );
        let req_str = std::str::from_utf8(&v4.request_bytes).unwrap();
        assert_eq!(
            req_str,
            "GET /ready?probe=1 HTTP/1.1\r\n\
             Host: 127.0.0.1:3000\r\n\
             User-Agent: DevOS-HealthProbe/0.2\r\n\
             Accept: */*\r\n\
             Connection: close\r\n\r\n"
        );
        assert!(!req_str.to_ascii_lowercase().contains("cookie"));
        assert!(!req_str.to_ascii_lowercase().contains("authorization"));

        let v6 = VerifiedHealthTarget::parse("http://[::1]:8080").unwrap();
        assert_eq!(v6.host, TargetHost::Ipv6Loopback);
        assert_eq!(
            v6.addrs,
            vec![SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::LOCALHOST,
                8080,
                0,
                0
            ))]
        );
        assert!(
            std::str::from_utf8(&v6.request_bytes)
                .unwrap()
                .contains("GET / HTTP/1.1\r\nHost: [::1]:8080\r\n")
        );

        let local_default_https = VerifiedHealthTarget::parse("https://localhost/healthz").unwrap();
        assert_eq!(local_default_https.scheme, ProbeScheme::Https);
        assert_eq!(local_default_https.host, TargetHost::Localhost);
        assert_eq!(local_default_https.port, 443);
        assert_eq!(
            local_default_https.addrs,
            vec![
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 443)),
                SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 443, 0, 0)),
            ]
        );
        assert!(
            std::str::from_utf8(&local_default_https.request_bytes)
                .unwrap()
                .contains("Host: localhost\r\n")
        );

        let upper_local = VerifiedHealthTarget::parse("HTTP://LOCALHOST:3000").unwrap();
        assert_eq!(upper_local.scheme, ProbeScheme::Http);
        assert_eq!(upper_local.host, TargetHost::Localhost);
        assert_eq!(upper_local.port, 3000);
        assert!(
            std::str::from_utf8(&upper_local.request_bytes)
                .unwrap()
                .starts_with("GET / HTTP/1.1\r\nHost: localhost:3000\r\n")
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
            "http://localhost:0/health",
            "https://[::1]:0/health",
            "http://user:secret@localhost:8080/health",
            "http://localhost:8080/health#frag",
            "ws://localhost:8080/health",
            "ftp://127.0.0.1:21/",
            "http://localhost:8080/health\r\nX-Injected: 1",
        ] {
            assert!(
                VerifiedHealthTarget::parse(rejected).is_none(),
                "expected {rejected:?} to be rejected"
            );
        }
    }

    #[test]
    fn status_line_parser_and_classifier_enforce_strict_http1x_and_zero_redirects() {
        assert_eq!(parse_http_status_line(b"HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(
            parse_http_status_line(b"HTTP/1.0 204 No Content\n"),
            Some(204)
        );
        assert_eq!(parse_http_status_line(b"HTTP/1.1 302\r\n"), Some(302));
        assert_eq!(parse_http_status_line(b"HTTP/1.1 503 Busy"), Some(503));

        for invalid in [
            &b""[..],
            b"HTTP/2 200\r\n",
            b"HTTP/1.1 2000 OK\r\n",
            b"HTTP/1.1 999 Custom\r\n",
            b"HTTP/1.1 099 Low\r\n",
            b"SSH-2.0-OpenSSH_9.6\r\n",
            b"*1\r\n$4\r\nPING\r\n",
        ] {
            assert_eq!(parse_http_status_line(invalid), None);
        }

        assert_eq!(
            classify_http_status(200, 12),
            ProbeOutcome::Healthy {
                http_status: 200,
                latency_ms: 12
            }
        );
        assert_eq!(
            classify_http_status(302, 8),
            ProbeOutcome::Unhealthy {
                failure_reason: HealthFailureReason::RedirectBlocked,
                http_status: Some(302),
                latency_ms: Some(8)
            }
        );
        assert_eq!(
            classify_http_status(503, 15),
            ProbeOutcome::Unhealthy {
                failure_reason: HealthFailureReason::HttpStatus,
                http_status: Some(503),
                latency_ms: Some(15)
            }
        );
    }

    #[test]
    fn http_prober_handles_200_oversized_body_redirect_block_garbage_and_slowloris() {
        tauri::async_runtime::block_on(async {
            let prober = LoopbackHttpProber {
                probe_timeout: Duration::from_millis(220),
                connect_timeout: Duration::from_millis(120),
            };

            // 1. Healthy 200 with > 1 MiB streaming body that never closes: prober reads <= 4 KiB
            //    status line, closes socket immediately, and verifies wire request headers.
            let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ok_port = ok_listener.local_addr().unwrap().port();
            let received_req = Arc::new(StdMutex::new(String::new()));
            let received_req_srv = Arc::clone(&received_req);
            tokio::spawn(async move {
                let (mut sock, _) = ok_listener.accept().await.unwrap();
                let mut req_buf = [0u8; 1024];
                let n = sock.read(&mut req_buf).await.unwrap();
                *received_req_srv.lock().unwrap() =
                    String::from_utf8_lossy(&req_buf[..n]).into_owned();
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n",
                    )
                    .await;
                let big_chunk = vec![b'X'; 64 * 1024];
                for _ in 0..24 {
                    if sock.write_all(&big_chunk).await.is_err() {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            });

            let ok_target =
                VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{ok_port}/live?check=1"))
                    .unwrap();
            let started = Instant::now();
            let ok_outcome = prober.probe(&ok_target).await;
            assert!(
                matches!(
                    ok_outcome,
                    ProbeOutcome::Healthy {
                        http_status: 200,
                        ..
                    }
                ),
                "unexpected outcome: {ok_outcome:?}"
            );
            assert!(
                started.elapsed() < Duration::from_millis(200),
                "prober waited on body instead of closing after status line"
            );
            let wire_req = received_req.lock().unwrap().clone();
            assert!(wire_req.starts_with("GET /live?check=1 HTTP/1.1\r\n"));
            assert!(wire_req.contains(&format!("Host: 127.0.0.1:{ok_port}\r\n")));
            assert!(wire_req.contains("Connection: close\r\n"));

            // 2. 302 Redirect blocked: verify redirect target receives ZERO connections and
            //    secret Location query is never echoed in DTOs.
            let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let trap_port = trap_listener.local_addr().unwrap().port();
            let trap_hits = Arc::new(AtomicUsize::new(0));
            let trap_hits_srv = Arc::clone(&trap_hits);
            tokio::spawn(async move {
                if trap_listener.accept().await.is_ok() {
                    trap_hits_srv.fetch_add(1, Ordering::SeqCst);
                }
            });

            let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let redir_port = redir_listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (mut sock, _) = redir_listener.accept().await.unwrap();
                let mut discard = [0u8; 512];
                let _ = sock.read(&mut discard).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{trap_port}/callback?token=supersecret\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });

            let redir_target =
                VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{redir_port}/auth"))
                    .unwrap();
            let redir_outcome = prober.probe(&redir_target).await;
            assert!(matches!(
                redir_outcome,
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::RedirectBlocked,
                    http_status: Some(302),
                    ..
                }
            ));
            let mut state = RunHealthState::new_checking();
            state.record_outcome(redir_outcome, "2026-11-25T00:00:00Z".into());
            let dto_json = serde_json::to_string(&state.to_dto()).unwrap();
            assert!(!dto_json.contains("supersecret"));
            assert!(!dto_json.contains("callback"));
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(
                trap_hits.load(Ordering::SeqCst),
                0,
                "redirect target must receive 0 connections"
            );

            // 3. Non-HTTP garbage and > 4 KiB line without newline -> InvalidHttpResponse.
            for payload in [b"*2\r\n$4\r\nAUTH\r\n".to_vec(), vec![b'A'; 5_000]] {
                let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let bad_port = bad_listener.local_addr().unwrap().port();
                tokio::spawn(async move {
                    let (mut sock, _) = bad_listener.accept().await.unwrap();
                    let mut discard = [0u8; 512];
                    let _ = sock.read(&mut discard).await;
                    let _ = sock.write_all(&payload).await;
                });
                let bad_target =
                    VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{bad_port}/")).unwrap();
                let bad_outcome = prober.probe(&bad_target).await;
                assert!(matches!(
                    bad_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::InvalidHttpResponse,
                        http_status: None,
                        ..
                    }
                ));
            }

            // 4. Slowloris server hanging mid-status-line -> TimedOut within budget.
            let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let slow_port = slow_listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (mut sock, _) = slow_listener.accept().await.unwrap();
                let mut discard = [0u8; 512];
                let _ = sock.read(&mut discard).await;
                let _ = sock.write_all(b"HTTP/1.1 ").await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let slow_target =
                VerifiedHealthTarget::parse(&format!("http://127.0.0.1:{slow_port}/slow")).unwrap();
            let slow_outcome = prober.probe(&slow_target).await;
            assert!(matches!(
                slow_outcome,
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::TimedOut,
                    http_status: None,
                    ..
                }
            ));
        });
    }

    #[test]
    fn localhost_falls_back_immediately_from_ipv4_refused_to_ipv6_loopback() {
        tauri::async_runtime::block_on(async {
            let v6_listener = TcpListener::bind("[::1]:0")
                .await
                .expect("IPv6 loopback [::1]:0 must bind in test environment");
            let port = v6_listener.local_addr().unwrap().port();
            // Ensure IPv4 on that same port is not bound by us (`127.0.0.1:port` will refuse).
            tokio::spawn(async move {
                let (mut sock, _) = v6_listener.accept().await.unwrap();
                let mut discard = [0u8; 512];
                let _ = sock.read(&mut discard).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await;
            });

            let target =
                VerifiedHealthTarget::parse(&format!("http://localhost:{port}/v6-only")).unwrap();
            let outcome = LoopbackHttpProber::default().probe(&target).await;
            assert!(
                matches!(
                    outcome,
                    ProbeOutcome::Healthy {
                        http_status: 204,
                        ..
                    }
                ),
                "expected IPv6 fallback to succeed with 204, got {outcome:?}"
            );
        });
    }

    fn generate_self_signed_pem(dir: &std::path::Path, prefix: &str) -> String {
        let cert_path = dir.join(format!("{prefix}-cert.pem"));
        let key_path = dir.join(format!("{prefix}-key.pem"));
        let output = StdCommand::new("/usr/bin/openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "2",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1",
                "-keyout",
            ])
            .arg(&key_path)
            .arg("-out")
            .arg(&cert_path)
            .output()
            .expect("/usr/bin/openssl must be available for TLS tests");
        assert!(
            output.status.success(),
            "openssl self-signed cert generation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        format!(
            "{}\n{}",
            std::fs::read_to_string(&cert_path).unwrap(),
            std::fs::read_to_string(&key_path).unwrap()
        )
    }

    fn generate_test_ca_and_server_pem(dir: &std::path::Path) -> (std::path::PathBuf, String) {
        let ca_key = dir.join("ca-key.pem");
        let ca_cert = dir.join("ca.pem");
        let srv_key = dir.join("srv-key.pem");
        let srv_csr = dir.join("srv.csr");
        let srv_ext = dir.join("srv.ext");
        let srv_cert = dir.join("srv.pem");

        let ca_out = StdCommand::new("/usr/bin/openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "2",
                "-subj",
                "/CN=DevOS Test Root CA",
                "-addext",
                "basicConstraints=critical,CA:TRUE,pathlen:0",
                "-addext",
                "keyUsage=critical,keyCertSign,cRLSign",
                "-keyout",
            ])
            .arg(&ca_key)
            .arg("-out")
            .arg(&ca_cert)
            .output()
            .expect("/usr/bin/openssl must be available for CA generation");
        assert!(
            ca_out.status.success(),
            "openssl CA generation failed: {}",
            String::from_utf8_lossy(&ca_out.stderr)
        );

        let csr_out = StdCommand::new("/usr/bin/openssl")
            .args([
                "req",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-subj",
                "/CN=localhost",
                "-keyout",
            ])
            .arg(&srv_key)
            .arg("-out")
            .arg(&srv_csr)
            .output()
            .expect("/usr/bin/openssl must be available for CSR generation");
        assert!(
            csr_out.status.success(),
            "openssl CSR generation failed: {}",
            String::from_utf8_lossy(&csr_out.stderr)
        );

        std::fs::write(
            &srv_ext,
            "basicConstraints=critical,CA:FALSE\n\
             keyUsage=critical,digitalSignature\n\
             extendedKeyUsage=serverAuth\n\
             subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1\n",
        )
        .unwrap();

        let sign_out = StdCommand::new("/usr/bin/openssl")
            .args(["x509", "-req", "-in"])
            .arg(&srv_csr)
            .arg("-CA")
            .arg(&ca_cert)
            .arg("-CAkey")
            .arg(&ca_key)
            .arg("-CAcreateserial")
            .args(["-days", "2", "-extfile"])
            .arg(&srv_ext)
            .arg("-out")
            .arg(&srv_cert)
            .output()
            .expect("/usr/bin/openssl must be available for leaf signing");
        assert!(
            sign_out.status.success(),
            "openssl leaf signing failed: {}",
            String::from_utf8_lossy(&sign_out.stderr)
        );

        let combined_server_pem = format!(
            "{}\n{}",
            std::fs::read_to_string(&srv_cert).unwrap(),
            std::fs::read_to_string(&srv_key).unwrap()
        );
        (ca_cert, combined_server_pem)
    }

    fn spawn_gio_tls_server_once<F>(combined_pem: String, handler: F) -> u16
    where
        F: FnOnce(TlsServerConnection) + Send + 'static,
    {
        let (port_tx, port_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let server_cert = TlsCertificate::from_pem(&combined_pem)
                .expect("PEM certificate must parse into gio::TlsCertificate");
            let listener = SocketListener::new();
            let bind_addr = InetSocketAddress::new(
                &InetAddress::from(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)),
                0,
            );
            let eff = listener
                .add_address(
                    &bind_addr,
                    gio::SocketType::Stream,
                    gio::SocketProtocol::Tcp,
                    None::<&gio::glib::Object>,
                )
                .expect("GIO SocketListener must bind 127.0.0.1:0");
            let port = eff.downcast::<InetSocketAddress>().unwrap().port();
            port_tx.send(port).unwrap();

            if let Ok((stream, _)) = listener.accept(None::<&Cancellable>) {
                let tls_srv = TlsServerConnection::new(&stream, Some(&server_cert))
                    .expect("TlsServerConnection must initialize when TLS is supported");
                tls_srv.set_advertised_protocols(["http/1.1"]);
                handler(tls_srv);
            }
        });

        port_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("TLS test server must report bound port")
    }

    #[test]
    fn https_prober_rejects_plaintext_and_self_signed_tls_certificates() {
        tauri::async_runtime::block_on(async {
            // Dedicated unit assertion for `TlsUnavailable` classification regardless of host modules.
            let unavail_err =
                gtk::glib::Error::new(gio::TlsError::Unavailable, "TLS support is not available");
            assert_eq!(
                classify_gio_tls_error(&unavail_err, false),
                HealthFailureReason::TlsUnavailable
            );

            let probe_timeout = Duration::from_millis(900);
            let connect_timeout = Duration::from_millis(450);

            if !gio::TlsBackend::default().supports_tls() {
                // Environment lacks `glib-networking`: explicitly assert `TlsUnavailable` and zero `GCancellable` leak.
                let plain_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let plain_port = plain_listener.local_addr().unwrap().port();
                tokio::spawn(async move {
                    let _ = plain_listener.accept().await;
                });
                let target =
                    VerifiedHealthTarget::parse(&format!("https://127.0.0.1:{plain_port}/"))
                        .unwrap();
                let (outcome, weak_cancel) = probe_https_loopback_gio_for_test(
                    &target,
                    probe_timeout,
                    connect_timeout,
                    None,
                )
                .await;
                assert!(
                    weak_cancel.upgrade().is_none(),
                    "GCancellable leaked on TlsUnavailable"
                );
                assert!(
                    matches!(
                        outcome,
                        ProbeOutcome::Unhealthy {
                            failure_reason: HealthFailureReason::TlsUnavailable,
                            http_status: None,
                            ..
                        }
                    ),
                    "expected TlsUnavailable when gio::TlsBackend::supports_tls() is false, got {outcome:?}"
                );
                return;
            }

            // `supports_tls()` is true: `TlsUnavailable` must NEVER be accepted below!
            // 1. Plaintext HTTP server probed over `https://` -> strictly `TlsError` (never `TlsUnavailable` or `Healthy`).
            let plain_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let plain_port = plain_listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = plain_listener.accept().await {
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
                }
            });
            let plain_target =
                VerifiedHealthTarget::parse(&format!("https://127.0.0.1:{plain_port}/")).unwrap();
            let (plain_outcome, plain_weak) = probe_https_loopback_gio_for_test(
                &plain_target,
                probe_timeout,
                connect_timeout,
                None,
            )
            .await;
            assert!(
                plain_weak.upgrade().is_none(),
                "GCancellable leaked on plaintext-over-HTTPS failure"
            );
            assert!(
                matches!(
                    plain_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::TlsError,
                        http_status: None,
                        ..
                    }
                ),
                "plaintext server over https must fail with strict TlsError, got {plain_outcome:?}"
            );

            // 2. Real self-signed TLS server on 127.0.0.1:0 -> strictly rejected as `TlsUntrusted`!
            let dir = tempfile::tempdir().unwrap();
            let self_signed_pem = generate_self_signed_pem(dir.path(), "self");
            let tls_port = spawn_gio_tls_server_once(self_signed_pem.clone(), |tls_srv| {
                let _ = tls_srv.handshake(None::<&Cancellable>);
            });
            let tls_target =
                VerifiedHealthTarget::parse(&format!("https://localhost:{tls_port}/health"))
                    .unwrap();
            let (tls_outcome, tls_weak) = probe_https_loopback_gio_for_test(
                &tls_target,
                probe_timeout,
                connect_timeout,
                None,
            )
            .await;
            assert!(
                tls_weak.upgrade().is_none(),
                "GCancellable leaked on self-signed TLS rejection"
            );
            assert!(
                matches!(
                    tls_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::TlsUntrusted,
                        http_status: None,
                        ..
                    }
                ),
                "self-signed TLS certificate must be strictly rejected as TlsUntrusted, got {tls_outcome:?}"
            );

            // 3. Full post-handshake HTTPS coverage using an injected test CA (`TlsFileDatabase`):
            //    `200 OK -> Healthy` (verifying ALPN `http/1.1` & streaming body immediate close),
            //    `302 -> RedirectBlocked` (0 trap hits), `503 -> HttpStatus`, `>4 KiB -> InvalidHttpResponse`,
            //    slowloris -> `TimedOut`, and untrusted cert still rejected with `TlsUntrusted`.
            let (ca_cert_path, server_pem) = generate_test_ca_and_server_pem(dir.path());

            // 3a. Untrusted self-signed cert is STILL rejected as `TlsUntrusted` when custom CA is active.
            let rogue_port = spawn_gio_tls_server_once(self_signed_pem, |tls_srv| {
                let _ = tls_srv.handshake(None::<&Cancellable>);
            });
            let rogue_target =
                VerifiedHealthTarget::parse(&format!("https://localhost:{rogue_port}/health"))
                    .unwrap();
            let (rogue_outcome, rogue_weak) = probe_https_loopback_gio_for_test(
                &rogue_target,
                probe_timeout,
                connect_timeout,
                Some(ca_cert_path.clone()),
            )
            .await;
            assert!(rogue_weak.upgrade().is_none());
            assert!(matches!(
                rogue_outcome,
                ProbeOutcome::Unhealthy {
                    failure_reason: HealthFailureReason::TlsUntrusted,
                    http_status: None,
                    ..
                }
            ));

            // 3b. Trusted HTTPS `200 OK -> Healthy` with ALPN `http/1.1` and streaming body.
            let wire_req_slot = Arc::new(StdMutex::new(String::new()));
            let negotiated_alpn = Arc::new(StdMutex::new(None::<String>));
            let wire_srv = Arc::clone(&wire_req_slot);
            let alpn_srv = Arc::clone(&negotiated_alpn);
            let ok_port = spawn_gio_tls_server_once(server_pem.clone(), move |tls_srv| {
                tls_srv
                    .handshake(None::<&Cancellable>)
                    .expect("CA-signed server handshake must succeed");
                *alpn_srv.lock().unwrap() = tls_srv.negotiated_protocol().map(|s| s.to_string());
                let mut req_buf = [0u8; 512];
                let n = tls_srv
                    .input_stream()
                    .read(&mut req_buf, None::<&Cancellable>)
                    .unwrap();
                *wire_srv.lock().unwrap() = String::from_utf8_lossy(&req_buf[..n]).into_owned();
                let _ = tls_srv.output_stream().write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nstreaming-body",
                    None::<&Cancellable>,
                );
                let _ = tls_srv.output_stream().flush(None::<&Cancellable>);
                let _ = tls_srv.close(None::<&Cancellable>);
            });
            let ok_target =
                VerifiedHealthTarget::parse(&format!("https://localhost:{ok_port}/ready?tls=1"))
                    .unwrap();
            let (ok_outcome, ok_weak) = probe_https_loopback_gio_for_test(
                &ok_target,
                probe_timeout,
                connect_timeout,
                Some(ca_cert_path.clone()),
            )
            .await;
            assert!(
                ok_weak.upgrade().is_none(),
                "completed HTTPS 200 probe must drop GCancellable cleanly (zero leak)"
            );
            assert!(
                matches!(
                    ok_outcome,
                    ProbeOutcome::Healthy {
                        http_status: 200,
                        ..
                    }
                ),
                "expected trusted HTTPS 200 Healthy, got {ok_outcome:?}"
            );
            assert_eq!(negotiated_alpn.lock().unwrap().as_deref(), Some("http/1.1"));
            let https_wire_req = wire_req_slot.lock().unwrap().clone();
            assert!(https_wire_req.starts_with("GET /ready?tls=1 HTTP/1.1\r\n"));
            assert!(https_wire_req.contains(&format!("Host: localhost:{ok_port}\r\n")));
            assert!(https_wire_req.contains("Connection: close\r\n"));

            // 3c. Trusted HTTPS `302 Found -> RedirectBlocked` without following Location.
            let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let trap_port = trap_listener.local_addr().unwrap().port();
            let trap_hits = Arc::new(AtomicUsize::new(0));
            let trap_hits_srv = Arc::clone(&trap_hits);
            tokio::spawn(async move {
                if trap_listener.accept().await.is_ok() {
                    trap_hits_srv.fetch_add(1, Ordering::SeqCst);
                }
            });
            let redir_port = spawn_gio_tls_server_once(server_pem.clone(), move |tls_srv| {
                tls_srv.handshake(None::<&Cancellable>).unwrap();
                let mut discard = [0u8; 512];
                let _ = tls_srv
                    .input_stream()
                    .read(&mut discard, None::<&Cancellable>);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1:{trap_port}/cb?secret=xyz\r\n\r\n"
                );
                let _ = tls_srv
                    .output_stream()
                    .write_all(resp.as_bytes(), None::<&Cancellable>);
                let _ = tls_srv.close(None::<&Cancellable>);
            });
            let redir_target =
                VerifiedHealthTarget::parse(&format!("https://127.0.0.1:{redir_port}/login"))
                    .unwrap();
            let (redir_outcome, redir_weak) = probe_https_loopback_gio_for_test(
                &redir_target,
                probe_timeout,
                connect_timeout,
                Some(ca_cert_path.clone()),
            )
            .await;
            assert!(redir_weak.upgrade().is_none());
            assert!(
                matches!(
                    redir_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::RedirectBlocked,
                        http_status: Some(302),
                        ..
                    }
                ),
                "expected HTTPS 302 RedirectBlocked, got {redir_outcome:?}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(trap_hits.load(Ordering::SeqCst), 0);

            // 3d. Trusted HTTPS `503 Service Unavailable -> HttpStatus(503)`.
            let err_503_port = spawn_gio_tls_server_once(server_pem.clone(), move |tls_srv| {
                tls_srv.handshake(None::<&Cancellable>).unwrap();
                let mut discard = [0u8; 512];
                let _ = tls_srv
                    .input_stream()
                    .read(&mut discard, None::<&Cancellable>);
                let _ = tls_srv.output_stream().write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n",
                    None::<&Cancellable>,
                );
                let _ = tls_srv.close(None::<&Cancellable>);
            });
            let err_503_target =
                VerifiedHealthTarget::parse(&format!("https://localhost:{err_503_port}/ready"))
                    .unwrap();
            let (err_503_outcome, err_503_weak) = probe_https_loopback_gio_for_test(
                &err_503_target,
                probe_timeout,
                connect_timeout,
                Some(ca_cert_path.clone()),
            )
            .await;
            assert!(err_503_weak.upgrade().is_none());
            assert!(
                matches!(
                    err_503_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::HttpStatus,
                        http_status: Some(503),
                        ..
                    }
                ),
                "expected HTTPS 503 HttpStatus, got {err_503_outcome:?}"
            );

            // 3e. Trusted HTTPS `>4 KiB` header line without newline -> `InvalidHttpResponse`.
            let over_port = spawn_gio_tls_server_once(server_pem.clone(), move |tls_srv| {
                tls_srv.handshake(None::<&Cancellable>).unwrap();
                let mut discard = [0u8; 512];
                let _ = tls_srv
                    .input_stream()
                    .read(&mut discard, None::<&Cancellable>);
                let mut oversized = b"HTTP/1.1 ".to_vec();
                oversized.extend(std::iter::repeat_n(b'X', 5_000));
                let _ = tls_srv
                    .output_stream()
                    .write_all(&oversized, None::<&Cancellable>);
                let _ = tls_srv.close(None::<&Cancellable>);
            });
            let over_target =
                VerifiedHealthTarget::parse(&format!("https://localhost:{over_port}/big")).unwrap();
            let (over_outcome, over_weak) = probe_https_loopback_gio_for_test(
                &over_target,
                probe_timeout,
                connect_timeout,
                Some(ca_cert_path.clone()),
            )
            .await;
            assert!(over_weak.upgrade().is_none());
            assert!(
                matches!(
                    over_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::InvalidHttpResponse,
                        http_status: None,
                        ..
                    }
                ),
                "expected HTTPS >4 KiB line to fail as InvalidHttpResponse, got {over_outcome:?}"
            );

            // 3f. Trusted HTTPS slowloris server stalling mid-status-line -> `TimedOut` within probe budget.
            let slow_port = spawn_gio_tls_server_once(server_pem, move |tls_srv| {
                if tls_srv.handshake(None::<&Cancellable>).is_ok() {
                    let mut discard = [0u8; 512];
                    let _ = tls_srv
                        .input_stream()
                        .read(&mut discard, None::<&Cancellable>);
                    let _ = tls_srv
                        .output_stream()
                        .write_all(b"HTTP/1.1 ", None::<&Cancellable>);
                    let _ = tls_srv.output_stream().flush(None::<&Cancellable>);
                    std::thread::sleep(Duration::from_millis(600));
                }
            });
            let slow_target =
                VerifiedHealthTarget::parse(&format!("https://localhost:{slow_port}/slow"))
                    .unwrap();
            let (slow_outcome, _slow_weak) = probe_https_loopback_gio_for_test(
                &slow_target,
                Duration::from_millis(220),
                Duration::from_millis(120),
                Some(ca_cert_path),
            )
            .await;
            assert!(
                matches!(
                    slow_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::TimedOut,
                        http_status: None,
                        ..
                    }
                ),
                "expected HTTPS slowloris server to time out, got {slow_outcome:?}"
            );

            // 4. Sub-second per-family attempt budget cancels a stalled candidate at ~connect_timeout
            // and disconnects `connect_cancelled` cleanly on scope exit without leaking `outer`.
            let outer = Cancellable::new();
            let outer_weak = outer.downgrade();
            let attempt_started = Instant::now();
            let cancelled = tauri::async_runtime::spawn_blocking(move || {
                let res = run_with_attempt_cancellable(
                    &outer,
                    Duration::from_millis(120),
                    |attempt_cancel| {
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while !attempt_cancel.is_cancelled() && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        attempt_cancel.is_cancelled()
                    },
                );
                drop(outer);
                res
            })
            .await
            .unwrap();
            let attempt_elapsed = attempt_started.elapsed();
            assert!(
                cancelled,
                "attempt cancellable must fire on sub-second budget"
            );
            assert!(
                attempt_elapsed < Duration::from_millis(600),
                "sub-second attempt budget must not round up to 1s, took {attempt_elapsed:?}"
            );
            assert!(
                outer_weak.upgrade().is_none(),
                "outer GCancellable must be unref'd after run_with_attempt_cancellable disconnects"
            );
        });
    }

    #[test]
    fn cancel_gio_on_drop_disarms_without_leaking_gobject_and_poisoned_health_locks_recover() {
        // 1. Disarmed `CancelGioOnDrop` skips `.cancel()` AND drops its `Cancellable` reference (`WeakRef -> None`).
        let cancellable = Cancellable::new();
        let weak = cancellable.downgrade();
        let mut disarmed_guard = CancelGioOnDrop::new(cancellable.clone());
        disarmed_guard.disarm();
        drop(disarmed_guard);
        assert!(
            !cancellable.is_cancelled(),
            "disarmed guard must not cancel Cancellable"
        );
        assert!(weak.upgrade().is_some());
        drop(cancellable);
        assert!(
            weak.upgrade().is_none(),
            "disarmed CancelGioOnDrop must release its GObject refcount to 0"
        );

        // 2. Armed `CancelGioOnDrop` cancels on drop and still releases its reference.
        let armed_cancellable = Cancellable::new();
        let armed_weak = armed_cancellable.downgrade();
        let armed_guard = CancelGioOnDrop::new(armed_cancellable.clone());
        drop(armed_guard);
        assert!(armed_cancellable.is_cancelled());
        drop(armed_cancellable);
        assert!(armed_weak.upgrade().is_none());

        // 3. Poisoned `RunHealthState` and `ObserverLease` `StdMutex` recover cleanly without panicking.
        struct StaticHealthyProber;
        impl HealthProber for StaticHealthyProber {
            fn probe<'a>(
                &'a self,
                _target: &'a VerifiedHealthTarget,
            ) -> Pin<Box<dyn Future<Output = ProbeOutcome> + Send + 'a>> {
                Box::pin(async {
                    ProbeOutcome::Healthy {
                        http_status: 200,
                        latency_ms: 3,
                    }
                })
            }
        }

        let health_state = Arc::new(StdMutex::new(RunHealthState::new_checking()));
        let lease = Arc::new(ObserverLease::new(Duration::from_secs(8)));
        {
            let h = Arc::clone(&health_state);
            let l = Arc::clone(&lease);
            let _ = std::thread::spawn(move || {
                let _hg = h.lock().unwrap();
                let _lg = l.state.lock().unwrap();
                panic!("poison health and lease mutexes");
            })
            .join();
        }
        assert!(health_state.lock().is_err());
        assert!(lease.state.lock().is_err());

        tauri::async_runtime::block_on(async {
            lease.refresh();
            assert!(lease.is_observed_now());
            let (cancel_tx, cancel_rx) = watch::channel(false);
            let state_loop = Arc::clone(&health_state);
            let lease_loop = Arc::clone(&lease);
            let handle = tokio::spawn(run_health_probe_loop(
                "http://127.0.0.1:3000/health".into(),
                state_loop,
                lease_loop,
                Arc::new(StaticHealthyProber),
                HealthProbeSchedule {
                    initial_delay: Duration::ZERO,
                    boot_interval: Duration::from_millis(50),
                    steady_interval: Duration::from_millis(50),
                    boot_refused_retries: 1,
                },
                cancel_rx,
            ));

            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let dto = health_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .to_dto();
                if dto.status == ServiceHealthStatus::Healthy {
                    assert_eq!(dto.http_status, Some(200));
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "poisoned health loop did not update"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = cancel_tx.send(true);
            handle.await.unwrap();
        });
    }
}
