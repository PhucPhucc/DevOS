use std::{
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

use super::*;
use tables::{AddressFamily, Coverage, Protocol};

const HEADER: &str =
    " sl local_address rem_address st tx_queue rx_queue tr tm->when retrnsmt uid timeout inode\n";

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("net")).unwrap();
    for table in ["tcp", "tcp6", "udp", "udp6"] {
        fs::write(root.path().join("net").join(table), HEADER).unwrap();
    }
    root
}

fn write_table(root: &Path, name: &str, rows: &[String]) {
    fs::write(
        root.join("net").join(name),
        format!("{HEADER}{}", rows.join("")),
    )
    .unwrap();
}

fn row(addr: IpAddr, port: u16, state: u8, uid: u32, inode: u64) -> String {
    let bytes: Vec<u8> = match addr {
        IpAddr::V4(ip) => ip.octets().to_vec(),
        IpAddr::V6(ip) => ip.octets().to_vec(),
    };
    let local = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| format!("{:08X}", u32::from_ne_bytes(*chunk)))
        .collect::<String>();
    let remote = "0".repeat(local.len());
    format!(
        "3: {local}:{port:04X} {remote}:0000 {state:02X} 00000000:00000000 00:00000000 00000000 {uid} 0 {inode}\n"
    )
}

fn tcp(port: u16, inode: u64) -> String {
    row(Ipv4Addr::LOCALHOST.into(), port, 0x0a, 1000, inode)
}

fn snapshot(root: &Path) -> ListenerSnapshot {
    tables::read(root, Instant::now() + Duration::from_secs(3)).unwrap()
}

fn scan(root: &Path, inventory: &ListenerSnapshot) -> ProcessSnapshot {
    processes::read(
        root,
        &inventory.listeners,
        &Err(IssueCode::RegistryUnavailable),
        Instant::now() + Duration::from_secs(3),
        &|| false,
    )
    .unwrap()
}

fn process(root: &Path, pid: u32, name: Option<&str>, inodes: &[u64]) {
    let root = root.join(pid.to_string());
    fs::create_dir_all(root.join("fd")).unwrap();
    if let Some(name) = name {
        fs::write(root.join("comm"), name).unwrap();
    }
    for (fd, inode) in inodes.iter().enumerate() {
        symlink(
            format!("socket:[{inode}]"),
            root.join("fd").join(fd.to_string()),
        )
        .unwrap();
    }
}

#[test]
fn parse_ipv4_ipv6_wildcards_and_protocol_states_without_collapsing_rows() {
    let dir = fixture();
    let root = dir.path();
    write_table(
        root,
        "tcp",
        &[
            tcp(8080, 50),
            tcp(8080, 51),
            row(Ipv4Addr::UNSPECIFIED.into(), 80, 0x0a, 0, 52),
            row(Ipv4Addr::LOCALHOST.into(), 40000, 1, 1000, 53),
        ],
    );
    write_table(
        root,
        "tcp6",
        &[
            row(Ipv6Addr::UNSPECIFIED.into(), 80, 0x0a, 0, 54),
            row(
                "2001:db8:1234:5678::9".parse().unwrap(),
                443,
                0x0a,
                1000,
                55,
            ),
        ],
    );
    write_table(
        root,
        "udp",
        &[
            row(Ipv4Addr::UNSPECIFIED.into(), 5353, 7, 1000, 56),
            row(Ipv4Addr::LOCALHOST.into(), 5354, 1, 1000, 57),
        ],
    );
    write_table(
        root,
        "udp6",
        &[
            row("::ffff:127.0.0.1".parse().unwrap(), 5353, 7, 1000, 58),
            row(Ipv6Addr::LOCALHOST.into(), 5354, 7, 1000, 59).replace(
                &"0".repeat(32).to_string(),
                "00000000000000000000000001000000",
            ),
        ],
    );

    let inventory = snapshot(root);
    assert!(inventory.issues.is_empty());
    assert!(
        inventory
            .tables
            .iter()
            .all(|table| table.status == Coverage::Complete)
    );
    assert_eq!(inventory.listeners.len(), 7);
    let wildcards: Vec<_> = inventory
        .listeners
        .iter()
        .filter(|row| row.is_wildcard)
        .map(|row| {
            (
                row.protocol,
                row.address_family,
                row.local_address.to_string(),
            )
        })
        .collect();
    assert_eq!(
        wildcards,
        [
            (Protocol::Tcp, AddressFamily::Ipv4, "0.0.0.0".into()),
            (Protocol::Tcp, AddressFamily::Ipv6, "::".into()),
            (Protocol::Udp, AddressFamily::Ipv4, "0.0.0.0".into()),
        ]
    );
    let same_endpoint: Vec<_> = inventory
        .listeners
        .iter()
        .filter(|row| row.local_port == 8080)
        .collect();
    assert_ne!(same_endpoint[0].id, same_endpoint[1].id);
    assert!(
        inventory
            .listeners
            .iter()
            .any(|row| row.local_address.to_string() == "2001:db8:1234:5678::9")
    );
    assert!(
        inventory
            .listeners
            .iter()
            .any(|row| row.local_address.to_string() == "::ffff:127.0.0.1")
    );
}

#[test]
fn partial_missing_denied_and_malformed_sources_keep_good_rows_and_never_claim_empty() {
    let dir = fixture();
    let root = dir.path();
    write_table(
        root,
        "tcp",
        &[
            tcp(8080, 50),
            "malformed row\n".into(),
            tcp(8081, 60).replace("1000 0 60", "? 0 ?"),
        ],
    );
    fs::remove_file(root.join("net/tcp6")).unwrap();
    fs::write(root.join("net/udp6"), "invalid header\n").unwrap();
    let no_access = root.join("net/udp");
    fs::set_permissions(&no_access, fs::Permissions::from_mode(0o000)).unwrap();
    let inventory = snapshot(root);
    fs::set_permissions(&no_access, fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(inventory.tables[0].status, Coverage::Partial);
    assert_eq!(inventory.tables[0].observed_count, Some(2));
    assert_eq!(inventory.tables[1].status, Coverage::Unavailable);
    assert_eq!(inventory.tables[1].observed_count, None);
    assert_eq!(inventory.tables[3].status, Coverage::Unavailable);
    assert!(
        inventory
            .issues
            .iter()
            .any(|issue| issue.source == Source::Tcp6 && issue.code == IssueCode::SourceMissing)
    );
    if rustix::process::geteuid().as_raw() != 0 {
        assert_eq!(inventory.tables[2].status, Coverage::Unavailable);
        assert!(
            inventory
                .issues
                .iter()
                .any(|issue| issue.source == Source::Udp4
                    && issue.code == IssueCode::PermissionDenied)
        );
    }
    assert_eq!(
        IssueCode::from_io(io::ErrorKind::PermissionDenied.into()),
        IssueCode::PermissionDenied
    );
    assert!(inventory.listeners.iter().any(|row| row.owner_uid.is_none()
        && row.owner_issue.is_some()
        && row.socket_identity_issue.is_some()));
    let counts = serde_json::to_value(inventory.counts()).unwrap();
    assert!(counts.get("listeners").is_none());
    assert!(counts.get("processes").is_none());
}

#[test]
fn process_attribution_uses_only_comm_and_marks_shared_or_unseen_sockets() {
    let dir = fixture();
    let root = dir.path();
    write_table(
        root,
        "tcp",
        &[tcp(8080, 50), tcp(8081, 51), tcp(8082, 52), tcp(8083, 53)],
    );
    process(root, 100, Some("server\u{202e}\n"), &[50, 50, 51]);
    process(root, 101, Some("second"), &[51]);
    process(root, 102, None, &[52]);
    fs::write(root.join("100/cmdline"), "secret-command").unwrap();
    fs::write(root.join("100/environ"), "secret-env").unwrap();

    let inventory = snapshot(root);
    assert_eq!(inventory.listeners.len(), 4);
    let attribution = scan(root, &inventory);
    let rows = &attribution.processes;
    assert_eq!(rows[0].process_name.as_deref(), Some("server"));
    assert_eq!(rows[0].pid, Some(100));
    assert_eq!(rows[1].pid, None);
    assert_eq!(rows[1].issue, Some(IssueCode::MultipleProcesses));
    assert_eq!(rows[2].pid, Some(102));
    assert_eq!(rows[2].process_name, None);
    assert_eq!(rows[2].issue, Some(IssueCode::ProcessExited));
    assert_eq!(rows[3].issue, Some(IssueCode::ProcessNotVisible));
    assert!(
        !serde_json::to_string(&attribution)
            .unwrap()
            .contains("secret")
    );
}

#[test]
fn reused_port_and_pid_cannot_reuse_the_old_process_attribution() {
    let dir = fixture();
    let root = dir.path();
    write_table(root, "tcp", &[tcp(8080, 50)]);
    process(root, 100, Some("first"), &[50]);
    let old = snapshot(root);
    let attribution = scan(root, &old);
    fs::remove_dir_all(root.join("100")).unwrap();
    write_table(root, "tcp", &[tcp(8080, 51)]);
    process(root, 100, Some("replacement"), &[51]);

    let current = snapshot(root);
    assert_ne!(current.listeners[0].id, attribution.processes[0].id);
    assert!(scan(root, &old).processes[0].pid.is_none());
    let new_attribution = scan(root, &current);
    assert_eq!(new_attribution.processes[0].pid, Some(100));
    assert_eq!(
        new_attribution.processes[0].process_name.as_deref(),
        Some("replacement")
    );
}

#[test]
fn table_byte_and_row_limits_and_scan_deadlines_are_typed() {
    let dir = fixture();
    let root = dir.path();
    let rows = (1..=1100)
        .map(|port| tcp(port, u64::from(port)))
        .collect::<Vec<_>>();
    write_table(root, "tcp", &rows);
    fs::write(
        root.join("net/tcp6"),
        format!("{HEADER}{}", "x".repeat(1_050_000)),
    )
    .unwrap();
    let inventory = snapshot(root);
    assert_eq!(inventory.listeners.len(), 1_024);
    assert_eq!(inventory.tables[0].status, Coverage::Partial);
    assert_eq!(inventory.tables[1].status, Coverage::Unavailable);
    assert!(
        inventory
            .issues
            .iter()
            .any(|issue| issue.source == Source::Tcp4
                && issue.code == IssueCode::LimitReached
                && issue.affected_count == 76)
    );
    assert!(
        inventory
            .issues
            .iter()
            .any(|issue| issue.source == Source::Tcp6 && issue.code == IssueCode::LimitReached)
    );

    for (cancelled, issue) in [(false, IssueCode::Timeout), (true, IssueCode::Paused)] {
        let attribution = processes::read(
            root,
            &inventory.listeners,
            &Err(IssueCode::RegistryUnavailable),
            Instant::now(),
            &|| cancelled,
        )
        .unwrap();
        assert_eq!(attribution.processes.len(), 1_024);
        assert_eq!(attribution.issues[0].code, issue);
        assert!(
            attribution
                .processes
                .iter()
                .all(|row| row.pid.is_none() && row.issue == Some(issue))
        );
    }
}

#[test]
#[ignore = "Run explicitly as the regular user in the reference machine's network namespace."]
fn reference_machine_listener_cost() {
    let root = Path::new("/proc");
    let mut counts = Vec::new();
    let mut attribution = Vec::new();
    let mut issues = Vec::new();
    for _ in 0..25 {
        let (counts_time, inventory) =
            cost(|| tables::read(root, Instant::now() + TABLE_BUDGET).unwrap());
        let (attribution_time, scan) = cost(|| {
            processes::read(
                root,
                &inventory.listeners,
                &Err(IssueCode::RegistryUnavailable),
                Instant::now() + SCAN_BUDGET,
                &|| false,
            )
            .unwrap()
        });
        counts.push(counts_time);
        attribution.push(attribution_time);
        issues.extend(scan.issues.iter().map(|issue| issue.code));
        std::thread::sleep(Duration::from_millis(50));
    }
    println!(
        "MEASUREMENTS {}",
        serde_json::json!({
            "counts": counts, "attribution": attribution, "issues": issues,
        })
    );

    let before = snapshot(root);
    let owners = scan(root, &before);
    for args in [
        &["-ltnup"][..],
        &["-ltnup", "-e"],
        &["-4", "-ltnup"],
        &["-6", "-ltnup"],
    ] {
        let output = std::process::Command::new("ss")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("Cannot open netlink socket"));
        println!(
            "SS {}",
            serde_json::json!({ "args": args, "rows": String::from_utf8(output.stdout).unwrap() })
        );
    }
    let after = snapshot(root);
    println!(
        "INVENTORY {}",
        serde_json::json!({ "before": before, "after": after, "owners": owners })
    );
}

fn cost<T>(read: impl FnOnce() -> T) -> ((f64, f64), T) {
    let wall = Instant::now();
    let cpu = thread_cpu();
    let result = read();
    (
        (
            wall.elapsed().as_secs_f64() * 1_000.0,
            (thread_cpu() - cpu).as_secs_f64() * 1_000.0,
        ),
        result,
    )
}

fn thread_cpu() -> Duration {
    cpu_time(libc::CLOCK_THREAD_CPUTIME_ID)
}

fn cpu_time(clock: libc::clockid_t) -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes to the local timespec and does not retain it.
    assert_eq!(unsafe { libc::clock_gettime(clock, &mut time) }, 0);
    Duration::new(
        time.tv_sec.try_into().unwrap(),
        time.tv_nsec.try_into().unwrap(),
    )
}

fn project_registry(root: &Path, project: &Path) -> SettingsRepository {
    async_runtime::block_on(async {
        let storage = SettingsRepository::open(root).await.unwrap();
        storage
            .projects()
            .register(project.to_owned())
            .await
            .unwrap();
        storage
    })
}

#[test]
fn project_attribution_distinguishes_inside_outside_and_a_replaced_root() {
    let dir = fixture();
    let root = dir.path();
    let project = root.join("registered-project");
    let child = project.join("inside");
    let outside = root.join("registered-project-sibling");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir(&outside).unwrap();
    let storage = project_registry(&root.join("registry"), &project);
    let projects = async_runtime::block_on(load_projects(Some(&storage)));
    let project_id = projects.as_ref().unwrap()[0].id();

    let uid = rustix::process::geteuid().as_raw();
    write_table(
        root,
        "tcp",
        &[
            row(Ipv4Addr::LOCALHOST.into(), 3_000, 0x0a, uid, 50),
            row(Ipv4Addr::LOCALHOST.into(), 8_000, 0x0a, uid, 51),
        ],
    );
    let inside_alias = root.join("inside-alias");
    let outside_alias = project.join("outside-alias");
    symlink(&child, &inside_alias).unwrap();
    symlink(&outside, &outside_alias).unwrap();
    for (pid, alias, inode) in [(100, inside_alias, 50), (101, outside_alias, 51)] {
        process(root, pid, Some("listener"), &[inode]);
        // The kernel reports the actual destination when a process entered via a symlink.
        symlink(
            fs::canonicalize(alias).unwrap(),
            root.join(pid.to_string()).join("cwd"),
        )
        .unwrap();
    }

    let inventory = snapshot(root);
    let read = || {
        processes::read(
            root,
            &inventory.listeners,
            &projects,
            Instant::now() + Duration::from_secs(3),
            &|| false,
        )
        .unwrap()
    };
    let values = read();
    assert_eq!(values.processes[0].project_id.as_deref(), Some(project_id));
    assert_eq!(values.processes[0].project_match_reason, None);
    assert_eq!(values.processes[1].project_id, None);
    assert_eq!(
        values.processes[1].project_match_reason,
        Some(IssueCode::OutsideRegisteredProjects)
    );
    assert!(
        !serde_json::to_string(&values)
            .unwrap()
            .contains("registered-project")
    );
    let dto = serde_json::to_value(&inventory).unwrap();
    assert_eq!(dto["listeners"][0]["inode"], "50");
    assert_eq!(dto["listeners"][0]["ownerScope"], "mine");

    fs::rename(&project, root.join("former-project")).unwrap();
    assert_eq!(
        read().processes[0].project_match_reason,
        Some(IssueCode::ProjectRootUnavailable)
    );
    fs::create_dir_all(&child).unwrap();
    let replaced = read();
    assert_eq!(replaced.processes[0].project_id, None);
    assert_eq!(
        replaced.processes[0].project_match_reason,
        Some(IssueCode::ProjectRootUnavailable)
    );
}

#[test]
fn cwd_disappearance_and_chdir_between_reads_do_not_assign_a_project() {
    use std::os::unix::ffi::OsStrExt;
    let dir = fixture();
    let root = dir.path();
    let project = root.join("project");
    let other = root.join("elsewhere");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&other).unwrap();
    let storage = project_registry(&root.join("registry"), &project);
    let projects = async_runtime::block_on(load_projects(Some(&storage))).unwrap();
    process(root, 200, None, &[]);
    let process = fs::File::open(root.join("200")).unwrap();
    let link = root.join("200/cwd");
    symlink(&project, &link).unwrap();
    let sampled_target = fs::read_link(&link).unwrap();
    let target = sampled_target.as_os_str().as_bytes();
    assert_eq!(
        projects::match_project(&process, target, &projects).unwrap(),
        projects[0].id()
    );

    fs::remove_file(&link).unwrap();
    assert_eq!(
        projects::match_project(&process, target, &projects),
        Err(IssueCode::ProcessExited)
    );
    symlink(&other, &link).unwrap();
    assert_eq!(
        projects::match_project(&process, target, &projects),
        Err(IssueCode::CwdUnavailable)
    );
}

#[test]
#[ignore = "Run explicitly as a regular user on the host to sample the real process tree."]
fn reference_machine_project_attribution_cost() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = std::env::current_dir().unwrap();
    let storage = project_registry(&dir.path().join("registry"), &workspace);
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let root = Path::new("/proc");
    let mut results = Vec::new();
    for index in 0..26 {
        let inventory = snapshot(root);
        let baseline = || process_cost(|| scan(root, &inventory));
        let enriched = || {
            process_cost(|| {
                let (registry_wall, registry_cpu, projects) =
                    process_cost(|| async_runtime::block_on(load_projects(Some(&storage))));
                let lookup = processes::read(
                    root,
                    &inventory.listeners,
                    &projects,
                    Instant::now() + SCAN_BUDGET,
                    &|| false,
                )
                .unwrap();
                (lookup, projects, registry_wall, registry_cpu)
            })
        };
        // Alternate order so the same path does not always get warmer procfs caches.
        let (plain, with_project) = if index % 2 == 0 {
            (baseline(), enriched())
        } else {
            let with_project = enriched();
            (baseline(), with_project)
        };
        let (baseline_ms, baseline_cpu_ms, baseline) = plain;
        let (complete_ms, complete_cpu_ms, (lookup, projects, registry_wall, registry_cpu)) =
            with_project;

        let fixture = inventory
            .listeners
            .iter()
            .find(|row| row.local_port == port)
            .unwrap();
        let before = baseline
            .processes
            .iter()
            .find(|process| process.id == fixture.id)
            .unwrap();
        let after = lookup
            .processes
            .iter()
            .find(|process| process.id == fixture.id)
            .unwrap();
        assert_eq!(before.pid, Some(std::process::id()));
        assert_eq!(
            after.project_id.as_deref(),
            Some(projects.as_ref().unwrap()[0].id())
        );
        results.push([
            baseline_ms,
            complete_ms,
            baseline_cpu_ms,
            complete_cpu_ms,
            registry_wall,
            registry_cpu,
        ]);
        std::thread::sleep(Duration::from_millis(35));
    }
    println!(
        "PROJECT_ATTRIBUTION_TIMES {}",
        serde_json::to_string(&results).unwrap()
    );
}

fn process_cost<T>(work: impl FnOnce() -> T) -> (f64, f64, T) {
    let wall = Instant::now();
    let cpu = cpu_time(libc::CLOCK_PROCESS_CPUTIME_ID);
    let result = work();
    (
        wall.elapsed().as_secs_f64() * 1_000.0,
        (cpu_time(libc::CLOCK_PROCESS_CPUTIME_ID) - cpu).as_secs_f64() * 1_000.0,
        result,
    )
}
