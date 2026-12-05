use std::{
    collections::HashMap,
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::{
    storage::{LinuxStorageProbe, PoolIdentity, ProbedTarget, StorageMountId, StorageProbe},
    sysfs::{ThermalProbe, ThermalSensor, Thermals},
    *,
};

const FIRST: &str = include_str!("../../tests/fixtures/procfs/stat-first");
const SECOND: &str = include_str!("../../tests/fixtures/procfs/stat-second");
const MEMORY: &str = include_str!("../../tests/fixtures/procfs/meminfo");

struct FakeStorageProbe {
    home: Option<PathBuf>,
    targets: HashMap<PathBuf, Result<ProbedTarget, IssueCode>>,
}

impl StorageProbe for FakeStorageProbe {
    fn home_dir(&self) -> Option<PathBuf> {
        self.home.clone()
    }

    fn probe_mount(&self, path: &Path) -> Result<ProbedTarget, IssueCode> {
        self.targets
            .get(path)
            .cloned()
            .unwrap_or(Err(IssueCode::SourceMissing))
    }
}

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
    assert_eq!(first.memory.status, Status::Ready);
    assert_eq!(first.memory.total_bytes, Some(1_073_741_824));
    assert_eq!(first.memory.available_bytes, Some(536_870_912));
    assert_eq!(first.memory.used_bytes, Some(536_870_912));
    // Decoupled 4-line meminfo fixture omits SwapTotal/SwapFree without breaking RAM.
    assert_eq!(first.swap.status, SwapStatus::Unavailable);
    assert_eq!(first.swap.issue.unwrap().code, IssueCode::MalformedData);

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
    assert_eq!(snapshot.swap.issue.unwrap().code, IssueCode::LimitReached);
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
            *state.last_started.as_mut().unwrap() -= Duration::from_millis(5_250);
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

#[test]
fn swap_and_load_average_cover_active_unconfigured_decoupled_and_fallback_states() {
    let dir = fixture();
    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let now = Instant::now();

    // 1. Active swap + multi-core stat + valid loadavg.
    fs::write(
        dir.path().join("stat"),
        "cpu  200 20 100 650 30 5 10 5 30 2\n\
         cpu0 50 5 25 160 10 1 2 1 5 0\n\
         cpu1 50 5 25 160 10 1 2 1 5 0\n\
         cpu2 50 5 25 160 10 1 2 1 5 0\n\
         cpu3 50 5 25 170 0 2 4 2 15 2\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("meminfo"),
        "MemTotal: 1048576 kB\nMemAvailable: 524288 kB\nSwapTotal: 8388604 kB\nSwapFree: 7134340 kB\n",
    )
    .unwrap();
    fs::write(dir.path().join("loadavg"), "0.97 0.99 1.02 1/1826 86\n").unwrap();

    let snap = sampler.record(source.read(), now, String::new());
    assert_eq!(snap.swap.status, SwapStatus::Ready);
    assert_eq!(snap.swap.total_bytes, Some(8_388_604 * 1_024));
    assert_eq!(snap.swap.available_bytes, Some(7_134_340 * 1_024));
    assert_eq!(snap.swap.used_bytes, Some((8_388_604 - 7_134_340) * 1_024));
    assert_eq!(snap.swap.issue, None);
    assert_eq!(snap.load_average.status, Status::Ready);
    assert_eq!(snap.load_average.one, Some(0.97));
    assert_eq!(snap.load_average.five, Some(0.99));
    assert_eq!(snap.load_average.fifteen, Some(1.02));
    assert_eq!(snap.load_average.logical_cores, Some(4));

    // 2. SwapTotal == 0 -> notConfigured (0, 0, 0), never unavailable or NaN.
    fs::write(
        dir.path().join("meminfo"),
        "MemTotal: 1048576 kB\nMemAvailable: 524288 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
    )
    .unwrap();
    let unconfigured = sampler.record(source.read(), now + Duration::from_secs(2), String::new());
    assert_eq!(unconfigured.swap.status, SwapStatus::NotConfigured);
    assert_eq!(unconfigured.swap.total_bytes, Some(0));
    assert_eq!(unconfigured.swap.available_bytes, Some(0));
    assert_eq!(unconfigured.swap.used_bytes, Some(0));
    assert_eq!(unconfigured.swap.issue, None);

    // 3. Malformed RAM leaves valid Swap intact, and missing per-CPU lines fall back to sysconf.
    fs::write(
        dir.path().join("meminfo"),
        "MemTotal: 100 kB\nMemAvailable: 200 kB\nSwapTotal: 1024 kB\nSwapFree: 256 kB\n",
    )
    .unwrap();
    fs::remove_file(dir.path().join("stat")).unwrap();
    let decoupled = sampler.record(source.read(), now + Duration::from_secs(4), String::new());
    assert_eq!(decoupled.memory.status, Status::Unavailable);
    assert_eq!(decoupled.swap.status, SwapStatus::Ready);
    assert_eq!(decoupled.swap.used_bytes, Some(768 * 1_024));
    assert_eq!(decoupled.load_average.status, Status::Ready);
    assert!(decoupled.load_average.logical_cores.unwrap() >= 1);

    // 4. Negative or non-finite loadavg is rejected.
    fs::write(dir.path().join("loadavg"), "-0.10 0.50 1.00 1/100 42\n").unwrap();
    let bad_load = sampler.record(source.read(), now + Duration::from_secs(6), String::new());
    assert_eq!(bad_load.load_average.status, Status::Unavailable);
    assert_eq!(
        bad_load.load_average.issue.unwrap().code,
        IssueCode::MalformedData
    );
}

#[test]
fn storage_deduplicates_btrfs_shared_pool_isolates_separate_home_and_skips_remote_home() {
    let dir = fixture();
    let mut sampler = SamplingState::default();
    let now = Instant::now();
    let fsid = [0x29; 16];

    // 1. Fedora Btrfs subvol=root + subvol=home sharing one 16-byte fsid -> single Root & Home mount.
    let mut btrfs_targets = HashMap::new();
    btrfs_targets.insert(
        PathBuf::from("/"),
        Ok(ProbedTarget {
            pool: PoolIdentity::Btrfs(fsid),
            filesystem: "btrfs".into(),
            total_bytes: 500_000_000_000,
            used_bytes: 200_000_000_000,
            available_bytes: 290_000_000_000,
        }),
    );
    btrfs_targets.insert(
        PathBuf::from("/home/secretuser"),
        Ok(ProbedTarget {
            pool: PoolIdentity::Btrfs(fsid),
            filesystem: "btrfs".into(),
            total_bytes: 500_000_000_000,
            used_bytes: 200_000_000_000,
            available_bytes: 290_000_000_000,
        }),
    );
    let shared_source = Procfs::fixture(dir.path()).with_storage(Arc::new(FakeStorageProbe {
        home: Some(PathBuf::from("/home/secretuser")),
        targets: btrfs_targets,
    }));
    let shared = sampler.record(shared_source.read(), now, String::new());
    assert_eq!(shared.storage.status, Status::Ready);
    assert_eq!(shared.storage.issue, None);
    assert_eq!(shared.storage.mounts.len(), 1);
    assert_eq!(shared.storage.mounts[0].id, StorageMountId::Root);
    assert_eq!(shared.storage.mounts[0].label, "Root & Home");
    assert_eq!(shared.storage.mounts[0].mount_point, "/");
    assert!(shared.storage.mounts[0].shared_home);
    assert_eq!(shared.storage.mounts[0].filesystem, "btrfs");

    // 2. Separate / and /home filesystems -> 2 mounts, never leaking username in mountPoint.
    let mut split_targets = HashMap::new();
    split_targets.insert(
        PathBuf::from("/"),
        Ok(ProbedTarget {
            pool: PoolIdentity::Device(10),
            filesystem: "ext4".into(),
            total_bytes: 100_000_000_000,
            used_bytes: 40_000_000_000,
            available_bytes: 55_000_000_000,
        }),
    );
    split_targets.insert(
        PathBuf::from("/home/secretuser"),
        Ok(ProbedTarget {
            pool: PoolIdentity::Device(20),
            filesystem: "xfs".into(),
            total_bytes: 1_000_000_000_000,
            used_bytes: 300_000_000_000,
            available_bytes: 700_000_000_000,
        }),
    );
    let split_source = Procfs::fixture(dir.path()).with_storage(Arc::new(FakeStorageProbe {
        home: Some(PathBuf::from("/home/secretuser")),
        targets: split_targets,
    }));
    let split = sampler.record(
        split_source.read(),
        now + Duration::from_secs(2),
        String::new(),
    );
    assert_eq!(split.storage.status, Status::Ready);
    assert_eq!(split.storage.issue, None);
    assert_eq!(split.storage.mounts.len(), 2);
    assert_eq!(split.storage.mounts[0].mount_point, "/");
    assert!(!split.storage.mounts[0].shared_home);
    assert_eq!(split.storage.mounts[1].id, StorageMountId::Home);
    assert_eq!(split.storage.mounts[1].label, "Home");
    assert_eq!(split.storage.mounts[1].mount_point, "/home");
    let json = serde_json::to_string(&split.storage).unwrap();
    assert!(!json.contains("secretuser"));

    // 3. NFS/FUSE $HOME returns UnsupportedFs -> keeps Root ready with partial issue attached.
    let mut remote_home_targets = HashMap::new();
    remote_home_targets.insert(
        PathBuf::from("/"),
        Ok(ProbedTarget {
            pool: PoolIdentity::Device(10),
            filesystem: "ext4".into(),
            total_bytes: 100_000_000_000,
            used_bytes: 40_000_000_000,
            available_bytes: 55_000_000_000,
        }),
    );
    remote_home_targets.insert(
        PathBuf::from("/home/nfsuser"),
        Err(IssueCode::UnsupportedFs),
    );
    let remote_source = Procfs::fixture(dir.path()).with_storage(Arc::new(FakeStorageProbe {
        home: Some(PathBuf::from("/home/nfsuser")),
        targets: remote_home_targets,
    }));
    let partial = sampler.record(
        remote_source.read(),
        now + Duration::from_secs(4),
        String::new(),
    );
    assert_eq!(partial.storage.status, Status::Ready);
    assert_eq!(partial.storage.mounts.len(), 1);
    assert_eq!(partial.storage.mounts[0].id, StorageMountId::Root);
    assert_eq!(
        partial.storage.issue,
        Some(DataIssue::new(Source::Storage, IssueCode::UnsupportedFs))
    );
}

#[test]
fn disk_io_filters_partitions_zram_and_luks_mappers_and_tracks_baselines() {
    let dir = fixture();
    let sys_block = dir.path().join("sys/block");
    fs::create_dir_all(sys_block.join("nvme0n1/slaves")).unwrap();
    fs::create_dir_all(sys_block.join("nvme1n1/slaves")).unwrap();
    fs::create_dir_all(sys_block.join("zram0/slaves")).unwrap();
    fs::create_dir_all(sys_block.join("loop0/slaves")).unwrap();
    fs::create_dir_all(sys_block.join("dm-0/slaves/nvme1n1p3")).unwrap();

    let diskstats_t0 = "\
 259 0 nvme0n1 100 0 1000 50 200 0 2000 80 0 40 130
 259 1 nvme0n1p1 100 0 1000 50 200 0 2000 80 0 40 130
 259 2 nvme1n1 50 0 500 20 60 0 600 30 0 10 50
 259 3 nvme1n1p3 50 0 500 20 60 0 600 30 0 10 50
 253 0 dm-0 50 0 500 20 60 0 600 30 0 10 50
 251 0 zram0 999 0 99999 10 999 0 99999 10 0 10 20
   7 0 loop0 888 0 88888 10 0 0 0 0 0 10 10
";
    fs::write(dir.path().join("diskstats"), diskstats_t0).unwrap();

    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let t0 = Instant::now();

    // Sample 1: Initializing with 2 leaf disks (nvme0n1 + nvme1n1).
    let first = sampler.record(source.read(), t0, String::new());
    assert_eq!(first.disk_io.status, Status::Initializing);
    assert_eq!(first.disk_io.device_count, Some(2));
    assert_eq!(first.disk_io.read_bytes_per_sec, None);
    assert_eq!(first.disk_io.write_bytes_per_sec, None);

    // Sample 2 (+2s): nvme0n1 +200 read sectors / +400 write sectors; nvme1n1 +100 read / +200 write.
    // Total delta = 300 * 512 = 153_600 B read (76_800 B/s), 600 * 512 = 307_200 B write (153_600 B/s).
    let diskstats_t1 = "\
 259 0 nvme0n1 120 0 1200 60 240 0 2400 90 0 45 150
 259 1 nvme0n1p1 120 0 1200 60 240 0 2400 90 0 45 150
 259 2 nvme1n1 60 0 600 25 80 0 800 35 0 12 60
 253 0 dm-0 999 0 999999 25 999 0 999999 35 0 12 60
 251 0 zram0 9999 0 999999 10 9999 0 999999 10 0 10 20
";
    fs::write(dir.path().join("diskstats"), diskstats_t1).unwrap();
    let second = sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());
    assert_eq!(second.disk_io.status, Status::Ready);
    assert_eq!(second.disk_io.device_count, Some(2));
    assert_eq!(second.disk_io.read_bytes_per_sec, Some(76_800));
    assert_eq!(second.disk_io.write_bytes_per_sec, Some(153_600));
    assert_eq!(second.disk_io.interval_ms, Some(2_000));

    // Zero elapsed time -> NoTimeDelta.
    let zero_dt = sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());
    assert_eq!(zero_dt.disk_io.status, Status::Unavailable);
    assert_eq!(zero_dt.disk_io.issue.unwrap().code, IssueCode::NoTimeDelta);

    // Idle 0-sector delta over 2s is valid 0 B/s Ready.
    let idle = sampler.record(source.read(), t0 + Duration::from_secs(4), String::new());
    assert_eq!(idle.disk_io.status, Status::Ready);
    assert_eq!(idle.disk_io.read_bytes_per_sec, Some(0));
    assert_eq!(idle.disk_io.write_bytes_per_sec, Some(0));

    // Counter rollback on surviving device -> CountersReset, then recovers.
    fs::write(dir.path().join("diskstats"), diskstats_t0).unwrap();
    let reset = sampler.record(source.read(), t0 + Duration::from_secs(6), String::new());
    assert_eq!(reset.disk_io.status, Status::Unavailable);
    assert_eq!(reset.disk_io.issue.unwrap().code, IssueCode::CountersReset);

    // > 12s gap resets baseline to Initializing.
    let gap = sampler.record(source.read(), t0 + Duration::from_secs(20), String::new());
    assert_eq!(gap.disk_io.status, Status::Initializing);

    // 0 eligible leaf disks (only zram0 left) -> SourceMissing (never fake 0 B/s).
    fs::remove_dir_all(sys_block.join("nvme0n1")).unwrap();
    fs::remove_dir_all(sys_block.join("nvme1n1")).unwrap();
    let no_disks = sampler.record(source.read(), t0 + Duration::from_secs(22), String::new());
    assert_eq!(no_disks.disk_io.status, Status::Unavailable);
    assert_eq!(no_disks.disk_io.device_count, None);
    assert_eq!(
        no_disks.disk_io.issue.unwrap().code,
        IssueCode::SourceMissing
    );
}

#[test]
fn network_details_report_tunnel_rates_without_counting_them_in_hardware_totals() {
    let dir = fixture();
    fs::create_dir_all(dir.path().join("net")).unwrap();
    fs::create_dir_all(dir.path().join("sys/class/net/wlp0s20f3/device")).unwrap();
    fs::write(dir.path().join("sys/class/net/wlp0s20f3/flags"), "0x1003\n").unwrap();
    fs::write(dir.path().join("sys/class/net/wlp0s20f3/operstate"), "up\n").unwrap();
    fs::create_dir_all(dir.path().join("sys/class/net/tun_secret_vpn")).unwrap();
    fs::write(
        dir.path().join("sys/class/net/tun_secret_vpn/flags"),
        "0x1091\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("sys/class/net/tun_secret_vpn/operstate"),
        "up\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("sys/class/net/veth999")).unwrap();
    fs::write(dir.path().join("sys/class/net/veth999/flags"), "0x1303\n").unwrap();
    fs::write(dir.path().join("sys/class/net/veth999/operstate"), "up\n").unwrap();

    let net_t0 = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 50000 10 0 0 0 0 0 0 50000 10 0 0 0 0 0 0
wlp0s20f3: 10000 10 0 0 0 0 0 0 4000 10 0 0 0 0 0 0
tun_secret_vpn: 9000 10 0 0 0 0 0 0 3000 10 0 0 0 0 0 0
veth999: 8000 10 0 0 0 0 0 0 2000 10 0 0 0 0 0 0
";
    fs::write(dir.path().join("net/dev"), net_t0).unwrap();

    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let t0 = Instant::now();

    let first = sampler.record(source.read(), t0, String::new());
    assert_eq!(first.network.status, Status::Initializing);
    assert_eq!(first.network.interface_count, Some(1));
    assert_eq!(first.network.total_rx_bytes, Some(10_000));
    assert_eq!(first.network.total_tx_bytes, Some(4_000));
    assert_eq!(first.network.rx_bytes_per_sec, None);

    let net_t1 = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 90000 20 0 0 0 0 0 0 90000 20 0 0 0 0 0 0
wlp0s20f3: 16000 20 0 0 0 0 0 0 6000 20 0 0 0 0 0 0
tun_secret_vpn: 99000 20 0 0 0 0 0 0 99000 20 0 0 0 0 0 0
veth999: 88000 20 0 0 0 0 0 0 88000 20 0 0 0 0 0 0
";
    fs::write(dir.path().join("net/dev"), net_t1).unwrap();
    let second = sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());
    assert_eq!(second.network.status, Status::Ready);
    assert_eq!(second.network.interface_count, Some(1));
    assert_eq!(second.network.rx_bytes_per_sec, Some(3_000));
    assert_eq!(second.network.tx_bytes_per_sec, Some(1_000));
    assert_eq!(second.network.total_rx_bytes, Some(16_000));
    assert_eq!(second.network.total_tx_bytes, Some(6_000));
    let rows = second.network.interfaces.as_ref().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "tun_secret_vpn");
    assert!(!rows[0].included_in_total);
    assert_eq!(rows[0].rx_bytes_per_sec, Some(45_000));
    assert_eq!(rows[1].name, "wlp0s20f3");
    assert!(rows[1].included_in_total);
    assert_eq!(rows[1].tx_bytes_per_sec, Some(1_000));
    let wire = serde_json::to_value(&second.network).unwrap();
    assert_eq!(wire["interfaces"][1]["linkState"], "up");
    assert_eq!(wire["interfaces"][1]["totalRxBytes"], 16_000);
    assert_eq!(wire["interfaces"][1].as_object().unwrap().len(), 10);

    // Loopback-only namespace has zero active non-loopback interfaces -> Unavailable(SourceMissing), never Ready 0 B/s.
    let lo_only = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 1234 5 0 0 0 0 0 0 1234 5 0 0 0 0 0 0
";
    fs::write(dir.path().join("net/dev"), lo_only).unwrap();
    let mut lo_sampler = SamplingState::default();
    let lo_first = lo_sampler.record(source.read(), t0, String::new());
    assert_eq!(lo_first.network.status, Status::Unavailable);
    assert_eq!(lo_first.network.interface_count, None);
    assert_eq!(lo_first.network.rx_bytes_per_sec, None);
    assert_eq!(
        lo_first.network.issue.unwrap().code,
        IssueCode::SourceMissing
    );
    let lo_second = lo_sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());
    assert_eq!(lo_second.network.status, Status::Unavailable);
    assert_eq!(lo_second.network.interface_count, None);
    assert_eq!(lo_second.network.rx_bytes_per_sec, None);
    assert_eq!(lo_second.network.tx_bytes_per_sec, None);
    assert!(lo_second.network.interfaces.unwrap().is_empty());
}

#[test]
fn network_row_baselines_reset_on_replacement_and_report_down_idle_and_reset_separately() {
    let dir = fixture();
    let sys = dir.path().join("sys/class/net");
    let iface = sys.join("eth0");
    fs::create_dir_all(dir.path().join("net")).unwrap();
    let create_iface = || {
        fs::create_dir_all(iface.join("device")).unwrap();
        fs::write(iface.join("flags"), "0x1\n").unwrap();
        fs::write(iface.join("operstate"), "up\n").unwrap();
    };
    let set_counters = |rx: u64| {
        fs::write(
            dir.path().join("net/dev"),
            format!("Inter-|\n face |\n eth0: {rx} 0 0 0 0 0 0 0 200 0 0 0 0 0 0 0\n"),
        )
        .unwrap();
    };
    create_iface();
    let source = Procfs::fixture(dir.path());
    let mut state = SamplingState::default();
    let start = Instant::now();
    let mut sample = |step| {
        state
            .record(
                source.read(),
                start + Duration::from_secs(step),
                String::new(),
            )
            .network
    };
    set_counters(100);
    let first = sample(0).interfaces.unwrap().remove(0);
    assert_eq!(first.status, Status::Initializing);
    let idle = sample(1).interfaces.unwrap().remove(0);
    assert_eq!(idle.rx_bytes_per_sec, Some(0));

    fs::rename(&iface, sys.join("old-eth0")).unwrap();
    create_iface();
    set_counters(10_000);
    let replaced = sample(2).interfaces.unwrap().remove(0);
    assert_ne!(replaced.id, first.id);
    assert_eq!(replaced.status, Status::Initializing);
    assert_eq!(replaced.rx_bytes_per_sec, None);

    set_counters(30);
    let reset = sample(3).interfaces.unwrap().remove(0);
    assert_eq!(reset.status, Status::Initializing);
    assert_eq!(reset.issue, Some(IssueCode::CountersReset));
    assert_eq!(reset.total_rx_bytes, Some(30));

    fs::write(iface.join("operstate"), "down\n").unwrap();
    let no_active = sample(4);
    assert_eq!(no_active.issue.unwrap().code, IssueCode::SourceMissing);
    let down = no_active.interfaces.unwrap().remove(0);
    assert_eq!(down.link_state, NetLink::Down);
    assert!(!down.included_in_total);
    assert_eq!(down.rx_bytes_per_sec, None);

    fs::remove_file(dir.path().join("net/dev")).unwrap();
    assert!(sample(5).interfaces.is_none());
}

#[test]
fn thermals_follow_class_symlinks_reject_leaf_symlinks_escape_bidi_and_handle_empty_hwmon() {
    let dir = fixture();
    let hwmon_class = dir.path().join("sys/class/hwmon");
    let devices_root = dir.path().join("sys/devices");
    fs::create_dir_all(&hwmon_class).unwrap();

    // Non-thermal power supply chip (0 temp inputs) + dead 0-millidegree zone.
    let bat_real = devices_root.join("bat0");
    fs::create_dir_all(&bat_real).unwrap();
    fs::write(bat_real.join("name"), "BAT1\n").unwrap();
    symlink(&bat_real, hwmon_class.join("hwmon0")).unwrap();

    let dead_real = devices_root.join("dead0");
    fs::create_dir_all(&dead_real).unwrap();
    fs::write(dead_real.join("name"), "acpitz\n").unwrap();
    fs::write(dead_real.join("temp1_input"), "0\n").unwrap();
    symlink(&dead_real, hwmon_class.join("hwmon1")).unwrap();

    // With only non-thermal / 0-millidegree chips, thermals must be Unavailable(SourceMissing), never 0 °C.
    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let empty_snap = sampler.record(source.read(), Instant::now(), String::new());
    assert_eq!(empty_snap.thermals.status, Status::Unavailable);
    assert!(empty_snap.thermals.sensors.is_empty());
    assert_eq!(
        empty_snap.thermals.issue.unwrap().code,
        IssueCode::SourceMissing
    );

    // Add real symlinked coretemp (Package id 0 + per-core + symlinked leaf attack), 2 NVMe drives, and bidi chip.
    let cpu_real = devices_root.join("coretemp.0");
    fs::create_dir_all(&cpu_real).unwrap();
    fs::write(cpu_real.join("name"), "coretemp\n").unwrap();
    fs::write(cpu_real.join("temp1_label"), "Package id 0\n").unwrap();
    fs::write(cpu_real.join("temp1_input"), "45000\n").unwrap();
    fs::write(cpu_real.join("temp1_crit"), "100000\n").unwrap();
    fs::write(cpu_real.join("temp2_label"), "Core 0\n").unwrap();
    fs::write(cpu_real.join("temp2_input"), "39000\n").unwrap();
    let secret_target = dir.path().join("outside-temp");
    fs::write(&secret_target, "99000\n").unwrap();
    symlink(&secret_target, cpu_real.join("temp3_input")).unwrap();
    symlink(&cpu_real, hwmon_class.join("hwmon9")).unwrap();

    for (idx, milli) in [(3, "39850\n"), (4, "33850\n")] {
        let nvme_real = devices_root.join(format!("nvme{idx}"));
        fs::create_dir_all(&nvme_real).unwrap();
        fs::write(nvme_real.join("name"), "nvme\n").unwrap();
        fs::write(nvme_real.join("temp1_label"), "Composite\n").unwrap();
        fs::write(nvme_real.join("temp1_input"), milli).unwrap();
        fs::write(nvme_real.join("temp2_label"), "Sensor 2\n").unwrap();
        fs::write(nvme_real.join("temp2_input"), "64850\n").unwrap();
        symlink(&nvme_real, hwmon_class.join(format!("hwmon{idx}"))).unwrap();
    }

    let custom_real = devices_root.join("custom");
    fs::create_dir_all(&custom_real).unwrap();
    fs::write(custom_real.join("name"), "board\u{202e}sensor\n").unwrap();
    fs::write(custom_real.join("temp1_input"), "31250\n").unwrap();
    symlink(&custom_real, hwmon_class.join("hwmon12")).unwrap();

    // Chip whose `name` file is a symlink must be rejected by leaf O_NOFOLLOW.
    let tampered_real = devices_root.join("tampered");
    fs::create_dir_all(&tampered_real).unwrap();
    symlink(&secret_target, tampered_real.join("name")).unwrap();
    fs::write(tampered_real.join("temp1_input"), "50000\n").unwrap();
    symlink(&tampered_real, hwmon_class.join("hwmon15")).unwrap();

    let populated = sampler.record(source.read(), Instant::now(), String::new());
    assert_eq!(populated.thermals.status, Status::Ready);
    assert_eq!(populated.thermals.issue, None);
    let labels: Vec<&str> = populated
        .thermals
        .sensors
        .iter()
        .map(|s| s.label.as_str())
        .collect();
    assert_eq!(
        labels,
        vec!["CPU", "NVMe 1", "NVMe 2", "board\\u{202e}sensor"]
    );
    assert_eq!(populated.thermals.sensors[0].celsius, 45.0);
    assert_eq!(populated.thermals.sensors[0].critical_celsius, Some(100.0));
    assert_eq!(populated.thermals.sensors[1].celsius, 39.85);
    assert_eq!(populated.thermals.sensors[2].celsius, 33.85);
    assert_eq!(populated.thermals.sensors[3].celsius, 31.25);
    assert_eq!(
        super::sysfs::sanitize_label("slot\\1\x07\u{202e}sensor"),
        "slot\\1\\u{202e}sensor"
    );
}

#[test]
#[ignore = "Run explicitly as a regular user on the reference machine to sample live host telemetry cost."]
fn reference_machine_system_snapshot_cost() {
    let source = Procfs::default();
    let mut sampler = SamplingState::default();
    let mut walls = Vec::with_capacity(25);
    let mut cpus = Vec::with_capacity(25);
    let mut last_snapshot = None;

    for idx in 0..25 {
        let wall = Instant::now();
        let cpu0 = thread_cpu_duration();
        let raw = source.read();
        let now = Instant::now();
        let snap = sampler.record(raw, now, format!("2026-11-25T00:00:{idx:02}Z"));
        let cpu_ms = (thread_cpu_duration() - cpu0).as_secs_f64() * 1_000.0;
        let wall_ms = wall.elapsed().as_secs_f64() * 1_000.0;
        walls.push(wall_ms);
        cpus.push(cpu_ms);
        last_snapshot = Some(snap);
        std::thread::sleep(Duration::from_millis(25));
    }

    walls.sort_by(f64::total_cmp);
    cpus.sort_by(f64::total_cmp);
    let snap = last_snapshot.unwrap();
    println!(
        "SYSTEM_COST {}",
        serde_json::json!({
            "wall_median_ms": walls[12],
            "wall_p95_ms": walls[23],
            "wall_max_ms": walls[24],
            "cpu_median_ms": cpus[12],
            "cpu_p95_ms": cpus[23],
            "cpu_max_ms": cpus[24],
            "snapshot": snap,
        })
    );
}

#[test]
#[ignore = "Run explicitly as a regular user on the reference machine to sample live host process telemetry cost."]
fn reference_machine_process_snapshot_cost() {
    let proc_root = Path::new("/proc");
    let mut baseline = processes::BaselineState::default();
    let mut cpus = Vec::with_capacity(25);
    let mut process_count = 0usize;
    let mut json_bytes = 0usize;

    for idx in 0..25 {
        let cpu0 = thread_cpu_duration();
        let host = processes::HostConstants::detect(proc_root).unwrap();
        let raw = processes::scan_proc_root(
            proc_root,
            host,
            Instant::now() + processes::PROCESS_SCAN_TIMEOUT,
            &|| false,
            None,
        )
        .unwrap();
        let snap =
            baseline.record_inventory(raw, Instant::now(), format!("2026-12-05T00:00:{idx:02}Z"));
        let bytes = serde_json::to_vec(&snap).unwrap().len();
        let cpu_ms = (thread_cpu_duration() - cpu0).as_secs_f64() * 1_000.0;
        assert_eq!(snap.status, Status::Ready);
        process_count = snap.processes.as_ref().map_or(0, |rows| rows.len());
        json_bytes = bytes;
        cpus.push(cpu_ms);
        std::thread::sleep(Duration::from_millis(25));
    }

    let metrics = Metrics::default();
    metrics.select_processes(true);
    let base = Instant::now();
    let mut walls = Vec::with_capacity(25);
    let mut observed_process_count = 0usize;
    let mut observed_json_bytes = 0usize;

    async_runtime::block_on(async {
        for idx in 0..25 {
            let wall = Instant::now();
            let snap = metrics
                .observed_snapshot(base + Duration::from_secs((idx as u64) * 2))
                .await
                .unwrap();
            let wall_ms = wall.elapsed().as_secs_f64() * 1_000.0;
            let proc_snap = snap
                .processes
                .as_ref()
                .expect("processes should be present when selected");
            assert_eq!(proc_snap.status, Status::Ready);
            assert_ne!(snap.memory.status, Status::Unavailable);
            observed_process_count = proc_snap.processes.as_ref().map_or(0, |rows| rows.len());
            observed_json_bytes = serde_json::to_vec(&snap).unwrap().len();
            walls.push(wall_ms);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    cpus.sort_by(f64::total_cmp);
    walls.sort_by(f64::total_cmp);
    println!(
        "PROCESS_COST {}",
        serde_json::json!({
            "cpu_median_ms": cpus[12],
            "cpu_p95_ms": cpus[23],
            "cpu_max_ms": cpus[24],
            "process_count": process_count,
            "json_bytes": json_bytes,
            "wall_median_ms": walls[12],
            "wall_p95_ms": walls[23],
            "wall_max_ms": walls[24],
            "observed_process_count": observed_process_count,
            "observed_json_bytes": observed_json_bytes,
        })
    );
    assert!(
        walls[24] < 500.0,
        "expected observed_snapshot wall_max_ms < 500.0, got {:.3}",
        walls[24]
    );
}

fn thread_cpu_duration() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` writes only to the stack-local `timespec`.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
        0
    );
    Duration::new(
        time.tv_sec.try_into().unwrap(),
        time.tv_nsec.try_into().unwrap(),
    )
}

#[test]
fn repro_f03_hung_storage_probe_must_not_lock_metrics_state_or_halt_cpu_ram_updates() {
    struct HangingStorageProbe {
        calls: Arc<AtomicUsize>,
        entered_tx: std::sync::mpsc::SyncSender<()>,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl StorageProbe for HangingStorageProbe {
        fn home_dir(&self) -> Option<PathBuf> {
            None
        }

        fn probe_mount(&self, _path: &Path) -> Result<ProbedTarget, IssueCode> {
            let call_num = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.entered_tx.try_send(());
            let (lock, cvar) = &*self.release;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (guard, _) = cvar
                .wait_timeout_while(guard, Duration::from_secs(5), |released| !*released)
                .unwrap_or_else(|e| e.into_inner());
            if *guard && call_num > 1 {
                return Ok(ProbedTarget {
                    pool: PoolIdentity::Device(42),
                    filesystem: "ext4".into(),
                    total_bytes: 250_000_000_000,
                    used_bytes: 100_000_000_000,
                    available_bytes: 150_000_000_000,
                });
            }
            Err(IssueCode::ReadFailed)
        }
    }

    struct ReleaseOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let (lock, cvar) = &*self.0;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
    }

    async_runtime::block_on(async {
        let dir = Arc::new(fixture());
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let _release_guard = ReleaseOnDrop(Arc::clone(&release));
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(4);
        let probe: Arc<dyn StorageProbe> = Arc::new(HangingStorageProbe {
            calls: Arc::clone(&calls),
            entered_tx,
            release: Arc::clone(&release),
        });
        let metrics = Metrics::default();

        let t0 = Instant::now();
        let first_task = async_runtime::spawn({
            let metrics = metrics.clone();
            let dir = Arc::clone(&dir);
            let probe = Arc::clone(&probe);
            async move {
                metrics
                    .snapshot_procfs(t0, Procfs::fixture(dir.path()).with_storage(probe))
                    .await
            }
        });

        // Wait deterministically until the blocking worker enters `probe_mount`.
        async_runtime::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("storage probe should be entered")
        })
        .await
        .unwrap();

        let locked_during_blocking_io = metrics.state.try_lock().is_err();
        let first_result = first_task.await.unwrap();
        let locked_after_first_call = metrics.state.try_lock().is_err();

        // Advance CPU counters for snapshot #2 past COALESCE_FOR while storage remains hung.
        fs::write(dir.path().join("stat"), SECOND).unwrap();
        let second_started = Instant::now();
        let second_result = metrics
            .snapshot_procfs(
                t0 + Duration::from_secs(2),
                Procfs::fixture(dir.path()).with_storage(Arc::clone(&probe)),
            )
            .await;
        let second_elapsed = second_started.elapsed();

        assert!(
            !locked_during_blocking_io
                && !locked_after_first_call
                && first_result.is_ok()
                && second_result.is_ok(),
            "F-03 reproduced: hung storage probe wedged Metrics::state and halted CPU/RAM updates: \
             locked_during_blocking_io={locked_during_blocking_io}, \
             locked_after_first_call={locked_after_first_call}, \
             first_result={:?}, second_result={:?}",
            first_result.as_ref().map(|_| "Ok(SystemSnapshot)"),
            second_result.as_ref().map(|_| "Ok(SystemSnapshot)"),
        );

        let first = first_result.unwrap();
        assert_eq!(first.cpu.status, Status::Initializing);
        assert_eq!(first.memory.status, Status::Ready);
        assert_eq!(first.storage.status, Status::Unavailable);
        assert_eq!(
            first.storage.issue,
            Some(DataIssue::new(Source::Storage, IssueCode::ReadFailed))
        );

        // While the first worker holds the 1-permit storage semaphore, snapshot #2 spawns 0
        // additional storage threads and returns live CPU & RAM promptly.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(second_elapsed < STORAGE_PROBE_TIMEOUT);
        let second = second_result.unwrap();
        assert_eq!(second.cpu.status, Status::Ready);
        assert_eq!(second.cpu.usage_percent, Some(30.0));
        assert_eq!(second.memory.status, Status::Ready);
        assert_eq!(second.storage.status, Status::Unavailable);
        assert_eq!(
            second.storage.issue,
            Some(DataIssue::new(Source::Storage, IssueCode::ReadFailed))
        );

        // Release the wedged storage worker and verify automatic storage recovery on the next poll.
        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while metrics.storage_gate.available_permits() == 0 {
            assert!(
                Instant::now() < wait_deadline,
                "storage_gate permit was not released"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let recovered = metrics
            .snapshot_procfs(
                t0 + Duration::from_secs(4),
                Procfs::fixture(dir.path()).with_storage(probe),
            )
            .await
            .unwrap();
        assert_eq!(recovered.storage.status, Status::Ready);
        assert_eq!(recovered.storage.mounts.len(), 1);
        assert_eq!(recovered.storage.mounts[0].filesystem, "ext4");
        assert_eq!(recovered.storage.issue, None);
    });
}

#[test]
fn hung_thermal_probe_isolates_thermals_without_halting_cpu_ram_or_spawning_extra_workers() {
    struct HangingThermalProbe {
        calls: Arc<AtomicUsize>,
        entered_tx: std::sync::mpsc::SyncSender<()>,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl ThermalProbe for HangingThermalProbe {
        fn read_thermals(&self) -> Thermals {
            let call_num = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.entered_tx.try_send(());
            let (lock, cvar) = &*self.release;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (guard, _) = cvar
                .wait_timeout_while(guard, Duration::from_secs(5), |released| !*released)
                .unwrap_or_else(|e| e.into_inner());
            if *guard && call_num > 1 {
                return Thermals {
                    status: Status::Ready,
                    sensors: vec![ThermalSensor {
                        id: "hwmon0:temp1".into(),
                        label: "CPU".into(),
                        celsius: 48.5,
                        critical_celsius: Some(100.0),
                    }],
                    issue: None,
                };
            }
            Thermals::unavailable(IssueCode::ReadFailed)
        }
    }

    struct ReleaseOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let (lock, cvar) = &*self.0;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
    }

    async_runtime::block_on(async {
        let dir = Arc::new(fixture());
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let _release_guard = ReleaseOnDrop(Arc::clone(&release));
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(4);
        let probe: Arc<dyn ThermalProbe> = Arc::new(HangingThermalProbe {
            calls: Arc::clone(&calls),
            entered_tx,
            release: Arc::clone(&release),
        });
        let metrics = Metrics::default();

        let t0 = Instant::now();
        let first_task = async_runtime::spawn({
            let metrics = metrics.clone();
            let dir = Arc::clone(&dir);
            let probe = Arc::clone(&probe);
            async move {
                metrics
                    .snapshot_procfs(t0, Procfs::fixture(dir.path()).with_thermals(probe))
                    .await
            }
        });

        async_runtime::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("thermal probe should be entered")
        })
        .await
        .unwrap();

        let first = first_task
            .await
            .unwrap()
            .expect("hung thermal probe must not time out get_system_snapshot");
        assert_eq!(first.cpu.status, Status::Initializing);
        assert_eq!(first.memory.status, Status::Ready);
        assert_eq!(first.thermals.status, Status::Unavailable);
        assert_eq!(
            first.thermals.issue,
            Some(DataIssue::new(Source::Thermals, IssueCode::ReadFailed))
        );

        fs::write(dir.path().join("stat"), SECOND).unwrap();
        let second_started = Instant::now();
        let second = metrics
            .snapshot_procfs(
                t0 + Duration::from_secs(2),
                Procfs::fixture(dir.path()).with_thermals(Arc::clone(&probe)),
            )
            .await
            .expect("second snapshot must succeed promptly while thermal worker is wedged");
        assert!(second_started.elapsed() < THERMALS_PROBE_TIMEOUT);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(second.cpu.status, Status::Ready);
        assert_eq!(second.cpu.usage_percent, Some(30.0));
        assert_eq!(second.memory.status, Status::Ready);
        assert_eq!(second.thermals.status, Status::Unavailable);

        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while metrics.thermals_gate.available_permits() == 0 {
            assert!(Instant::now() < wait_deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let recovered = metrics
            .snapshot_procfs(
                t0 + Duration::from_secs(4),
                Procfs::fixture(dir.path()).with_thermals(probe),
            )
            .await
            .unwrap();
        assert_eq!(recovered.thermals.status, Status::Ready);
        assert_eq!(recovered.thermals.sensors[0].celsius, 48.5);
    });
}

#[test]
fn mountinfo_preclassifies_remote_fuse_autofs_escapes_and_overmounts_before_open() {
    let dir = tempfile::tempdir().unwrap();
    let proc_root = dir.path().join("proc");
    let fs_root = dir.path().join("fs");
    fs::create_dir_all(proc_root.join("self")).unwrap();
    fs::create_dir_all(fs_root.join("homedir")).unwrap();
    fs::create_dir_all(fs_root.join("mnt/local_overmounted")).unwrap();

    // Note: `/home`, `/mnt/remote_*`, and `/home/My Drive\tTab\Dir` intentionally do NOT exist
    // under `fs_root`. If `probe_mount` touched VFS before checking `mountinfo`, `openat` would
    // fail with `SourceMissing` (`ENOENT`) rather than `UnsupportedFs`.
    let mut mountinfo = Vec::from(
        &b"1 0 0:1 / / rw - rootfs rootfs rw\n\
           25 1 0:38 /root / rw,relatime shared:1 - btrfs /dev/nvme0n1p3 rw,subvol=/root\n\
           31 25 0:55 net:[4026531840] /run/netns/dev rw - nsfs nsfs rw\n\
           32 25 0:56 / /dev/shm rw - tmpfs  rw,inode64\n\
           40 25 0:60 / /home rw,relatime shared:2 master:9 propagate_from:9 unbindable - autofs systemd-1 rw\n\
           41 25 0:61 / /mnt/local_overmounted rw - autofs systemd-1 rw\n\
           42 41 0:62 / /mnt/local_overmounted rw,relatime shared:3 - ext4 /dev/nvme0n1p4 rw\n\
           43 25 0:63 / /mnt/nfs_overmounted rw - autofs systemd-1 rw\n\
           44 43 0:64 / /mnt/nfs_overmounted rw - nfs4 server:/export rw\n\
           45 25 0:65 / /mnt/escaped\\040space\\011tab\\134slash rw - fuse.rclone remote:bucket rw\n"[..],
    );
    // Non-UTF-8 bytes in an unrelated `<mount_source>` must not break byte-level parsing.
    mountinfo.extend_from_slice(b"46 25 0:66 / /run/media/usb rw - vfat /dev/disk\xffraw rw\n");

    let denied_types = [
        "nfs",
        "nfs4",
        "cifs",
        "smb",
        "smb2",
        "smb3",
        "smbfs",
        "fuse",
        "fuse.sshfs",
        "fuse.portal",
        "fuseblk",
        "fuseblk.ntfs",
        "fusectl",
        "autofs",
        "ceph",
        "9p",
        "afs",
        "ncpfs",
        "coda",
        "glusterfs",
        "lustre",
        "sshfs",
        "rclone",
    ];
    for (idx, fstype) in denied_types.iter().enumerate() {
        let id = 100 + idx;
        mountinfo.extend_from_slice(
            format!("{id} 25 0:{id} / /mnt/denied_{idx} rw,relatime - {fstype} src rw\n")
                .as_bytes(),
        );
    }
    fs::write(proc_root.join("self/mountinfo"), &mountinfo).unwrap();

    let probe = LinuxStorageProbe::with_roots(proc_root, fs_root);

    // `/` `rootfs` overmounted by `/` `btrfs` -> allowed and probed cleanly.
    assert!(probe.probe_mount(Path::new("/")).is_ok());

    // Sibling `/homedir` must NOT match `/home`'s `autofs` entry (whole-component prefix match).
    assert!(probe.probe_mount(Path::new("/homedir")).is_ok());

    // `/mnt/local_overmounted`: `autofs` overmounted at same mountpoint by `ext4` -> allowed.
    assert!(
        probe
            .probe_mount(Path::new("/mnt/local_overmounted"))
            .is_ok()
    );

    // `/home` un-overmounted `autofs` and `/mnt/nfs_overmounted` (`autofs` -> `nfs4`) -> rejected before `open`.
    assert_eq!(
        probe.probe_mount(Path::new("/home/alice")),
        Err(IssueCode::UnsupportedFs)
    );
    assert_eq!(
        probe.probe_mount(Path::new("/mnt/nfs_overmounted/alice")),
        Err(IssueCode::UnsupportedFs)
    );

    // Octal-escaped mountpoint (`/mnt/escaped space\ttab\slash`) -> decoded and rejected before `open`.
    assert_eq!(
        probe.probe_mount(Path::new("/mnt/escaped space\ttab\\slash/project")),
        Err(IssueCode::UnsupportedFs)
    );

    // Every remote/FUSE/automount fstype family is rejected with `UnsupportedFs` before `open`.
    for (idx, fstype) in denied_types.iter().enumerate() {
        let target = PathBuf::from(format!("/mnt/denied_{idx}/sub"));
        assert_eq!(
            probe.probe_mount(&target),
            Err(IssueCode::UnsupportedFs),
            "expected UnsupportedFs for {fstype}",
        );
    }
}

#[test]
fn linux_storage_probe_resolves_symlinks_safely_and_fails_closed_on_bad_mountinfo() {
    let dir = tempfile::tempdir().unwrap();
    let proc_root = dir.path().join("proc");
    let fs_root = dir.path().join("fs");
    fs::create_dir_all(proc_root.join("self")).unwrap();
    fs::create_dir_all(fs_root.join("var/home/alice")).unwrap();
    fs::create_dir_all(fs_root.join("users")).unwrap();
    fs::create_dir_all(fs_root.join("mnt")).unwrap();
    fs::write(fs_root.join("var/home/not_a_dir"), "file").unwrap();

    // Fedora Atomic/Silverblue style `/home -> var/home`, plus absolute and relative `..` escapes
    // onto non-existent remote mounts `/mnt/nfs` and `/mnt/cifs`, plus a symlink loop.
    symlink("var/home", fs_root.join("home")).unwrap();
    symlink("/mnt/nfs/bob", fs_root.join("users/bob")).unwrap();
    symlink("../mnt/cifs/carol", fs_root.join("users/carol")).unwrap();
    symlink("loop_b", fs_root.join("users/loop_a")).unwrap();
    symlink("loop_a", fs_root.join("users/loop_b")).unwrap();

    fs::write(
        proc_root.join("self/mountinfo"),
        "10 1 0:38 / / rw,relatime shared:1 - btrfs /dev/nvme0n1p3 rw,subvol=/root\n\
         11 10 0:38 /var/home /var/home rw,relatime shared:1 - btrfs /dev/nvme0n1p3 rw,subvol=/home\n\
         12 10 0:70 / /mnt/nfs rw - nfs4 nas:/export/home rw\n\
         13 10 0:71 / /mnt/cifs rw - cifs //nas/share rw\n",
    )
    .unwrap();

    let probe = LinuxStorageProbe::with_roots(proc_root.clone(), fs_root.clone());

    // `/home/alice` follows `/home -> var/home` onto local Btrfs and succeeds.
    assert!(probe.probe_mount(Path::new("/home/alice")).is_ok());

    // Absolute and `..` symlinks into `/mnt/nfs` and `/mnt/cifs` are caught via `mountinfo`
    // BEFORE `openat` touches `/mnt/nfs` or `/mnt/cifs` (which do not exist on disk).
    assert_eq!(
        probe.probe_mount(Path::new("/users/bob")),
        Err(IssueCode::UnsupportedFs)
    );
    assert_eq!(
        probe.probe_mount(Path::new("/users/carol")),
        Err(IssueCode::UnsupportedFs)
    );

    // Symlink loop and non-directory targets fail cleanly.
    assert_eq!(
        probe.probe_mount(Path::new("/users/loop_a")),
        Err(IssueCode::ReadFailed)
    );
    assert_eq!(
        probe.probe_mount(Path::new("/home/not_a_dir")),
        Err(IssueCode::SourceMissing)
    );

    // Fail-closed `mountinfo` errors: malformed lines, missing `/`, oversized, and missing file.
    for malformed in [
        "",
        "10 1 0:38 / / rw,relatime shared:1 btrfs /dev/nvme0n1p3 rw\n",
        "10 1 0:38 / /\\04 rw - ext4 /dev/sda1 rw\n",
        "10 1 0:38 / /\\000bad rw - ext4 /dev/sda1 rw\n",
        "11 10 0:38 / /home rw - ext4 /dev/sda2 rw\n",
    ] {
        fs::write(proc_root.join("self/mountinfo"), malformed).unwrap();
        assert_eq!(
            probe.probe_mount(Path::new("/")),
            Err(IssueCode::MalformedData)
        );
    }

    fs::write(proc_root.join("self/mountinfo"), vec![b'a'; 257 * 1_024]).unwrap();
    assert_eq!(
        probe.probe_mount(Path::new("/")),
        Err(IssueCode::LimitReached)
    );

    fs::remove_file(proc_root.join("self/mountinfo")).unwrap();
    assert_eq!(
        probe.probe_mount(Path::new("/")),
        Err(IssueCode::SourceMissing)
    );
}

#[test]
fn timed_out_leader_and_mid_flight_unmap_never_wedge_in_flight_or_corrupt_baselines() {
    async_runtime::block_on(async {
        let dir = Arc::new(fixture());
        let metrics = Metrics::default();

        // 1. A leader that times out drops its stack `watch::Sender`; the next call must not hang.
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let t0 = Instant::now();
        let timed_out = metrics
            .snapshot_with(t0, {
                let release = Arc::clone(&release);
                move || {
                    let (lock, cvar) = &*release;
                    let guard = lock.lock().unwrap();
                    let _ = cvar
                        .wait_timeout_while(guard, Duration::from_secs(5), |done| !*done)
                        .unwrap();
                    unreachable_or_dummy_sample(&fixture())
                }
            })
            .await;
        assert!(matches!(timed_out, Err(SampleError::Timeout)));
        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }

        let after_timeout = metrics
            .snapshot_procfs(t0 + Duration::from_secs(2), Procfs::fixture(dir.path()))
            .await
            .unwrap();
        assert_eq!(after_timeout.cpu.status, Status::Initializing);
        assert_eq!(after_timeout.memory.status, Status::Ready);

        // 2. Unmapping + remapping while a sample is mid-flight discards the stale sample cleanly.
        let (entered_tx, mut entered_rx) = async_runtime::channel(1);
        let gate = Arc::new(Barrier::new(2));
        let mid_flight = async_runtime::spawn({
            let metrics = metrics.clone();
            let dir = Arc::clone(&dir);
            let gate = Arc::clone(&gate);
            async move {
                metrics
                    .snapshot_with(Instant::now() + Duration::from_secs(4), move || {
                        entered_tx.blocking_send(()).unwrap();
                        gate.wait();
                        Procfs::fixture(dir.path()).read()
                    })
                    .await
            }
        });
        entered_rx.recv().await.unwrap();
        metrics.mark_unmapped();
        metrics.mark_mapped();
        gate.wait();
        assert!(matches!(
            mid_flight.await.unwrap(),
            Err(SampleError::Paused)
        ));

        fs::write(dir.path().join("stat"), SECOND).unwrap();
        let fresh_after_remap = metrics
            .snapshot_procfs(
                Instant::now() + Duration::from_secs(6),
                Procfs::fixture(dir.path()),
            )
            .await
            .unwrap();
        assert_eq!(fresh_after_remap.cpu.status, Status::Initializing);
    });

    fn unreachable_or_dummy_sample(dir: &tempfile::TempDir) -> ProcfsSample {
        Procfs::fixture(dir.path()).read()
    }
}

#[test]
fn repro_f11_disjoint_and_unbaselined_devices_return_initializing_not_fake_zero_ready() {
    let dir = fixture();
    let sys_block = dir.path().join("sys/block");
    let sys_net = dir.path().join("sys/class/net");
    fs::create_dir_all(&sys_block).unwrap();
    fs::create_dir_all(dir.path().join("net")).unwrap();

    // t0: disk has `sda`, network has active tunnel `tun0`.
    fs::create_dir_all(sys_block.join("sda/slaves")).unwrap();
    fs::create_dir_all(sys_net.join("tun0")).unwrap();
    fs::write(sys_net.join("tun0/flags"), "0x1091\n").unwrap();
    fs::write(sys_net.join("tun0/operstate"), "up\n").unwrap();
    fs::write(
        dir.path().join("diskstats"),
        "   8 0 sda 100 0 1000 50 200 0 2000 80 0 40 130\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("net/dev"),
        "Inter-|\n face |\n    lo: 1000 1 0 0 0 0 0 0 1000 1 0 0 0 0 0 0\n  tun0: 4000 5 0 0 0 0 0 0 2000 5 0 0 0 0 0 0\n",
    )
    .unwrap();

    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let t0 = Instant::now();

    let s0 = sampler.record(source.read(), t0, String::new());
    assert_eq!(s0.disk_io.status, Status::Initializing);
    assert_eq!(s0.network.status, Status::Initializing);
    assert_eq!(s0.network.interface_count, Some(1));

    // t1 (+2s): disk swaps `sda` -> `nvme0n1` (matched == 0); network transitions `tun0` -> `enp0s20f0u1` (matched == 0).
    fs::remove_dir_all(sys_block.join("sda")).unwrap();
    fs::create_dir_all(sys_block.join("nvme0n1/slaves")).unwrap();
    fs::write(
        dir.path().join("diskstats"),
        " 259 0 nvme0n1 500 0 5000 50 800 0 8000 80 0 40 130\n",
    )
    .unwrap();
    fs::remove_dir_all(sys_net.join("tun0")).unwrap();
    fs::create_dir_all(sys_net.join("enp0s20f0u1/device")).unwrap();
    fs::write(sys_net.join("enp0s20f0u1/flags"), "0x1003\n").unwrap();
    fs::write(sys_net.join("enp0s20f0u1/operstate"), "up\n").unwrap();
    fs::write(
        dir.path().join("net/dev"),
        "Inter-|\n face |\n    lo: 1000 1 0 0 0 0 0 0 1000 1 0 0 0 0 0 0\nenp0s20f0u1: 50000 10 0 0 0 0 0 0 20000 10 0 0 0 0 0 0\n",
    )
    .unwrap();

    let s1 = sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());

    // t2 (+4s): `nvme0n1` stays idle while hot-plugging `sdb`; `enp0s20f0u1` advances and reports Ready.
    fs::create_dir_all(sys_block.join("sdb/slaves")).unwrap();
    fs::write(
        dir.path().join("diskstats"),
        " 259 0 nvme0n1 500 0 5000 50 800 0 8000 80 0 40 130\n   8 16 sdb 900 0 9000 50 900 0 9000 80 0 40 130\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("net/dev"),
        "Inter-|\n face |\n    lo: 1000 1 0 0 0 0 0 0 1000 1 0 0 0 0 0 0\nenp0s20f0u1: 60000 20 0 0 0 0 0 0 24000 20 0 0 0 0 0 0\n",
    )
    .unwrap();
    let s2 = sampler.record(source.read(), t0 + Duration::from_secs(4), String::new());

    // t3 (+6s): network swaps `enp0s20f0u1` -> `wlp0s20f3` (matched == 0); both disks now have baselines.
    fs::remove_dir_all(sys_net.join("enp0s20f0u1")).unwrap();
    fs::create_dir_all(sys_net.join("wlp0s20f3/device")).unwrap();
    fs::write(sys_net.join("wlp0s20f3/flags"), "0x1003\n").unwrap();
    fs::write(sys_net.join("wlp0s20f3/operstate"), "up\n").unwrap();
    fs::write(
        dir.path().join("net/dev"),
        "Inter-|\n face |\n    lo: 1000 1 0 0 0 0 0 0 1000 1 0 0 0 0 0 0\nwlp0s20f3: 80000 30 0 0 0 0 0 0 30000 30 0 0 0 0 0 0\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("diskstats"),
        " 259 0 nvme0n1 500 0 5100 50 800 0 8000 80 0 40 130\n   8 16 sdb 900 0 9300 50 900 0 9200 80 0 40 130\n",
    )
    .unwrap();
    let s3 = sampler.record(source.read(), t0 + Duration::from_secs(6), String::new());

    // t4 (+8s): unplugging `sdb` leaves `nvme0n1` (subset, matched == current.len() == 1) -> stays Ready immediately.
    fs::remove_dir_all(sys_block.join("sdb")).unwrap();
    fs::write(
        dir.path().join("diskstats"),
        " 259 0 nvme0n1 500 0 5200 50 800 0 8000 80 0 40 130\n",
    )
    .unwrap();
    let s4 = sampler.record(source.read(), t0 + Duration::from_secs(8), String::new());

    assert_eq!(
        (
            (s1.disk_io.status, s1.disk_io.read_bytes_per_sec),
            (s1.network.status, s1.network.rx_bytes_per_sec),
            (s2.disk_io.status, s2.disk_io.read_bytes_per_sec),
            (s2.network.status, s2.network.rx_bytes_per_sec),
            (s3.disk_io.status, s3.disk_io.read_bytes_per_sec),
            (s3.network.status, s3.network.rx_bytes_per_sec),
            (s4.disk_io.status, s4.disk_io.read_bytes_per_sec),
        ),
        (
            (Status::Initializing, None),
            (Status::Initializing, None),
            (Status::Initializing, None),
            (Status::Ready, Some(5_000)),
            (Status::Ready, Some(102_400)),
            (Status::Initializing, None),
            (Status::Ready, Some(25_600)),
        ),
    );
}

#[test]
fn repro_f12_network_filters_down_nics_uses_active_tunnels_propagates_sysfs_denial_and_never_fakes_zero_ready()
 {
    use std::os::unix::fs::PermissionsExt;

    let dir = fixture();
    let sys_net = dir.path().join("sys/class/net");
    fs::create_dir_all(dir.path().join("net")).unwrap();

    // Physical Ethernet `enp8s0` has IFF_UP (0x1003) but cable unplugged (`operstate = down`).
    // Physical Wi-Fi `wlp0s20f3` is connected (`flags = 0x1003`, `operstate = up`).
    // WireGuard tunnel `wg0` is active (`flags = 0x91`, `operstate = unknown`, no `device` dir).
    fs::create_dir_all(sys_net.join("enp8s0/device")).unwrap();
    fs::write(sys_net.join("enp8s0/flags"), "0x1003\n").unwrap();
    fs::write(sys_net.join("enp8s0/operstate"), "down\n").unwrap();

    fs::create_dir_all(sys_net.join("wlp0s20f3/device")).unwrap();
    fs::write(sys_net.join("wlp0s20f3/flags"), "0x1003\n").unwrap();
    fs::write(sys_net.join("wlp0s20f3/operstate"), "up\n").unwrap();

    fs::create_dir_all(sys_net.join("wg0")).unwrap();
    fs::write(sys_net.join("wg0/flags"), "0x91\n").unwrap();
    fs::write(sys_net.join("wg0/operstate"), "unknown\n").unwrap();

    let write_netdev = |enp_rx: u64, wlp_rx: u64, wg_rx: u64| {
        fs::write(
            dir.path().join("net/dev"),
            format!(
                "Inter-|\n face |\n    lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0\n\
                 enp8s0: {enp_rx} 1 0 0 0 0 0 0 0 1 0 0 0 0 0 0\n\
                 wlp0s20f3: {wlp_rx} 10 0 0 0 0 0 0 2000 10 0 0 0 0 0 0\n\
                 wg0: {wg_rx} 10 0 0 0 0 0 0 1000 10 0 0 0 0 0 0\n"
            ),
        )
        .unwrap();
    };

    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let t0 = Instant::now();

    // 1. Unplugged `enp8s0` must NOT be counted as an active interface alongside `wlp0s20f3`.
    write_netdev(500, 10_000, 8_000);
    let first_up = sampler.record(source.read(), t0, String::new());
    let unplugged_excluded_count = first_up.network.interface_count;

    // 2. When Wi-Fi goes DOWN (`flags = 0x1002`, `operstate = down`), active `wg0` tunnel must be measured
    // instead of reporting Ready 0 B/s from DOWN physical NICs.
    fs::write(sys_net.join("wlp0s20f3/flags"), "0x1002\n").unwrap();
    fs::write(sys_net.join("wlp0s20f3/operstate"), "down\n").unwrap();
    let mut tunnel_sampler = SamplingState::default();
    write_netdev(500, 10_000, 10_000);
    let _ = tunnel_sampler.record(source.read(), t0, String::new());
    write_netdev(500, 10_000, 18_000);
    let tunnel_ready =
        tunnel_sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());

    // 3. Airplane mode (all non-loopback interfaces DOWN: `wg0` also DOWN `flags = 0x90`, `operstate = down`)
    // must report Unavailable(SourceMissing) with `None` rates, NEVER Ready 0 B/s.
    fs::write(sys_net.join("wg0/flags"), "0x90\n").unwrap();
    fs::write(sys_net.join("wg0/operstate"), "down\n").unwrap();
    let mut airplane_sampler = SamplingState::default();
    let _ = airplane_sampler.record(source.read(), t0, String::new());
    let airplane_second =
        airplane_sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());

    // 4. PermissionDenied on `/sys/class/net` must return Unavailable(PermissionDenied), never double-count.
    fs::write(sys_net.join("wlp0s20f3/flags"), "0x1003\n").unwrap();
    fs::write(sys_net.join("wlp0s20f3/operstate"), "up\n").unwrap();
    fs::write(sys_net.join("wg0/flags"), "0x91\n").unwrap();
    fs::write(sys_net.join("wg0/operstate"), "unknown\n").unwrap();
    fs::set_permissions(&sys_net, fs::Permissions::from_mode(0o000)).unwrap();
    let denied_sample = source.read();
    fs::set_permissions(&sys_net, fs::Permissions::from_mode(0o755)).unwrap();
    let denied_snap = sampler.record(denied_sample, t0 + Duration::from_secs(4), String::new());

    assert_eq!(
        (
            unplugged_excluded_count,
            (
                tunnel_ready.network.status,
                tunnel_ready.network.rx_bytes_per_sec,
                tunnel_ready.network.interface_count
            ),
            (
                airplane_second.network.status,
                airplane_second.network.rx_bytes_per_sec,
                airplane_second.network.issue.map(|i| i.code),
            ),
            (
                denied_snap.network.status,
                denied_snap.network.issue.map(|i| i.code),
            ),
        ),
        (
            Some(1),
            (Status::Ready, Some(4_000), Some(1)),
            (Status::Unavailable, None, Some(IssueCode::SourceMissing)),
            (Status::Unavailable, Some(IssueCode::PermissionDenied)),
        ),
    );
}

#[test]
fn transient_disappearing_veth_and_netdev_mid_scan_preserve_active_network_baseline() {
    let dir = fixture();
    let sys_net = dir.path().join("sys/class/net");
    fs::create_dir_all(dir.path().join("net")).unwrap();

    fs::create_dir_all(sys_net.join("wlp0s20f3/device")).unwrap();
    fs::write(sys_net.join("wlp0s20f3/flags"), "0x1003\n").unwrap();
    fs::write(sys_net.join("wlp0s20f3/operstate"), "up\n").unwrap();

    fs::write(
        dir.path().join("net/dev"),
        "Inter-|\n face |\n    lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0\n\
         wlp0s20f3: 10000 10 0 0 0 0 0 0 4000 10 0 0 0 0 0 0\n",
    )
    .unwrap();

    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let t0 = Instant::now();

    let s0 = sampler.record(source.read(), t0, String::new());
    assert_eq!(s0.network.status, Status::Initializing);

    fs::write(
        dir.path().join("net/dev"),
        "Inter-|\n face |\n    lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0\n\
         wlp0s20f3: 14000 20 0 0 0 0 0 0 6000 20 0 0 0 0 0 0\n",
    )
    .unwrap();
    let s1 = sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());
    assert_eq!(s1.network.status, Status::Ready);
    assert_eq!(s1.network.rx_bytes_per_sec, Some(2_000));
    assert_eq!(s1.network.tx_bytes_per_sec, Some(1_000));

    // Simulate transient container `veth*`/`docker*` and a vanishing non-prefix `tun_ephemeral`
    // listed in `/proc/net/dev` whose sysfs leaf attributes (`flags` / `operstate`) disappear (`ENOENT`)
    // mid-scan after `openat(sys_net_fd, name)` succeeds. `read_network` must NOT abort or wipe `net_baseline`.
    fs::create_dir_all(sys_net.join("veth_ephemeral")).unwrap();
    fs::create_dir_all(sys_net.join("docker0")).unwrap();
    fs::write(sys_net.join("docker0/flags"), "0x1003\n").unwrap();
    // `docker0/operstate` intentionally absent (`ENOENT`).
    fs::create_dir_all(sys_net.join("tun_ephemeral")).unwrap();
    fs::write(sys_net.join("tun_ephemeral/flags"), "0x1091\n").unwrap();
    // `tun_ephemeral/operstate` intentionally absent (`ENOENT`), and `tun_vanish_flags` lacks `flags`.
    fs::create_dir_all(sys_net.join("tun_vanish_flags")).unwrap();

    fs::write(
        dir.path().join("net/dev"),
        "Inter-|\n face |\n    lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0\n\
         veth_ephemeral: 99999 5 0 0 0 0 0 0 99999 5 0 0 0 0 0 0\n\
         docker0: 88888 5 0 0 0 0 0 0 88888 5 0 0 0 0 0 0\n\
         tun_ephemeral: 77777 5 0 0 0 0 0 0 77777 5 0 0 0 0 0 0\n\
         tun_vanish_flags: 66666 5 0 0 0 0 0 0 66666 5 0 0 0 0 0 0\n\
         wlp0s20f3: 22000 30 0 0 0 0 0 0 10000 30 0 0 0 0 0 0\n",
    )
    .unwrap();

    let s2 = sampler.record(source.read(), t0 + Duration::from_secs(4), String::new());
    assert_eq!(s2.network.status, Status::Ready);
    assert_eq!(s2.network.interface_count, Some(1));
    assert_eq!(s2.network.rx_bytes_per_sec, Some(4_000));
    assert_eq!(s2.network.tx_bytes_per_sec, Some(2_000));
    assert_eq!(s2.network.total_rx_bytes, Some(22_000));
    assert_eq!(s2.network.total_tx_bytes, Some(10_000));
    assert_eq!(s2.network.issue, None);
}

#[test]
fn hwmon_chip_with_over_64_unsorted_inputs_sorts_before_truncating_and_preserves_temp1() {
    let dir = fixture();
    let hwmon_class = dir.path().join("sys/class/hwmon");
    let devices_root = dir.path().join("sys/devices");
    fs::create_dir_all(&hwmon_class).unwrap();

    // Create two >64-sensor chips in opposite creation orders (`76 -> 1` and `1 -> 76`) so regardless of
    // whether the host filesystem `readdir` returns entries in FIFO, LIFO, or hash-tree order, `temp1_input`
    // lands past position 64 in raw `readdir` order on at least one chip and MUST still be selected.
    let chip_reverse = devices_root.join("coretemp_rev");
    fs::create_dir_all(&chip_reverse).unwrap();
    fs::write(chip_reverse.join("name"), "coretemp\n").unwrap();
    for idx in (2..=76).rev() {
        fs::write(chip_reverse.join(format!("temp{idx}_input")), "63000\n").unwrap();
        fs::write(
            chip_reverse.join(format!("temp{idx}_label")),
            format!("Core {idx}\n"),
        )
        .unwrap();
    }
    fs::write(chip_reverse.join("temp1_input"), "47500\n").unwrap();
    fs::write(chip_reverse.join("temp1_label"), "Package id 0\n").unwrap();
    symlink(&chip_reverse, hwmon_class.join("hwmon0")).unwrap();

    let chip_forward = devices_root.join("k10temp_fwd");
    fs::create_dir_all(&chip_forward).unwrap();
    fs::write(chip_forward.join("name"), "k10temp\n").unwrap();
    // Omit `temp1_label` on `chip_forward` so selection relies strictly on `temp_index == 1` priority
    // surviving `sort_unstable()` before `truncate(MAX_HWMON_INPUTS)`.
    fs::write(chip_forward.join("temp1_input"), "51250\n").unwrap();
    for idx in 2..=76 {
        fs::write(chip_forward.join(format!("temp{idx}_input")), "68000\n").unwrap();
    }
    symlink(&chip_forward, hwmon_class.join("hwmon1")).unwrap();

    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let snap = sampler.record(source.read(), Instant::now(), String::new());

    assert_eq!(snap.thermals.status, Status::Ready);
    assert_eq!(snap.thermals.sensors.len(), 2);
    assert_eq!(snap.thermals.sensors[0].id, "hwmon0:temp1");
    assert_eq!(snap.thermals.sensors[0].label, "CPU 1");
    assert_eq!(snap.thermals.sensors[0].celsius, 47.5);
    assert_eq!(snap.thermals.sensors[1].id, "hwmon1:temp1");
    assert_eq!(snap.thermals.sensors[1].label, "CPU 2");
    assert_eq!(snap.thermals.sensors[1].celsius, 51.25);
}

#[test]
fn u64_and_safe_integer_counter_wrap_and_reset_boundaries_recover_cleanly() {
    let dir = fixture();
    let sys_block = dir.path().join("sys/block");
    let sys_net = dir.path().join("sys/class/net");
    fs::create_dir_all(sys_block.join("nvme0n1/slaves")).unwrap();
    fs::create_dir_all(sys_net.join("eth0/device")).unwrap();
    fs::write(sys_net.join("eth0/flags"), "0x1003\n").unwrap();
    fs::write(sys_net.join("eth0/operstate"), "up\n").unwrap();
    fs::create_dir_all(dir.path().join("net")).unwrap();

    let write_sources =
        |cpu_user: u64, cpu_idle: u64, disk_rd_sec: u64, net_rx: u64, net_tx: u64| {
            fs::write(
                dir.path().join("stat"),
                format!("cpu  {cpu_user} 0 0 {cpu_idle} 0 0 0 0 0 0\ncpu0 1 0 0 1 0 0 0 0 0 0\n"),
            )
            .unwrap();
            fs::write(
                dir.path().join("diskstats"),
                format!(" 259 0 nvme0n1 10 0 {disk_rd_sec} 5 10 0 100 5 0 5 10\n"),
            )
            .unwrap();
            fs::write(
                dir.path().join("net/dev"),
                format!(
                    "Inter-|\n face |\n    lo: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
                     eth0: {net_rx} 10 0 0 0 0 0 0 {net_tx} 10 0 0 0 0 0 0\n"
                ),
            )
            .unwrap();
        };

    let source = Procfs::fixture(dir.path());
    let mut sampler = SamplingState::default();
    let t0 = Instant::now();
    let max_safe = procfs::MAX_SAFE_INTEGER;

    // 1. Baseline near `u64::MAX` for CPU & diskstats sectors, and near `MAX_SAFE_INTEGER` for network bytes.
    write_sources(
        u64::MAX - 100,
        u64::MAX - 100,
        u64::MAX - 200,
        max_safe - 20_000,
        u64::from(u32::MAX) - 1_000,
    );
    let s0 = sampler.record(source.read(), t0, String::new());
    assert_eq!(s0.cpu.status, Status::Initializing);
    assert_eq!(s0.disk_io.status, Status::Initializing);
    assert_eq!(s0.network.status, Status::Initializing);

    // 2. Advance right up to exact `u64::MAX` / `MAX_SAFE_INTEGER` (and across `u32::MAX` in 64-bit net TX).
    write_sources(
        u64::MAX - 40,
        u64::MAX - 60,
        u64::MAX,
        max_safe,
        u64::from(u32::MAX) + 3_000,
    );
    let s1 = sampler.record(source.read(), t0 + Duration::from_secs(2), String::new());
    assert_eq!(s1.cpu.status, Status::Ready);
    assert_eq!(s1.cpu.usage_percent, Some(60.0));
    assert_eq!(s1.disk_io.status, Status::Ready);
    assert_eq!(s1.disk_io.read_bytes_per_sec, Some(200 * 512 / 2));
    assert_eq!(s1.network.status, Status::Ready);
    assert_eq!(s1.network.rx_bytes_per_sec, Some(10_000));
    assert_eq!(s1.network.tx_bytes_per_sec, Some(2_000));
    assert_eq!(s1.network.total_rx_bytes, Some(max_safe));

    // 3. Wraparound past `u64::MAX` (or 32-bit driver wrap to small counter) -> `CountersReset` (never bogus delta),
    // while storing the post-wrap baseline so the very next tick recovers cleanly to `Ready`.
    write_sources(50, 50, 100, 1_000, 500);
    let s2 = sampler.record(source.read(), t0 + Duration::from_secs(4), String::new());
    assert_eq!(s2.cpu.status, Status::Unavailable);
    assert_eq!(s2.cpu.issue.unwrap().code, IssueCode::CountersReset);
    assert_eq!(s2.disk_io.status, Status::Unavailable);
    assert_eq!(s2.disk_io.issue.unwrap().code, IssueCode::CountersReset);
    assert_eq!(s2.network.status, Status::Unavailable);
    assert_eq!(s2.network.issue.unwrap().code, IssueCode::CountersReset);

    // 4. Next tick after wraparound recovers to `Ready` using the post-wrap baseline.
    write_sources(80, 120, 300, 9_000, 2_500);
    let s3 = sampler.record(source.read(), t0 + Duration::from_secs(6), String::new());
    assert_eq!(s3.cpu.status, Status::Ready);
    assert_eq!(s3.cpu.usage_percent, Some(30.0));
    assert_eq!(s3.disk_io.status, Status::Ready);
    assert_eq!(s3.disk_io.read_bytes_per_sec, Some(200 * 512 / 2));
    assert_eq!(s3.network.status, Status::Ready);
    assert_eq!(s3.network.rx_bytes_per_sec, Some(4_000));
    assert_eq!(s3.network.tx_bytes_per_sec, Some(1_000));

    // 5. Network byte total above `MAX_SAFE_INTEGER` is rejected as `MalformedData` rather than lossy JS float.
    write_sources(90, 130, 300, max_safe + 1, 2_500);
    let s4 = sampler.record(source.read(), t0 + Duration::from_secs(8), String::new());
    assert_eq!(s4.network.status, Status::Unavailable);
    assert_eq!(s4.network.issue.unwrap().code, IssueCode::MalformedData);
}

#[test]
fn hung_process_probe_degrades_only_processes_without_blocking_system_snapshot() {
    async_runtime::block_on(async {
        struct BlockedProcessProbe {
            gate: Arc<Barrier>,
            calls: Arc<AtomicUsize>,
        }
        impl processes::ProcessProbe for BlockedProcessProbe {
            fn scan(
                &self,
                _deadline: Instant,
                _cancelled: &dyn Fn() -> bool,
            ) -> Result<processes::RawProcessInventory, DataIssue> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.gate.wait();
                }
                Ok(processes::RawProcessInventory {
                    host: processes::HostConstants {
                        clk_tck: 100,
                        page_size: 4096,
                        logical_cores: 2,
                    },
                    samples: Vec::new(),
                    truncated: false,
                    issue: None,
                })
            }
        }

        let gate = Arc::new(Barrier::new(2));
        let calls = Arc::new(AtomicUsize::new(0));
        let metrics = Metrics::with_process_probe(Arc::new(BlockedProcessProbe {
            gate: Arc::clone(&gate),
            calls: Arc::clone(&calls),
        }));

        // Unselected process sampler omits `processes` completely.
        let baseline = metrics.observed_snapshot(Instant::now()).await.unwrap();
        assert!(baseline.processes.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        metrics.select_processes(true);
        let degraded = metrics.observed_snapshot(Instant::now()).await.unwrap();
        assert_ne!(degraded.memory.status, Status::Unavailable);
        let proc_snap = degraded
            .processes
            .expect("processes should be present when selected");
        assert_eq!(proc_snap.status, Status::Unavailable);
        assert_eq!(proc_snap.processes, None);
        assert_eq!(proc_snap.issue.unwrap().code, IssueCode::ReadFailed);

        gate.wait();
        metrics.select_processes(false);
    });
}

#[test]
fn observed_snapshot_process_demand_cancel_omits_processes_and_reselect_resets_baseline() {
    use std::sync::atomic::AtomicBool;

    async_runtime::block_on(async {
        struct DemandTestProbe {
            calls: Arc<AtomicUsize>,
            cancel_entered: Arc<tokio::sync::Barrier>,
            saw_cancel: Arc<AtomicBool>,
        }
        impl processes::ProcessProbe for DemandTestProbe {
            fn scan(
                &self,
                deadline: Instant,
                cancelled: &dyn Fn() -> bool,
            ) -> Result<processes::RawProcessInventory, DataIssue> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if call == 2 {
                    tokio::runtime::Handle::current().block_on(self.cancel_entered.wait());
                    let wait_until = deadline + Duration::from_secs(2);
                    while !cancelled() {
                        if Instant::now() >= wait_until {
                            return Err(DataIssue::new(Source::Processes, IssueCode::ReadFailed));
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    self.saw_cancel.store(true, Ordering::SeqCst);
                    return Err(DataIssue::new(Source::Processes, IssueCode::ReadFailed));
                }
                Ok(processes::RawProcessInventory {
                    host: processes::HostConstants {
                        clk_tck: 100,
                        page_size: 4096,
                        logical_cores: 2,
                    },
                    samples: vec![processes::RawProcessSample {
                        key: processes::ProcessKey {
                            pid: 9001,
                            start_time_ticks: 42,
                        },
                        name: "demand-worker".into(),
                        cpu_ticks: 100 + (call as u64) * 20,
                        memory_bytes: 8192,
                    }],
                    truncated: false,
                    issue: None,
                })
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let cancel_entered = Arc::new(tokio::sync::Barrier::new(2));
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let metrics = Metrics::with_process_probe(Arc::new(DemandTestProbe {
            calls: Arc::clone(&calls),
            cancel_entered: Arc::clone(&cancel_entered),
            saw_cancel: Arc::clone(&saw_cancel),
        }));

        metrics.select_processes(true);
        let t0 = Instant::now();
        let s1 = metrics.observed_snapshot(t0).await.unwrap();
        assert_eq!(s1.memory.status, Status::Ready);
        let p1 = s1.processes.expect("first selected snapshot has processes");
        assert_eq!(p1.status, Status::Ready);
        assert_eq!(
            p1.processes.as_ref().unwrap()[0].cpu_status,
            Status::Initializing
        );

        tokio::time::sleep(Duration::from_millis(30)).await;
        let s2 = metrics
            .observed_snapshot(t0 + Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(s2.cpu.status, Status::Ready);
        assert_eq!(s2.memory.status, Status::Ready);
        let p2 = s2
            .processes
            .expect("second selected snapshot has processes");
        let row2 = &p2.processes.as_ref().unwrap()[0];
        assert_eq!(row2.cpu_status, Status::Ready);
        assert!(row2.cpu_percent.is_some());

        // Mid-scan select_processes(false) cancels and omits `processes` while CPU/memory succeed.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mid_task = async_runtime::spawn({
            let metrics = metrics.clone();
            async move { metrics.observed_snapshot(t0 + Duration::from_secs(4)).await }
        });
        cancel_entered.wait().await;
        metrics.select_processes(false);

        let s3 = tokio::time::timeout(Duration::from_secs(2), mid_task)
            .await
            .expect("observed_snapshot should complete promptly after process cancel")
            .unwrap()
            .unwrap();
        assert!(s3.processes.is_none());
        assert_eq!(s3.cpu.status, Status::Ready);
        assert_eq!(s3.memory.status, Status::Ready);

        let wait_limit = Instant::now() + Duration::from_secs(2);
        while !saw_cancel.load(Ordering::SeqCst) {
            assert!(Instant::now() < wait_limit, "probe did not observe cancel");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Subsequent unselected snapshot keeps processes omitted without probing.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let s4 = metrics
            .observed_snapshot(t0 + Duration::from_secs(6))
            .await
            .unwrap();
        assert!(s4.processes.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(s4.cpu.status, Status::Ready);
        assert_eq!(s4.memory.status, Status::Ready);

        // Re-selecting resets baseline to Initializing instead of reusing prior ticks.
        tokio::time::sleep(Duration::from_millis(30)).await;
        metrics.select_processes(true);
        let s5 = metrics
            .observed_snapshot(t0 + Duration::from_secs(8))
            .await
            .unwrap();
        assert_eq!(s5.cpu.status, Status::Ready);
        assert_eq!(s5.memory.status, Status::Ready);
        let p5 = s5.processes.expect("re-selected snapshot has processes");
        assert_eq!(p5.status, Status::Ready);
        let row5 = &p5.processes.as_ref().unwrap()[0];
        assert_eq!(row5.cpu_status, Status::Initializing);
        assert_eq!(row5.cpu_percent, None);
        assert_eq!(row5.cpu_issue, None);

        tokio::time::sleep(Duration::from_millis(30)).await;
        let s6 = metrics
            .observed_snapshot(t0 + Duration::from_secs(10))
            .await
            .unwrap();
        let p6 = s6.processes.unwrap();
        assert_eq!(p6.processes.as_ref().unwrap()[0].cpu_status, Status::Ready);
    });
}

#[test]
fn observed_snapshot_enforces_command_deadline_when_gpu_probe_hangs() {
    async_runtime::block_on(async {
        let metrics = Metrics::default();
        metrics.select_gpu(true);
        let guard = metrics.gpu.cache.lock().await;
        let started = Instant::now();
        let snapshot = metrics
            .observed_snapshot(started)
            .await
            .expect("GPU timeout must degrade only GPU while keeping CPU/RAM snapshot");
        let elapsed = started.elapsed();
        drop(guard);
        assert!(
            elapsed < Duration::from_secs(1),
            "observed_snapshot should complete near COMMAND_DEADLINE, took {elapsed:?}"
        );
        assert_ne!(snapshot.memory.status, Status::Unavailable);
        let gpu_snap = snapshot
            .gpu
            .expect("selected GPU should report timeout snapshot");
        assert_eq!(gpu_snap.issue, Some(gpu::GpuIssue::Timeout));
    });
}
