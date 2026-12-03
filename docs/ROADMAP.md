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

No deadline is assumed. Do not implement future-phase modules as placeholders that imply operational functionality. Begin each phase with an approved implementation plan.

Phase 1 includes manual project registration. Bounded discovery and favorites are deferred.

Phase 5 reached the `v0.4.0` restore verification gate. [Linux Control Center verification](modules/06-linux.md#checkpoint-5e-verification)

Phase 6 implements saved profiles, ordered service actions, cancellation, and partial results. [Automation verification](modules/07-automation.md#verification)

Phase 7 produced the `v0.6.0` Linux preview. The tested distro and compositor combinations, plus the remaining compatibility checks, are recorded in the [Phase 7 verification](modules/08-integrations.md#verification).

Phase 8 will start after approval of its implementation plan. The Windows preview will enable features as their native adapters and security checks are verified. Podman and external application integrations (such as LifeOS/OpenDeck) remain out of scope.
