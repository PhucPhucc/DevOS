use std::{
    fs,
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::*;

const FIRST: &str = include_str!("../../tests/fixtures/procfs/stat-first");
const SECOND: &str = include_str!("../../tests/fixtures/procfs/stat-second");
const MEMORY: &str = include_str!("../../tests/fixtures/procfs/meminfo");

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("stat"), FIRST).unwrap();
    fs::write(dir.path().join("meminfo"), MEMORY).unwrap();
    dir
}

#[test]
fn first_sample_has_ram_and_second_has_cpu_delta_without_double_counting_guests() {
    let dir = fixture();
    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let now = Instant::now();

    let first = sampler.record(source.read(), now, String::new());
    assert_eq!(first.cpu.status, Status::Initializing);
    assert_eq!(first.cpu.usage_percent, None);
    assert_eq!(first.cpu.interval_ms, None);
    assert_eq!(first.memory.total_bytes, Some(1_073_741_824));
    assert_eq!(first.memory.available_bytes, Some(536_870_912));
    assert_eq!(first.memory.used_bytes, Some(536_870_912));

    fs::write(dir.path().join("stat"), SECOND).unwrap();
    let second = sampler.record(source.read(), now + Duration::from_secs(2), String::new());
    assert_eq!(second.cpu.status, Status::Ready);
    assert_eq!(second.cpu.usage_percent, Some(30.0));
    assert_eq!(second.cpu.interval_ms, Some(2_000));
}

#[test]
fn missing_denied_malformed_and_oversized_sources_are_independent() {
    let dir = fixture();
    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let now = Instant::now();

    fs::remove_file(dir.path().join("stat")).unwrap();
    let snapshot = sampler.record(source.read(), now, String::new());
    assert_eq!(snapshot.cpu.issue.unwrap().code, IssueCode::SourceMissing);
    assert_eq!(snapshot.memory.status, Status::Ready);

    fs::write(dir.path().join("stat"), FIRST).unwrap();
    let mut raw = source.read();
    raw.memory = Err(procfs::source_error(std::io::Error::from(
        std::io::ErrorKind::PermissionDenied,
    )));
    let snapshot = sampler.record(raw, now, String::new());
    assert_eq!(
        snapshot.memory.issue.unwrap().code,
        IssueCode::PermissionDenied
    );
    assert_eq!(snapshot.memory.used_bytes, None);
    assert_eq!(snapshot.cpu.status, Status::Initializing);

    for malformed in [
        "MemTotal: 0 kB\nMemAvailable: 0 kB\n",
        "MemTotal: 2 kB\nMemAvailable: 3 kB\n",
        "MemTotal: 20 MB\nMemAvailable: 3 kB\n",
        "MemTotal: 20 kB\nMemFree: 3 kB\n",
    ] {
        fs::write(dir.path().join("meminfo"), malformed).unwrap();
        let snapshot = sampler.record(source.read(), now, String::new());
        assert_eq!(
            snapshot.memory.issue.unwrap().code,
            IssueCode::MalformedData
        );
    }

    fs::write(dir.path().join("stat"), "cpu 1 2\n").unwrap();
    fs::write(dir.path().join("meminfo"), vec![b'x'; 20_000]).unwrap();
    let snapshot = sampler.record(source.read(), now, String::new());
    assert_eq!(snapshot.cpu.issue.unwrap().code, IssueCode::MalformedData);
    assert_eq!(snapshot.memory.issue.unwrap().code, IssueCode::LimitReached);
}

#[test]
fn regressions_zero_delta_and_long_gaps_never_look_like_idle_cpu() {
    let dir = fixture();
    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let mut now = Instant::now();
    let mut read = |stat| {
        fs::write(dir.path().join("stat"), stat).unwrap();
        now += Duration::from_secs(2);
        sampler.record(source.read(), now, String::new()).cpu
    };

    assert_eq!(read(SECOND).status, Status::Initializing);
    assert_eq!(read(SECOND).issue.unwrap().code, IssueCode::NoCpuDelta);
    assert_eq!(read(FIRST).issue.unwrap().code, IssueCode::CountersReset);
    assert_eq!(read(SECOND).usage_percent, Some(30.0));
    let snapshot = sampler.record(source.read(), now + Duration::from_secs(13), String::new());
    assert_eq!(snapshot.cpu.status, Status::Initializing);
    assert_eq!(snapshot.cpu.usage_percent, None);
}

#[test]
fn concurrent_requests_share_a_sample_and_unmap_resets_the_baseline() {
    async_runtime::block_on(async {
        let dir = Arc::new(fixture());
        let metrics = Metrics::default();
        let reads = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Barrier::new(2));
        let (started, mut notification) = async_runtime::channel(1);

        let first = async_runtime::spawn({
            let (metrics, dir, reads, gate) = (
                metrics.clone(),
                Arc::clone(&dir),
                Arc::clone(&reads),
                Arc::clone(&gate),
            );
            async move {
                metrics
                    .snapshot_with(Instant::now(), move || {
                        reads.fetch_add(1, Ordering::SeqCst);
                        started.blocking_send(()).unwrap();
                        gate.wait();
                        Procfs::fixture(dir.path()).read()
                    })
                    .await
                    .unwrap()
            }
        });

        notification.recv().await.unwrap();
        // Poll the second command while the blocking worker holds the guard.
        let second_request =
            metrics.snapshot_with(Instant::now(), || panic!("duplicate procfs read"));
        tokio::pin!(second_request);
        assert!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(
                    std::future::Future::poll(second_request.as_mut(), cx).is_pending(),
                )
            })
            .await
        );
        gate.wait();

        let first = first.await.unwrap();
        let second = second_request.await.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(first.sampled_at, second.sampled_at);
        assert_eq!(first.cpu.status, Status::Initializing);
        assert_eq!(second.cpu.status, Status::Initializing);

        {
            let mut state = metrics.state.lock().await;
            state.last.as_mut().unwrap().0 -= Duration::from_millis(5_250);
            state.baseline.as_mut().unwrap().0 -= Duration::from_millis(5_250);
        }
        fs::write(dir.path().join("stat"), SECOND).unwrap();
        let next = metrics
            .snapshot_with(Instant::now(), {
                let dir = Arc::clone(&dir);
                move || Procfs::fixture(dir.path()).read()
            })
            .await
            .unwrap();
        assert_eq!(next.cpu.usage_percent, Some(30.0));
        assert!(next.cpu.interval_ms.unwrap() >= 5_250);

        metrics.mark_unmapped();
        assert!(matches!(
            metrics
                .snapshot_with(Instant::now(), || panic!("hidden procfs read"))
                .await,
            Err(SampleError::Paused)
        ));
        metrics.mark_mapped();
        let resumed = metrics
            .snapshot_with(Instant::now(), move || Procfs::fixture(dir.path()).read())
            .await
            .unwrap();
        assert_eq!(resumed.cpu.status, Status::Initializing);
        assert_eq!(resumed.cpu.interval_ms, None);
    });
}
