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
            let mut state = self.state.lock().unwrap();
            state.last_observed_at = Some(tokio::time::Instant::now());
        }
        self.notify.notify_waiters();
    }

    pub fn is_observed_now(&self) -> bool {
        let state = self.state.lock().unwrap();
        let Some(last) = state.last_observed_at else {
            return false;
        };
        tokio::time::Instant::now().saturating_duration_since(last) <= state.lease_duration
    }

    #[cfg(test)]
    pub fn set_lease_duration_for_test(&self, duration: Duration) {
        let mut state = self.state.lock().unwrap();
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
        let mut state = health_state.lock().unwrap();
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
            let mut state = health_state.lock().unwrap();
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

async fn race_with_cancel<T, F: Future<Output = T>>(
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

struct CancelGioOnDrop(Cancellable);

impl Drop for CancelGioOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn probe_https_loopback_gio(
    target: &VerifiedHealthTarget,
    probe_timeout: Duration,
    connect_timeout: Duration,
) -> ProbeOutcome {
    let started = Instant::now();
    let cancellable = Cancellable::new();
    let cancel_guard = CancelGioOnDrop(cancellable.clone());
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
            std::mem::forget(cancel_guard);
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

fn probe_https_loopback_gio_blocking(
    target: &VerifiedHealthTarget,
    started: Instant,
    probe_timeout: Duration,
    connect_timeout: Duration,
    outer_cancellable: &Cancellable,
) -> ProbeOutcome {
    let mut saw_refused = false;
    let mut saw_timeout = false;

    for (index, &addr) in target.addrs.iter().enumerate() {
        assert!(
            addr.ip().is_loopback(),
            "HTTPS health prober attempted non-loopback socket address"
        );
        if outer_cancellable.is_cancelled() || started.elapsed() >= probe_timeout {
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
        let timeout_secs = if index + 1 < target.addrs.len() {
            connect_timeout.as_secs().max(1) as u32
        } else {
            probe_timeout.as_secs().max(2) as u32
        };
        client.set_timeout(timeout_secs);

        let tcp_conn = match gio::prelude::SocketClientExt::connect(
            &client,
            &socket_addr,
            Some(outer_cancellable),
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
                let _ = tcp_conn.close(None::<&Cancellable>);
                let reason = classify_gio_tls_error(&err, false);
                return ProbeOutcome::unhealthy(
                    reason,
                    None,
                    Some(started.elapsed().as_millis() as u64),
                );
            }
        };

        let cert_rejected = Arc::new(AtomicBool::new(false));
        let cert_rejected_hook = Arc::clone(&cert_rejected);
        tls_conn.connect_accept_certificate(move |_conn, _peer_cert, _errors| {
            cert_rejected_hook.store(true, Ordering::SeqCst);
            false
        });
        tls_conn.set_advertised_protocols(["http/1.1"]);

        if let Err(err) = tls_conn.handshake(Some(outer_cancellable)) {
            let _ = tls_conn.close(None::<&Cancellable>);
            let reason = classify_gio_tls_error(&err, cert_rejected.load(Ordering::SeqCst));
            return ProbeOutcome::unhealthy(
                reason,
                None,
                Some(started.elapsed().as_millis() as u64),
            );
        }

        let out_stream = tls_conn.output_stream();
        if let Err(err) = out_stream.write_all(&target.request_bytes, Some(outer_cancellable)) {
            let _ = tls_conn.close(None::<&Cancellable>);
            let reason = classify_gio_post_handshake_error(&err);
            return ProbeOutcome::unhealthy(
                reason,
                None,
                Some(started.elapsed().as_millis() as u64),
            );
        }
        let _ = out_stream.flush(Some(outer_cancellable));

        let in_stream = tls_conn.input_stream();
        let mut buffer = Vec::with_capacity(256);
        let mut scratch = [0u8; 512];
        loop {
            if let Some(newline_pos) = buffer.iter().position(|&b| b == b'\n') {
                let _ = tls_conn.close(None::<&Cancellable>);
                let latency_ms = started.elapsed().as_millis() as u64;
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
                let _ = tls_conn.close(None::<&Cancellable>);
                return ProbeOutcome::unhealthy(
                    HealthFailureReason::InvalidHttpResponse,
                    None,
                    Some(started.elapsed().as_millis() as u64),
                );
            }
            if buffer.len() >= MAX_PROBE_RESPONSE_BYTES {
                let _ = tls_conn.close(None::<&Cancellable>);
                return ProbeOutcome::unhealthy(
                    HealthFailureReason::InvalidHttpResponse,
                    None,
                    Some(started.elapsed().as_millis() as u64),
                );
            }
            let max_read = scratch.len().min(MAX_PROBE_RESPONSE_BYTES - buffer.len());
            match in_stream.read(&mut scratch[..max_read], Some(outer_cancellable)) {
                Ok(0) => {
                    let _ = tls_conn.close(None::<&Cancellable>);
                    let latency_ms = started.elapsed().as_millis() as u64;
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
                    let _ = tls_conn.close(None::<&Cancellable>);
                    let reason = classify_gio_post_handshake_error(&err);
                    return ProbeOutcome::unhealthy(
                        reason,
                        None,
                        Some(started.elapsed().as_millis() as u64),
                    );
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

        for rejected in [
            "",
            "http://example.com:8080/health",
            "http://192.168.1.10:8080/health",
            "http://0.0.0.0:8080/health",
            "http://[::]:8080/health",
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
            let Ok(v6_listener) = TcpListener::bind("[::1]:0").await else {
                return;
            };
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

    #[test]
    fn https_prober_rejects_plaintext_and_self_signed_tls_certificates() {
        tauri::async_runtime::block_on(async {
            let prober = LoopbackHttpProber {
                probe_timeout: Duration::from_millis(900),
                connect_timeout: Duration::from_millis(450),
            };

            // 1. Plaintext HTTP server probed over `https://` -> TlsError or TlsUnavailable (never Healthy).
            let plain_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let plain_port = plain_listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = plain_listener.accept().await {
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
                }
            });
            let plain_target =
                VerifiedHealthTarget::parse(&format!("https://127.0.0.1:{plain_port}/")).unwrap();
            let plain_outcome = prober.probe(&plain_target).await;
            assert!(
                matches!(
                    plain_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::TlsError
                            | HealthFailureReason::TlsUnavailable,
                        ..
                    }
                ),
                "plaintext server over https must fail TLS, got {plain_outcome:?}"
            );

            // 2. Real self-signed TLS server on 127.0.0.1:0 -> rejected with TlsUntrusted (or TlsUnavailable).
            let dir = tempfile::tempdir().unwrap();
            let cert_path = dir.path().join("cert.pem");
            let key_path = dir.path().join("key.pem");
            let cert_gen = StdCommand::new("/usr/bin/openssl")
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-days",
                    "1",
                    "-subj",
                    "/CN=localhost",
                    "-addext",
                    "subjectAltName=DNS:localhost,IP:127.0.0.1",
                    "-keyout",
                ])
                .arg(&key_path)
                .arg("-out")
                .arg(&cert_path)
                .output();

            let Ok(output) = cert_gen else {
                return;
            };
            assert!(output.status.success(), "openssl cert generation failed");
            let combined_pem = format!(
                "{}\n{}",
                std::fs::read_to_string(&cert_path).unwrap(),
                std::fs::read_to_string(&key_path).unwrap()
            );

            let (port_tx, port_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let Ok(server_cert) = TlsCertificate::from_pem(&combined_pem) else {
                    let _ = port_tx.send(None);
                    return;
                };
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
                        None::<&gtk::glib::Object>,
                    )
                    .unwrap();
                let port = eff.downcast::<InetSocketAddress>().unwrap().port();
                let _ = port_tx.send(Some(port));
                if let Ok((stream, _)) = listener.accept(None::<&Cancellable>)
                    && let Ok(tls_srv) = TlsServerConnection::new(&stream, Some(&server_cert))
                {
                    let _ = tls_srv.handshake(None::<&Cancellable>);
                }
            });

            let Some(tls_port) = port_rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
                return;
            };
            let tls_target =
                VerifiedHealthTarget::parse(&format!("https://localhost:{tls_port}/health"))
                    .unwrap();
            let tls_outcome = prober.probe(&tls_target).await;
            assert!(
                matches!(
                    tls_outcome,
                    ProbeOutcome::Unhealthy {
                        failure_reason: HealthFailureReason::TlsUntrusted
                            | HealthFailureReason::TlsUnavailable,
                        http_status: None,
                        ..
                    }
                ),
                "self-signed TLS certificate must be rejected as TlsUntrusted, got {tls_outcome:?}"
            );
        });
    }
}
