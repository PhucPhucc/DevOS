# Roadmap
Implement phases in order. Each gate requires tests and documentation updates.

| Phase | Deliverable | Exit gate |
|---|---|---|
| 0 | Tauri shell, design tokens, SQLite migrations, typed IPC, capability detection | Builds on Fedora; paths and permissions verified |
| 1 | Workspace registry, Git, launcher | Fixture and real project smoke tests |
| 2 | Read-only ports and CPU/RAM | Missing permissions handled; v0.1 usable |
| 3 | Owned services, logs, health checks, expanded monitor | Lifecycle/race/exit tests; v0.2 |
| 4 | Docker inventory then lifecycle | Socket denial and confirmation tests; v0.3 |
| 5 | Linux inventory, user services, dotfile backup | Restore verified; v0.4 |
| 6 | Profiles and sequential automation | Preview, cancellation and partial failure tests |
| 7 | Multi-distro Linux support (Debian/Ubuntu, Arch), packaging, and Wayland compositor adapters | Separate security and compatibility review across Fedora, Ubuntu/Debian, and Arch |
| 8 | Proposed native Windows preview, beginning with the shell, settings, and Workspace | Install and open as a standard user on Windows 11 x64, register a project, open it in an editor, and verify persistence after restart |
| 9 | Windows host telemetry, listening ports & Workspace attribution, and demand-gated GPU parity | Standard-user Windows 11 x64 telemetry, TCP/UDP listeners, DXGI/PDH/optional `nvidia-smi.exe` GPU verification, zero `PROCESS_VM_READ`, and NSIS smoke test |
| 10 | Windows demand-gated Process Inventory and confirmed same-user Process Signaling | Toolhelp/limited-query process inventory, zero `PROCESS_VM_READ`, parent-chain/Owned Service guards, `WM_CLOSE`/`TerminateProcess` fixtures, and NSIS smoke test |
| 11 | Windows Container Manager (Docker Desktop Named Pipe `\\.\pipe\docker_engine`) | Opt-in pinned named-pipe client, peer SID/session verification, secret-free inspection, confirmed lifecycle actions, streaming logs, and NSIS smoke test |
| 12 | Windows Owned Services, bounded in-memory logs, and SChannel loopback HTTPS health checks | Shell-free `.exe`/static runner resolution, Job-Object + IOCP supervision, `--devos-service-shim`, overlapped named-pipe logs, offline SChannel HTTPS, 3-way close gate, and NSIS smoke test |
| 13 | Windows Automation & Profiles (`/profiles`) | Cross-platform Owned Services profiles, SHA-256 preview tokens, plain-text Win32 confirmations, running-profile close gate, truthful `systemd --user` / portable DB handling, and Rust/Bun/release build gates |
| 14 | Cross-platform Host Control Center (`/linux` `Ctrl+6`), repo-wide documentation sync, and final NSIS smoke test | Shell-free Windows OS identity & Developer environment, 3-hive Registry `Uninstall` packages, read-only Windows SCM User/System services, adaptive `Windows` (`Ctrl+6`) UI with read-only portable dotfile backups, and final standard-user NSIS smoke test |

No deadline is assumed. Do not implement future-phase modules as placeholders that imply operational functionality. Begin each phase with an approved implementation plan.

Phase 1 includes manual project registration. Bounded discovery and favorites are deferred.

Phase 5 reached the `v0.4.0` restore verification gate. [Linux Control Center verification](modules/06-linux.md#checkpoint-5e-verification)

Phase 6 implements saved profiles, ordered service actions, cancellation, and partial results. [Automation verification](modules/07-automation.md#verification)

Phase 7 produced the `v0.6.0` Linux preview. The tested distro and compositor combinations, plus the remaining compatibility checks, are recorded in the [Phase 7 verification](modules/08-integrations.md#verification).

Phase 8 delivered the initial native Windows 11 x64 preview covering the shell, Protected Owner-Only NTFS Settings storage, Workspace registration (`ntfs:v1:` / `refs:v1:`) with Win32 dialogs, Job-Object-confined Git status, read-only Windows editor discovery and shell-free `.exe` launch, and standard-user NSIS packaging. Phase 9 extended the Windows 11 x64 preview with unprivileged host telemetry (CPU, RAM, Pagefile Swap, Storage capacity, PhysicalDrive Disk I/O, Network I/O, and `DWMWA_CLOAKED`/`IsIconic` visibility pausing), IPv4/IPv6 TCP/UDP listening ports with `TokenUser` SID ownership and NTFS `FILE_ID_INFO` Workspace attribution, and demand-gated GPU telemetry (DXGI, PDH English GPU Engine counters, and optional pinned `System32\nvidia-smi.exe`). Phases 10–14 completed Windows 11 x64 parity for demand-gated System Processes & confirmed same-user signaling (Phase 10), opt-in Docker Desktop named-pipe Container Manager (Phase 11), 100% shell-free Job-Object + IOCP Owned Services with bounded in-memory logs and SChannel loopback HTTPS health checks (Phase 12), Automation & Profiles (`/profiles`) targeting approved Owned Services with SHA-256 preview tokens, plain-text Win32 confirmations, running-profile close coordination, and truthful `UNAVAILABLE` handling for Linux `systemd --user` steps and portable SQLite databases (Phase 13), and the adaptive **Windows** (`Ctrl+6`) Host Control Center providing shell-free OS identity, Developer environment flags, 3-hive Registry `Uninstall` packages, read-only Windows SCM User/System services, and read-only portable dotfile backup metadata alongside the final verified standard-user NSIS installer (Phase 14), leaving only `loadAverage`, hardware `thermals`, Windows SCM service mutations, `systemd --user` execution, and Linux dotfile preview/backup/restore truthfully unavailable on Windows. See [Native Windows Preview verification](modules/09-windows.md#verification). Podman and external application integrations (such as LifeOS/OpenDeck) remain out of scope.
