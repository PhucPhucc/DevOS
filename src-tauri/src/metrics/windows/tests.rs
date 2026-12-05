use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use windows::Win32::System::SystemInformation::MEMORYSTATUSEX;

use super::{
    BASELINE_MAX_AGE, COALESCE_FOR, Cpu, CpuCounters, DataIssue, DiskIo, HostSample, IssueCode,
    MAX_SAFE_INTEGER, MemoryBytes, Metrics, NetworkIo, SampleError, Source, Status, Swap,
    SwapBytes, SwapStatus,
    disk_io::{DiskDeviceCounters, DiskIoSample, parse_physical_drive_names},
    gpu::{
        DxgiAdapterInfo, GpuIssue, MemoryKind, PdhResult, Vendor, aggregate_pdh_samples,
        build_devices, classify_memory_usage, parse_gpu_engine_instance, parse_nvidia_csv,
    },
    network::{NetIfaceCounters, NetInterface, NetLink, RawIfRow, classify_if_rows},
    parse_memory_status,
    processes::{
        BUDGET_CHECK_STRIDE, BaselineState, FILETIME_TICKS_PER_SEC, HostConstants, MAX_PROCESSES,
        MAX_TOOLHELP_ENTRIES, PidProbeOutcome, ProcessKey, ProcessProbe, ProcessSampler,
        RawProcessInventory, RawProcessSample, ToolhelpCandidate, is_nt_kernel_pseudo_process,
        sanitize_process_name_bounded, scan_from_entries,
    },
    sanitize_label,
    storage::{ProbedVolume, Storage, StorageMountId, read_storage_with},
};

fn sample_with(
    cpu: Result<CpuCounters, IssueCode>,
    disk: Result<DiskIoSample, IssueCode>,
    net: Result<BTreeMap<u64, NetInterface>, IssueCode>,
) -> HostSample {
    HostSample {
        cpu,
        memory: Ok(MemoryBytes {
            total: 16 * 1024 * 1024 * 1024,
            available: 10 * 1024 * 1024 * 1024,
        }),
        swap: Ok(SwapBytes::Active {
            total: 4 * 1024 * 1024 * 1024,
            available: 3 * 1024 * 1024 * 1024,
        }),
        storage: Storage::unavailable(IssueCode::SourceMissing),
        disk_io: disk,
        network: net,
    }
}

#[test]
fn cpu_delta_handles_idle_inclusive_kernel_time_kprcb_skew_and_counter_reset() {
    let t0 = CpuCounters {
        idle: 1_000,
        kernel: 1_200,
        user: 300,
    };
    let t1 = CpuCounters {
        idle: 1_700,
        kernel: 2_100,
        user: 400,
    };
    // total_delta = (2100-1200) + (400-300) = 1000; idle_delta = 700; busy = 300 => 30.0%
    let pct = t1.usage_since(t0).unwrap();
    assert!((pct - 30.0).abs() < 1e-6);

    // KPRCB 1-tick skew where idle_delta == total_delta + 1 clamps cleanly to 0.0%.
    let skewed = CpuCounters {
        idle: 1_101,
        kernel: 1_300,
        user: 300,
    };
    assert_eq!(skewed.usage_since(t0).unwrap(), 0.0);

    // No advance => NoCpuDelta
    assert_eq!(t0.usage_since(t0), Err(IssueCode::NoCpuDelta));

    // Counter decrease => CountersReset
    let regressed = CpuCounters {
        idle: 900,
        kernel: 1_200,
        user: 300,
    };
    assert_eq!(regressed.usage_since(t0), Err(IssueCode::CountersReset));

    // Initializing without baseline
    let init = Cpu::from_comparison(t0, None);
    assert_eq!(init.status, Status::Initializing);
    assert!(init.usage_percent.is_none());
}

#[test]
fn memory_and_pagefile_swap_math_preserve_invariants_and_handle_no_pagefile() {
    let live = MEMORYSTATUSEX {
        ullTotalPhys: 32 * 1024 * 1024 * 1024,
        ullAvailPhys: 14 * 1024 * 1024 * 1024,
        ullTotalPageFile: 40 * 1024 * 1024 * 1024,
        ullAvailPageFile: 12 * 1024 * 1024 * 1024,
        ..Default::default()
    };
    let (mem, swap) = parse_memory_status(&live);
    let mem = mem.unwrap();
    assert_eq!(mem.total, 32 * 1024 * 1024 * 1024);
    assert_eq!(mem.available, 14 * 1024 * 1024 * 1024);
    // Pagefile capacity = 40 - 32 = 8 GiB; avail commit (12 GiB) clamped to 8 GiB => 0 used
    let swap = Swap::from_result(swap);
    assert_eq!(swap.status, SwapStatus::Ready);
    assert_eq!(swap.total_bytes, Some(8 * 1024 * 1024 * 1024));
    assert_eq!(swap.available_bytes, Some(8 * 1024 * 1024 * 1024));
    assert_eq!(swap.used_bytes, Some(0));

    // When commit headroom drops below pagefile capacity, used reflects the deficit.
    let pressured = MEMORYSTATUSEX {
        ullTotalPhys: 16 * 1024 * 1024 * 1024,
        ullAvailPhys: 2 * 1024 * 1024 * 1024,
        ullTotalPageFile: 20 * 1024 * 1024 * 1024,
        ullAvailPageFile: 1024 * 1024 * 1024,
        ..Default::default()
    };
    let (_, swap_pressured) = parse_memory_status(&pressured);
    let swap_pressured = Swap::from_result(swap_pressured);
    assert_eq!(swap_pressured.total_bytes, Some(4 * 1024 * 1024 * 1024));
    assert_eq!(swap_pressured.available_bytes, Some(1024 * 1024 * 1024));
    assert_eq!(swap_pressured.used_bytes, Some(3 * 1024 * 1024 * 1024));

    // Equal totalPageFile == totalPhys => NotConfigured
    let no_pagefile = MEMORYSTATUSEX {
        ullTotalPhys: 16 * 1024 * 1024 * 1024,
        ullAvailPhys: 8 * 1024 * 1024 * 1024,
        ullTotalPageFile: 16 * 1024 * 1024 * 1024,
        ullAvailPageFile: 8 * 1024 * 1024 * 1024,
        ..Default::default()
    };
    let (_, swap_none) = parse_memory_status(&no_pagefile);
    let swap_none = Swap::from_result(swap_none);
    assert_eq!(swap_none.status, SwapStatus::NotConfigured);
    assert_eq!(swap_none.total_bytes, Some(0));
    assert_eq!(swap_none.used_bytes, Some(0));
    assert_eq!(swap_none.available_bytes, Some(0));

    // Malformed values fail closed
    let bad = MEMORYSTATUSEX {
        ullTotalPhys: 100,
        ullAvailPhys: 200,
        ullTotalPageFile: 50,
        ullAvailPageFile: 50,
        ..Default::default()
    };
    let (bad_mem, bad_swap) = parse_memory_status(&bad);
    assert_eq!(bad_mem, Err(IssueCode::MalformedData));
    assert_eq!(bad_swap, Err(IssueCode::MalformedData));

    let huge = MEMORYSTATUSEX {
        ullTotalPhys: MAX_SAFE_INTEGER + 1,
        ullAvailPhys: 0,
        ullTotalPageFile: MAX_SAFE_INTEGER + 1,
        ullAvailPageFile: 0,
        ..Default::default()
    };
    assert_eq!(parse_memory_status(&huge).0, Err(IssueCode::MalformedData));
}

#[test]
fn storage_deduplicates_by_volume_serial_splits_distinct_volumes_and_surfaces_partial_home_error() {
    let sys_vol = ProbedVolume {
        volume_serial: 0xDEAD_BEEF_1234_5678,
        mount_point: r"C:\".to_owned(),
        filesystem: "ntfs".to_owned(),
        total_bytes: 500 * 1024 * 1024 * 1024,
        used_bytes: 200 * 1024 * 1024 * 1024,
        available_bytes: 300 * 1024 * 1024 * 1024,
    };
    let same_serial = read_storage_with(
        Ok(PathBuf::from(r"C:\Windows\System32")),
        Some(PathBuf::from(r"C:\Users\dev")),
        |_| Ok(sys_vol.clone()),
    );
    assert_eq!(same_serial.status, Status::Ready);
    assert!(same_serial.issue.is_none());
    assert_eq!(same_serial.mounts.len(), 1);
    assert_eq!(same_serial.mounts[0].id, StorageMountId::Root);
    assert_eq!(same_serial.mounts[0].label, "System & Home");
    assert_eq!(same_serial.mounts[0].mount_point, r"C:\");
    assert!(same_serial.mounts[0].shared_home);

    let home_vol = ProbedVolume {
        volume_serial: 0x1111_2222_3333_4444,
        mount_point: r"D:\".to_owned(),
        filesystem: "refs".to_owned(),
        total_bytes: 1_000 * 1024 * 1024 * 1024,
        used_bytes: 100 * 1024 * 1024 * 1024,
        available_bytes: 900 * 1024 * 1024 * 1024,
    };
    let separate = read_storage_with(
        Ok(PathBuf::from(r"C:\Windows\System32")),
        Some(PathBuf::from(r"D:\Users\dev")),
        |path| {
            if path == Path::new(r"C:\Windows\System32") {
                Ok(sys_vol.clone())
            } else {
                Ok(home_vol.clone())
            }
        },
    );
    assert_eq!(separate.status, Status::Ready);
    assert!(separate.issue.is_none());
    assert_eq!(separate.mounts.len(), 2);
    assert_eq!(separate.mounts[0].label, "System");
    assert_eq!(separate.mounts[0].mount_point, r"C:\");
    assert!(!separate.mounts[0].shared_home);
    assert_eq!(separate.mounts[1].id, StorageMountId::Home);
    assert_eq!(separate.mounts[1].label, "Home");
    assert_eq!(separate.mounts[1].mount_point, r"D:\");
    assert_eq!(separate.mounts[1].filesystem, "refs");

    let unc_home = read_storage_with(
        Ok(PathBuf::from(r"C:\Windows\System32")),
        Some(PathBuf::from(r"\\fileserver\users\dev")),
        |path| {
            if path == Path::new(r"C:\Windows\System32") {
                Ok(sys_vol.clone())
            } else {
                Err(IssueCode::UnsupportedFs)
            }
        },
    );
    assert_eq!(unc_home.status, Status::Ready);
    assert_eq!(unc_home.mounts.len(), 1);
    assert_eq!(unc_home.mounts[0].label, "System");
    assert_eq!(unc_home.issue.unwrap().code, IssueCode::UnsupportedFs);
    assert_eq!(unc_home.issue.unwrap().source, Source::Storage);
}

#[test]
fn physical_drive_parser_filters_and_sorts_exact_dos_device_names() {
    let entries = [
        "C:",
        "PhysicalDrive2",
        "PhysicalDrive0",
        "PhysicalDrive0Partition1",
        "PhysicalDrive",
        "PhysicalDrive0",
        "HarddiskVolume1",
        "PhysicalDrive10",
    ];
    let mut wide = Vec::new();
    for entry in entries {
        wide.extend(entry.encode_utf16());
        wide.push(0);
    }
    wide.push(0);
    assert_eq!(parse_physical_drive_names(&wide), vec![0, 2, 10]);
}

#[test]
fn disk_io_computes_rates_handles_resets_and_new_devices() {
    let d0 = DiskIoSample {
        devices: BTreeMap::from([(
            "PhysicalDrive0".to_owned(),
            DiskDeviceCounters {
                read_bytes: 1_000,
                write_bytes: 2_000,
            },
        )]),
    };
    let first = DiskIo::from_comparison(d0.clone(), None);
    assert_eq!(first.status, Status::Initializing);
    assert_eq!(first.device_count, Some(1));

    let d1 = DiskIoSample {
        devices: BTreeMap::from([(
            "PhysicalDrive0".to_owned(),
            DiskDeviceCounters {
                read_bytes: 5_000,
                write_bytes: 10_000,
            },
        )]),
    };
    let second = DiskIo::from_comparison(d1, Some((Duration::from_secs(2), d0.devices.clone())));
    assert_eq!(second.status, Status::Ready);
    assert_eq!(second.read_bytes_per_sec, Some(2_000));
    assert_eq!(second.write_bytes_per_sec, Some(4_000));
    assert_eq!(second.interval_ms, Some(2_000));

    let regressed = DiskIoSample {
        devices: BTreeMap::from([(
            "PhysicalDrive0".to_owned(),
            DiskDeviceCounters {
                read_bytes: 500,
                write_bytes: 2_000,
            },
        )]),
    };
    let reset = DiskIo::from_comparison(regressed, Some((Duration::from_secs(2), d0.devices)));
    assert_eq!(reset.status, Status::Unavailable);
    assert_eq!(reset.issue.unwrap().code, IssueCode::CountersReset);
}

#[test]
fn network_filter_excludes_loopback_filters_tunnels_and_virtual_switches_from_totals() {
    let rows = vec![
        RawIfRow {
            luid: 1,
            if_type: 24, // loopback
            tunnel_type: 0,
            flags_bitfield: 0,
            oper_status: NetLink::Up,
            alias: "Loopback Pseudo-Interface 1".into(),
            description: "Software Loopback Interface 1".into(),
            rx_bytes: 999_999,
            tx_bytes: 999_999,
        },
        RawIfRow {
            luid: 2,
            if_type: 71,
            tunnel_type: 0,
            flags_bitfield: 0x02, // FilterInterface
            oper_status: NetLink::Up,
            alias: "Wi-Fi-WFP Native MAC Layer LightWeight Filter".into(),
            description: "WFP LightWeight Filter".into(),
            rx_bytes: 888_888,
            tx_bytes: 888_888,
        },
        RawIfRow {
            luid: 3,
            if_type: 131, // Tunnel
            tunnel_type: 11,
            flags_bitfield: 0,
            oper_status: NetLink::Down,
            alias: "Local Area Connection* 10".into(),
            description: "Microsoft Teredo Tunneling Adapter".into(),
            rx_bytes: 0,
            tx_bytes: 0,
        },
        RawIfRow {
            luid: 4,
            if_type: 71, // Wi-Fi hardware
            tunnel_type: 0,
            flags_bitfield: 0x01, // HardwareInterface
            oper_status: NetLink::Up,
            alias: "Wi-Fi\u{202e}".into(),
            description: "Intel Wi-Fi 6E".into(),
            rx_bytes: 4_000,
            tx_bytes: 2_000,
        },
        RawIfRow {
            luid: 5,
            if_type: 6,
            tunnel_type: 0,
            flags_bitfield: 0x00,
            oper_status: NetLink::Up,
            alias: "vEthernet (WSL (Hyper-V firewall))".into(),
            description: "Hyper-V Virtual Ethernet Adapter".into(),
            rx_bytes: 500,
            tx_bytes: 500,
        },
        RawIfRow {
            luid: 6,
            if_type: 53, // VPN virtual
            tunnel_type: 0,
            flags_bitfield: 0x00,
            oper_status: NetLink::Up,
            alias: "Tailscale".into(),
            description: "Tailscale Tunnel".into(),
            rx_bytes: 1_000,
            tx_bytes: 1_000,
        },
    ];

    let sample = classify_if_rows(&rows).unwrap();
    assert_eq!(sample.len(), 3);
    assert!(sample.contains_key(&4));
    assert!(sample.contains_key(&5));
    assert!(sample.contains_key(&6));
    assert!(sample[&4].included_in_total);
    assert_eq!(sample[&4].name, "Wi-Fi\\u{202e}");
    assert!(!sample[&5].included_in_total);
    assert!(!sample[&6].included_in_total);

    let first = NetworkIo::from_comparison(sample.clone(), None);
    assert_eq!(first.status, Status::Initializing);
    assert_eq!(first.interface_count, Some(1));
    assert_eq!(first.total_rx_bytes, Some(4_000));
    assert_eq!(first.total_tx_bytes, Some(2_000));

    let mut sample2 = sample.clone();
    sample2.get_mut(&4).unwrap().counters = NetIfaceCounters {
        rx_bytes: 14_000,
        tx_bytes: 6_000,
    };
    let second = NetworkIo::from_comparison(sample2, Some((Duration::from_secs(2), sample)));
    assert_eq!(second.status, Status::Ready);
    assert_eq!(second.rx_bytes_per_sec, Some(5_000));
    assert_eq!(second.tx_bytes_per_sec, Some(2_000));
    let ifaces = second.interfaces.unwrap();
    assert_eq!(ifaces[0].id, "luid:0000000000000004");
    assert_eq!(ifaces[0].status, Status::Ready);
}

#[test]
fn metrics_coalesces_pauses_on_unmap_and_emits_truthful_processes_on_demand() {
    tauri::async_runtime::block_on(async {
        let metrics = Metrics::default();
        let t0 = Instant::now();
        let first = metrics
            .snapshot_with(t0, || {
                sample_with(
                    Ok(CpuCounters {
                        idle: 100,
                        kernel: 200,
                        user: 50,
                    }),
                    Err(IssueCode::SourceMissing),
                    Err(IssueCode::SourceMissing),
                )
            })
            .await
            .unwrap();
        assert_eq!(first.cpu.status, Status::Initializing);
        assert_eq!(first.load_average.status, Status::Unavailable);
        assert_eq!(first.thermals.status, Status::Unavailable);
        assert!(first.processes.is_none());

        // Within COALESCE_FOR window, returns cached snapshot without invoking probe.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let coalesced = metrics
            .snapshot_with(t0 + Duration::from_millis(200), move || {
                calls_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                sample_with(
                    Err(IssueCode::ReadFailed),
                    Err(IssueCode::SourceMissing),
                    Err(IssueCode::SourceMissing),
                )
            })
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(coalesced.sampled_at, first.sampled_at);

        // After unmap without background mode, returns Paused and clears baseline on resume.
        metrics.mark_unmapped();
        assert_eq!(
            metrics.observed_snapshot(t0 + COALESCE_FOR).await.err(),
            Some(SampleError::Paused)
        );
        metrics.mark_mapped();

        // After resume, baseline was cleared by visibility_generation bump -> Initializing again.
        let resumed = metrics
            .snapshot_with(t0 + Duration::from_secs(2), || {
                sample_with(
                    Ok(CpuCounters {
                        idle: 300,
                        kernel: 500,
                        user: 100,
                    }),
                    Err(IssueCode::SourceMissing),
                    Err(IssueCode::SourceMissing),
                )
            })
            .await
            .unwrap();
        assert_eq!(resumed.cpu.status, Status::Initializing);

        // Selecting Processes emits a live Windows ProcessesSnapshot on demand.
        metrics.select_processes(true);
        let with_procs = metrics.observed_snapshot(Instant::now()).await.unwrap();
        let procs = with_procs.processes.expect("processes snapshot present");
        assert_eq!(procs.status, Status::Ready);
        assert!(
            procs
                .processes
                .as_ref()
                .is_some_and(|list| !list.is_empty())
        );
        assert!(procs.issue.is_none());

        metrics.select_processes(false);
        let without_procs = metrics.observed_snapshot(Instant::now()).await.unwrap();
        assert!(without_procs.processes.is_none());
        let _ = BASELINE_MAX_AGE;
    });
}

#[test]
fn sanitize_label_strips_controls_and_escapes_bidi_overrides() {
    assert_eq!(
        sanitize_label("  Wi-Fi\x07\u{202e}spoof\n "),
        "Wi-Fi\\u{202e}spoof"
    );
}

#[test]
fn pdh_gpu_engine_parser_aggregates_across_pids_clamps_and_groups_by_luid() {
    let parsed = parse_gpu_engine_instance(
        "pid_1234_luid_0x00000000_0x00012A3B_phys_0_eng_2_engtype_VideoDecode",
    )
    .unwrap();
    assert_eq!(parsed.luid_high, 0);
    assert_eq!(parsed.luid_low, 0x0001_2A3B);
    assert_eq!(parsed.phys, 0);
    assert_eq!(parsed.eng, 2);
    assert_eq!(parsed.engtype, "VideoDecode");
    assert!(parse_gpu_engine_instance("malformed_instance").is_none());

    let aggregated = aggregate_pdh_samples([
        ("pid_100_luid_0x0_0x10_phys_0_eng_0_engtype_3D", 65.5),
        ("pid_200_luid_0x0_0x10_phys_0_eng_0_engtype_3D", 50.0), // sums > 100 -> clamp to 100
        ("pid_100_luid_0x0_0x10_phys_0_eng_1_engtype_Copy", 12.25),
        (
            "pid_100_luid_0x0_0x10_phys_0_eng_2_engtype_VideoDecode",
            28.0,
        ),
        (
            "pid_300_luid_0x0_0x10_phys_0_eng_3_engtype_VideoDecode",
            41.0,
        ), // max across physical engines of same type
        ("pid_999_luid_0x0_0x20_phys_0_eng_0_engtype_3D", f64::NAN),
    ]);
    let adapter = aggregated.get(&(0, 0x10)).unwrap();
    assert_eq!(adapter.overall_percent, 100.0);
    let by_label: BTreeMap<_, _> = adapter
        .engines
        .iter()
        .map(|e| (e.label.as_str(), e.utilization_percent.value.unwrap()))
        .collect();
    assert_eq!(by_label["3D"], 100.0);
    assert_eq!(by_label["Copy"], 12.25);
    assert_eq!(by_label["Video Decode"], 41.0);
    assert!(!aggregated.contains_key(&(0, 0x20)));
}

#[test]
fn nvidia_smi_csv_parsing_and_dxgi_pdh_merge_preserve_live_fields_and_missing_tool_fallback() {
    let csv = b"00000000:01:00.0, 0x25EC10DE, 0x3D0617AA, NVIDIA GeForce RTX 3050, Laptop GPU, 610.47, 14, 512, 6144, 42, 11.25, 1492\n";
    let rows = parse_nvidia_csv(csv).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].vendor_id, 0x10DE);
    assert_eq!(rows[0].device_id, 0x25EC);
    assert_eq!(rows[0].subsys_id, 0x3D06_17AA);
    assert_eq!(
        rows[0].name.as_deref(),
        Some("NVIDIA GeForce RTX 3050, Laptop GPU")
    );
    assert_eq!(rows[0].driver_version.as_deref(), Some("610.47"));
    assert_eq!(rows[0].utilization_percent, Ok(14.0));
    assert_eq!(rows[0].memory_used_bytes, Ok(512 * 1024 * 1024));
    assert_eq!(rows[0].memory_total_bytes, Ok(6144 * 1024 * 1024));
    assert_eq!(rows[0].temperature_celsius, Ok(42.0));
    assert_eq!(rows[0].power_watts, Ok(11.25));
    assert_eq!(rows[0].clock_mhz, Ok(1492.0));

    let (uma_kind, uma_used, uma_total) = classify_memory_usage(
        128 * 1024 * 1024,
        14 * 1024 * 1024 * 1024,
        Some((64 * 1024 * 1024, 128 * 1024 * 1024)),
        Some((512 * 1024 * 1024, 8 * 1024 * 1024 * 1024)),
    );
    assert_eq!(uma_kind, None);
    assert_eq!(uma_used, Ok((64 + 512) * 1024 * 1024));
    assert_eq!(uma_total, Ok(128 * 1024 * 1024 + 14 * 1024 * 1024 * 1024));

    let (disc_kind, disc_used, disc_total) = classify_memory_usage(
        6 * 1024 * 1024 * 1024,
        14 * 1024 * 1024 * 1024,
        Some((256 * 1024 * 1024, 5 * 1024 * 1024 * 1024)),
        None,
    );
    assert_eq!(disc_kind, Some(MemoryKind::Dedicated));
    assert_eq!(disc_used, Ok(256 * 1024 * 1024));
    assert_eq!(disc_total, Ok(6 * 1024 * 1024 * 1024));

    let mut adapters = vec![DxgiAdapterInfo {
        luid_high: 0,
        luid_low: 0x1234,
        vendor_id: 0x10DE,
        device_id: 0x25EC,
        subsys_id: 0x3D06_17AA,
        vendor: Vendor::Nvidia,
        name: "NVIDIA GeForce RTX 3050 6GB Laptop GPU".into(),
        memory_kind: Some(MemoryKind::Dedicated),
        memory_used_bytes: Ok(256 * 1024 * 1024),
        memory_total_bytes: Ok(6 * 1024 * 1024 * 1024),
    }];

    // While PDH is sampling, nvidia-smi fills utilization + temp/power/clock while keeping DXGI VRAM.
    let merged = build_devices(&mut adapters, PdhResult::Sampling, Some(Ok(rows)));
    assert_eq!(merged[0].driver.as_deref(), Some("WDDM · 610.47"));
    assert_eq!(merged[0].utilization_percent.value, Some(14.0));
    assert_eq!(merged[0].memory_used_bytes.value, Some(256 * 1024 * 1024));
    assert_eq!(merged[0].temperature_celsius.value, Some(42.0));
    assert_eq!(merged[0].power_watts.value, Some(11.25));
    assert_eq!(merged[0].clock_mhz.as_ref().unwrap().value, Some(1492.0));

    // When nvidia-smi is missing, DXGI VRAM and PDH utilization stay live and temp/power report MissingTool.
    let pdh_live = PdhResult::Ready(aggregate_pdh_samples([(
        "pid_10_luid_0x0_0x1234_phys_0_eng_0_engtype_3D",
        33.5,
    )]));
    let fallback = build_devices(&mut adapters, pdh_live, Some(Err(GpuIssue::MissingTool)));
    assert_eq!(fallback[0].driver.as_deref(), Some("WDDM"));
    assert_eq!(fallback[0].utilization_percent.value, Some(33.5));
    assert_eq!(fallback[0].memory_used_bytes.value, Some(256 * 1024 * 1024));
    assert_eq!(
        fallback[0].temperature_celsius.issue,
        Some(GpuIssue::MissingTool)
    );
    assert_eq!(fallback[0].power_watts.issue, Some(GpuIssue::MissingTool));
    assert!(fallback[0].clock_mhz.is_none());
}

#[test]
fn gpu_telemetry_is_strictly_demand_gated() {
    tauri::async_runtime::block_on(async {
        let metrics = Metrics::default();
        let snap_off = metrics.observed_snapshot(Instant::now()).await.unwrap();
        assert!(snap_off.gpu.is_none());

        metrics.select_gpu(true);
        let snap_on = metrics.observed_snapshot(Instant::now()).await.unwrap();
        let gpu = snap_on.gpu.expect("GPU snapshot present when selected");
        assert!(gpu.sampled_at.ends_with('Z'));

        metrics.select_gpu(false);
        let snap_off_again = metrics.observed_snapshot(Instant::now()).await.unwrap();
        assert!(snap_off_again.gpu.is_none());
    });
}

#[test]
fn live_host_two_samples_transition_core_telemetry_and_gpu_to_ready() {
    tauri::async_runtime::block_on(async {
        let metrics = Metrics::default();
        metrics.select_gpu(true);

        let t0 = Instant::now();
        let first = metrics.observed_snapshot(t0).await.unwrap();
        assert_eq!(first.cpu.status, Status::Initializing);
        assert_eq!(first.memory.status, Status::Ready);
        assert!(first.memory.total_bytes.unwrap() > 0);
        assert_eq!(
            first.memory.total_bytes.unwrap(),
            first.memory.used_bytes.unwrap() + first.memory.available_bytes.unwrap()
        );
        assert_eq!(first.load_average.status, Status::Unavailable);
        assert_eq!(first.thermals.status, Status::Unavailable);
        assert_eq!(first.storage.status, Status::Ready);
        assert!(!first.storage.mounts.is_empty());

        // Advance past COALESCE_FOR with real wall time so GetSystemTimes, IOCTL_DISK_PERFORMANCE,
        // GetIfTable2, and PDH GPU Engine all observe a genuine delta on the Windows host.
        tokio::time::sleep(Duration::from_millis(1_150)).await;
        let second = metrics.observed_snapshot(Instant::now()).await.unwrap();
        assert_eq!(second.cpu.status, Status::Ready);
        let cpu_pct = second.cpu.usage_percent.unwrap();
        assert!((0.0..=100.0).contains(&cpu_pct));
        if second.disk_io.status != Status::Unavailable {
            assert_eq!(second.disk_io.status, Status::Ready);
            assert!(second.disk_io.device_count.unwrap() >= 1);
        }
        if second.network.status != Status::Unavailable {
            assert_eq!(second.network.status, Status::Ready);
            assert!(second.network.interface_count.unwrap() >= 1);
        }
        let gpu = second.gpu.expect("GPU snapshot present");
        for dev in &gpu.devices {
            assert!(dev.id.starts_with("luid:"));
            assert_ne!(dev.driver.as_deref(), Some("i915"));
        }
        metrics.select_gpu(false);
    });
}

struct SequenceProcessProbe {
    calls: std::sync::atomic::AtomicUsize,
    responses: std::sync::Mutex<std::collections::VecDeque<Result<RawProcessInventory, DataIssue>>>,
}

impl SequenceProcessProbe {
    fn new(responses: Vec<Result<RawProcessInventory, DataIssue>>) -> Self {
        Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            responses: std::sync::Mutex::new(responses.into()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl ProcessProbe for SequenceProcessProbe {
    fn scan(
        &self,
        _deadline: Instant,
        _cancelled: &dyn Fn() -> bool,
    ) -> Result<RawProcessInventory, DataIssue> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("probe received more scans than expected")
    }
}

fn raw_inventory(samples: Vec<RawProcessSample>) -> RawProcessInventory {
    RawProcessInventory {
        host: HostConstants {
            clk_tck: FILETIME_TICKS_PER_SEC,
            logical_cores: 4,
        },
        samples,
        truncated: false,
        issue: None,
    }
}

fn raw_proc(pid: u32, start: u64, name: &str, cpu_ticks: u64, mem: u64) -> RawProcessSample {
    RawProcessSample {
        key: ProcessKey {
            pid,
            start_time_ticks: start,
        },
        name: name.to_owned(),
        cpu_ticks,
        memory_bytes: mem,
    }
}

#[test]
fn windows_process_baseline_math_handles_zero_clamp_reset_reuse_and_stale_gap() {
    let mut state = BaselineState::default();
    let t0 = Instant::now();
    let first = state.record_inventory(
        raw_inventory(vec![
            raw_proc(100, 1_000, "worker.exe", 5_000_000, 1024),
            raw_proc(200, 2_000, "idle.exe", 9_000_000, 2048),
            raw_proc(300, 3_000, "burst.exe", 1_000_000, 4096),
            raw_proc(400, 4_000, "reused.exe", 8_000_000, 8192),
        ]),
        t0,
        "2026-12-06T00:00:00Z".into(),
    );
    assert_eq!(first.status, Status::Ready);
    assert!(first.issue.is_none());
    let first_entries = first.processes.as_ref().unwrap();
    assert_eq!(first_entries.len(), 4);
    assert!(
        first_entries
            .iter()
            .all(|e| e.cpu_status == Status::Initializing && e.cpu_percent.is_none())
    );

    // Zero elapsed time reports NoTimeDelta without advancing baseline.
    let zero_dt = state.record_inventory(
        raw_inventory(vec![raw_proc(100, 1_000, "worker.exe", 6_000_000, 1024)]),
        t0,
        "2026-12-06T00:00:00Z".into(),
    );
    let zero_entry = &zero_dt.processes.as_ref().unwrap()[0];
    assert_eq!(zero_entry.cpu_status, Status::Unavailable);
    assert_eq!(zero_entry.cpu_issue, Some(IssueCode::NoTimeDelta));

    // Re-seed full set at t0 + 1s, then advance 1s to check 25%, 0%, 100% clamp, counter reset, and PID reuse.
    let t1 = t0 + Duration::from_secs(1);
    let _ = state.record_inventory(
        raw_inventory(vec![
            raw_proc(100, 1_000, "worker.exe", 5_000_000, 1024),
            raw_proc(200, 2_000, "idle.exe", 9_000_000, 2048),
            raw_proc(300, 3_000, "burst.exe", 1_000_000, 4096),
            raw_proc(400, 4_000, "reused.exe", 8_000_000, 8192),
            raw_proc(500, 5_000, "reset.exe", 10_000_000, 16384),
        ]),
        t1,
        "2026-12-06T00:00:01Z".into(),
    );

    let t2 = t1 + Duration::from_secs(1);
    let second = state.record_inventory(
        raw_inventory(vec![
            // +1.0s CPU across 4 logical cores = 25.0%
            raw_proc(100, 1_000, "worker.exe", 15_000_000, 1024),
            // +0 ticks = measured 0.0%
            raw_proc(200, 2_000, "idle.exe", 9_000_000, 2048),
            // +10.0s CPU in 1s on 4 cores clamps to 100.0%
            raw_proc(300, 3_000, "burst.exe", 101_000_000, 4096),
            // PID 400 reused with a new start_time_ticks => Initializing
            raw_proc(400, 9_999, "replacement.exe", 1_000, 512),
            // Regressed CPU ticks => Initializing + CountersReset
            raw_proc(500, 5_000, "reset.exe", 4_000_000, 16384),
        ]),
        t2,
        "2026-12-06T00:00:02Z".into(),
    );
    let entries = second.processes.as_ref().unwrap();
    assert_eq!(entries[0].id, "100:1000");
    assert_eq!(entries[0].cpu_status, Status::Ready);
    assert!((entries[0].cpu_percent.unwrap() - 25.0).abs() < 1e-6);

    assert_eq!(entries[1].cpu_status, Status::Ready);
    assert_eq!(entries[1].cpu_percent, Some(0.0));

    assert_eq!(entries[2].cpu_status, Status::Ready);
    assert_eq!(entries[2].cpu_percent, Some(100.0));

    assert_eq!(entries[3].id, "400:9999");
    assert_eq!(entries[3].cpu_status, Status::Initializing);
    assert!(entries[3].cpu_percent.is_none());
    assert!(entries[3].cpu_issue.is_none());

    assert_eq!(entries[4].cpu_status, Status::Initializing);
    assert_eq!(entries[4].cpu_issue, Some(IssueCode::CountersReset));

    // Gap > BASELINE_MAX_AGE (12s) resets all processes to Initializing.
    let stale = state.record_inventory(
        raw_inventory(vec![raw_proc(100, 1_000, "worker.exe", 20_000_000, 1024)]),
        t2 + BASELINE_MAX_AGE + Duration::from_millis(1),
        "2026-12-06T00:00:15Z".into(),
    );
    assert_eq!(
        stale.processes.as_ref().unwrap()[0].cpu_status,
        Status::Initializing
    );
}

#[test]
fn windows_process_scan_filters_kernel_handles_ppl_denials_caps_and_sanitization() {
    assert!(is_nt_kernel_pseudo_process(0, 0, "[System Process]"));
    assert!(is_nt_kernel_pseudo_process(4, 0, "System"));
    assert!(is_nt_kernel_pseudo_process(128, 4, "Registry"));
    assert!(is_nt_kernel_pseudo_process(132, 4, "Secure System"));
    assert!(is_nt_kernel_pseudo_process(204, 4, "Memory Compression"));
    assert!(is_nt_kernel_pseudo_process(300, 0, "Vmmem"));
    assert!(!is_nt_kernel_pseudo_process(400, 4, "smss.exe"));
    assert!(!is_nt_kernel_pseudo_process(500, 100, "Registry"));

    // Basename sanitization strips paths/controls, escapes bidi, and caps at 64 UTF-8 bytes.
    assert_eq!(
        sanitize_process_name_bounded(r"C:\Apps\demo\my-app.exe").as_deref(),
        Some("my-app.exe")
    );
    let bidi = sanitize_process_name_bounded("evil\u{202e}exe\x07").unwrap();
    assert!(bidi.contains(r"\u{202e}"));
    assert!(!bidi.contains('\x07'));
    let multibyte = format!("{}.exe", "đ".repeat(40));
    let bounded = sanitize_process_name_bounded(&multibyte).unwrap();
    assert!(bounded.len() <= 64);
    assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());

    let host = HostConstants {
        clk_tck: FILETIME_TICKS_PER_SEC,
        logical_cores: 4,
    };
    let deadline = Instant::now() + Duration::from_secs(5);

    // Partial PPL AccessDenied keeps Live status (issue: None) when other processes succeed.
    let partial = scan_from_entries(
        host,
        vec![
            Ok(ToolhelpCandidate {
                pid: 0,
                ppid: 0,
                exe_name: "[System Process]".into(),
            }),
            Ok(ToolhelpCandidate {
                pid: 4,
                ppid: 0,
                exe_name: "System".into(),
            }),
            Ok(ToolhelpCandidate {
                pid: 96,
                ppid: 4,
                exe_name: "Memory Compression".into(),
            }),
            Ok(ToolhelpCandidate {
                pid: 400,
                ppid: 4,
                exe_name: "smss.exe".into(),
            }),
            Ok(ToolhelpCandidate {
                pid: 600,
                ppid: 500,
                exe_name: "gone.exe".into(),
            }),
            Ok(ToolhelpCandidate {
                pid: 500,
                ppid: 100,
                exe_name: "node.exe".into(),
            }),
            // Duplicate PID is deduplicated after ascending sort.
            Ok(ToolhelpCandidate {
                pid: 500,
                ppid: 100,
                exe_name: "node.exe".into(),
            }),
        ],
        |pid, exe| match pid {
            400 => PidProbeOutcome::AccessDenied,
            600 => PidProbeOutcome::Exited,
            500 => PidProbeOutcome::Live(raw_proc(pid, 12345, exe, 500, 128 * 1024)),
            other => panic!("unexpected pid {other}"),
        },
        deadline,
        &|| false,
    )
    .unwrap();
    assert!(!partial.truncated);
    assert!(partial.issue.is_none());
    assert_eq!(partial.samples.len(), 1);
    assert_eq!(partial.samples[0].key.pid, 500);

    // Total AccessDenied across all non-kernel candidates surfaces PermissionDenied with exact affected_count.
    let total_denied = scan_from_entries(
        host,
        vec![
            Ok(ToolhelpCandidate {
                pid: 400,
                ppid: 4,
                exe_name: "smss.exe".into(),
            }),
            Ok(ToolhelpCandidate {
                pid: 404,
                ppid: 400,
                exe_name: "csrss.exe".into(),
            }),
        ],
        |_, _| PidProbeOutcome::AccessDenied,
        deadline,
        &|| false,
    )
    .unwrap_err();
    assert_eq!(
        total_denied,
        DataIssue {
            source: Source::Processes,
            code: IssueCode::PermissionDenied,
            affected_count: 2,
        }
    );

    // Truncation at MAX_PROCESSES = 4_096 after ascending sort + MAX_TOOLHELP_ENTRIES = 16_384 cap.
    let oversized_pids = (10u32..(10 + MAX_PROCESSES as u32 + 5)).rev().map(|pid| {
        Ok(ToolhelpCandidate {
            pid,
            ppid: 1,
            exe_name: "worker.exe".into(),
        })
    });
    let capped = scan_from_entries(
        host,
        oversized_pids,
        |pid, exe| PidProbeOutcome::Live(raw_proc(pid, 1, exe, 0, 1024)),
        deadline,
        &|| false,
    )
    .unwrap();
    assert!(capped.truncated);
    assert_eq!(capped.samples.len(), MAX_PROCESSES);
    assert_eq!(capped.samples[0].key.pid, 10);
    assert_eq!(
        capped.issue,
        Some(DataIssue {
            source: Source::Processes,
            code: IssueCode::LimitReached,
            affected_count: 5,
        })
    );

    let toolhelp_overflow = (0..(MAX_TOOLHELP_ENTRIES + 10)).map(|idx| {
        Ok(ToolhelpCandidate {
            pid: 100 + (idx % 2) as u32,
            ppid: 1,
            exe_name: "dup.exe".into(),
        })
    });
    let toolhelp_capped = scan_from_entries(
        host,
        toolhelp_overflow,
        |pid, exe| PidProbeOutcome::Live(raw_proc(pid, 1, exe, 0, 1024)),
        deadline,
        &|| false,
    )
    .unwrap();
    assert!(toolhelp_capped.truncated);
    assert_eq!(toolhelp_capped.samples.len(), 2);
    assert_eq!(
        toolhelp_capped.issue,
        Some(DataIssue {
            source: Source::Processes,
            code: IssueCode::LimitReached,
            affected_count: 1,
        })
    );

    // Mid-scan cancellation at BUDGET_CHECK_STRIDE = 64 aborts cleanly.
    let visited = std::sync::atomic::AtomicUsize::new(0);
    let cancel_after = scan_from_entries(
        host,
        (100u32..(100 + (BUDGET_CHECK_STRIDE as u32) * 3)).map(|pid| {
            Ok(ToolhelpCandidate {
                pid,
                ppid: 1,
                exe_name: "w.exe".into(),
            })
        }),
        |pid, exe| {
            visited.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            PidProbeOutcome::Live(raw_proc(pid, 1, exe, 0, 1024))
        },
        deadline,
        &|| visited.load(std::sync::atomic::Ordering::SeqCst) >= BUDGET_CHECK_STRIDE,
    )
    .unwrap_err();
    assert_eq!(cancel_after.code, IssueCode::ReadFailed);
    assert_eq!(
        visited.load(std::sync::atomic::Ordering::SeqCst),
        BUDGET_CHECK_STRIDE
    );
}

#[test]
fn windows_process_sampler_demand_gating_revision_visibility_and_semaphore_timeout() {
    tauri::async_runtime::block_on(async {
        let probe = Arc::new(SequenceProcessProbe::new(vec![
            Ok(raw_inventory(vec![raw_proc(10, 100, "a.exe", 100, 1024)])),
            Ok(raw_inventory(vec![raw_proc(
                10, 100, "a.exe", 10_000_100, 1024,
            )])),
            Ok(raw_inventory(vec![raw_proc(
                10, 100, "a.exe", 20_000_100, 1024,
            )])),
            Ok(raw_inventory(vec![raw_proc(
                10, 100, "a.exe", 30_000_100, 1024,
            )])),
        ]));
        let metrics = Metrics::with_process_probe(probe.clone());
        let t0 = Instant::now();

        // Unselected -> stays idle, 0 probe calls.
        assert!(
            metrics
                .observed_snapshot(t0)
                .await
                .unwrap()
                .processes
                .is_none()
        );
        assert_eq!(probe.calls(), 0);

        // Select -> first scan Initializing; within COALESCE_FOR returns cached snapshot.
        metrics.select_processes(true);
        let s1 = metrics
            .observed_snapshot(t0)
            .await
            .unwrap()
            .processes
            .unwrap();
        assert_eq!(s1.status, Status::Ready);
        assert_eq!(
            s1.processes.as_ref().unwrap()[0].cpu_status,
            Status::Initializing
        );
        assert_eq!(probe.calls(), 1);

        let cached = metrics
            .observed_snapshot(t0 + Duration::from_millis(200))
            .await
            .unwrap()
            .processes
            .unwrap();
        assert_eq!(cached, s1);
        assert_eq!(probe.calls(), 1);

        // Rapid deselect + reselect under COALESCE_FOR invalidates cache and baseline.
        metrics.select_processes(false);
        metrics.select_processes(true);
        let s2 = metrics
            .observed_snapshot(t0 + Duration::from_millis(250))
            .await
            .unwrap()
            .processes
            .unwrap();
        assert_eq!(probe.calls(), 2);
        assert_eq!(
            s2.processes.as_ref().unwrap()[0].cpu_status,
            Status::Initializing
        );

        // Next sample after COALESCE_FOR transitions to Ready.
        let s3 = metrics
            .observed_snapshot(t0 + COALESCE_FOR + Duration::from_millis(300))
            .await
            .unwrap()
            .processes
            .unwrap();
        assert_eq!(probe.calls(), 3);
        assert_eq!(s3.processes.as_ref().unwrap()[0].cpu_status, Status::Ready);

        // Visibility generation bump (unmap -> map) resets baseline to Initializing.
        metrics.mark_unmapped();
        metrics.mark_mapped();
        let s4 = metrics
            .observed_snapshot(t0 + COALESCE_FOR * 3)
            .await
            .unwrap()
            .processes
            .unwrap();
        assert_eq!(probe.calls(), 4);
        assert_eq!(
            s4.processes.as_ref().unwrap()[0].cpu_status,
            Status::Initializing
        );
    });

    // Hung probe times out without spawning duplicate blocked workers behind Semaphore(1).
    struct HungProbe {
        calls: std::sync::atomic::AtomicUsize,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }
    impl ProcessProbe for HungProbe {
        fn scan(
            &self,
            _deadline: Instant,
            _cancelled: &dyn Fn() -> bool,
        ) -> Result<RawProcessInventory, DataIssue> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (lock, cvar) = &*self.release;
            let mut done = lock.lock().unwrap();
            while !*done {
                done = cvar.wait(done).unwrap();
            }
            Ok(raw_inventory(vec![raw_proc(10, 100, "ok.exe", 0, 1024)]))
        }
    }
    tauri::async_runtime::block_on(async {
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let hung = Arc::new(HungProbe {
            calls: std::sync::atomic::AtomicUsize::new(0),
            release: Arc::clone(&release),
        });
        let sampler = ProcessSampler::with_probe(hung.clone());
        sampler.select(true);

        let t0 = Instant::now();
        let timed_out = sampler.sample(t0, 0).await.unwrap();
        assert_eq!(timed_out.status, Status::Unavailable);
        assert_eq!(timed_out.issue.unwrap().code, IssueCode::ReadFailed);
        assert_eq!(hung.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Second call past coalesce window immediately fails via Semaphore without spawning another worker.
        let busy = sampler
            .sample(t0 + COALESCE_FOR + Duration::from_millis(50), 0)
            .await
            .unwrap();
        assert_eq!(busy.status, Status::Unavailable);
        assert_eq!(hung.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Unblock the worker so the test exits cleanly without leaking threads.
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    });
}

#[test]
fn windows_live_host_process_sampler_observes_self_and_transitions_to_ready() {
    tauri::async_runtime::block_on(async {
        let metrics = Metrics::default();
        let self_pid = std::process::id();

        let off = metrics.observed_snapshot(Instant::now()).await.unwrap();
        assert!(off.processes.is_none());

        metrics.select_processes(true);
        let first = metrics
            .observed_snapshot(Instant::now())
            .await
            .unwrap()
            .processes
            .expect("processes snapshot present");
        assert_eq!(first.status, Status::Ready);
        assert!(
            first.issue.is_none(),
            "healthy Windows 11 host should render green Live badge, got issue {:?}",
            first.issue
        );
        let first_list = first.processes.as_ref().unwrap();
        assert!(!first_list.is_empty());
        assert!(first_list.iter().all(|p| p.pid != 0 && p.pid != 4));
        let me_first = first_list
            .iter()
            .find(|p| p.pid == self_pid)
            .expect("current test process present in Windows inventory");
        assert_eq!(me_first.cpu_status, Status::Initializing);
        assert!(me_first.memory_bytes > 0);
        assert!(me_first.id.starts_with(&format!("{self_pid}:")));

        tokio::time::sleep(Duration::from_millis(1_150)).await;
        let second = metrics
            .observed_snapshot(Instant::now())
            .await
            .unwrap()
            .processes
            .expect("second processes snapshot present");
        assert_eq!(second.status, Status::Ready);
        assert!(second.issue.is_none());
        let me_second = second
            .processes
            .as_ref()
            .unwrap()
            .iter()
            .find(|p| p.id == me_first.id)
            .expect("same (pid, starttime) identity preserved on second scan");
        assert_eq!(me_second.cpu_status, Status::Ready);
        let pct = me_second.cpu_percent.unwrap();
        assert!((0.0..=100.0).contains(&pct));

        metrics.select_processes(false);
        let cleared = metrics.observed_snapshot(Instant::now()).await.unwrap();
        assert!(cleared.processes.is_none());
    });
}
