# Overview

Status: Implemented for Phase 2 checkpoint 3.

## Scope

Overview is the starting view at `/`. It summarizes Workspace, listener counts, CPU and RAM, and local settings storage. Each panel owns its loading, unavailable, partial, and error states. Unknown readings never stand in for a measured zero.

## UX

Workspace shows the registry count, **Register project**, and up to five recently registered projects. Each project opens its Workspace inspector. Listening ports shows separate TCP and UDP counts for IPv4 and IPv6. A partial table can show an observed count, while the total stays **Unknown** unless all four tables are complete. The timestamp and notice refer to DevOS’s network namespace.

CPU and RAM show the last verified reading, independently dated when necessary, with a sparkline and freshness status. Settings-storage readiness uses the SQLite capability. The toolbar refresh and `Ctrl+R` request another read through the existing interfaces.

## Native contract and scheduling

- `list_projects({})` uses the shared Workspace cache. Registration uses the existing native picker through `register_project({})`.
- `get_listener_counts({})` reads socket-table counts on route entry and explicit refresh. It does not scan process descriptors. See [Services sampling](03-services.md#sampling).
- `get_system_snapshot({})` uses the shared System monitor, history, and attention gates. The shell keeps the same scheduler active when switching between Overview and System.
- `get_capabilities({})` reports SQLite readiness through the shared settings provider.

## Checkpoint 3 verification

- The optimized build ran on Fedora 44 under nested Niri Wayland as a regular user with isolated XDG data and the default WebKit renderer. The window opened at 1180×760. Across 65 compositor captures, no white startup frame was observed. Overview used a single scroll container at 1180×760, 900×600, and 640×460. The 640×460 case used a test-process geometry override.
- Tab showed a visible focus ring. `Ctrl+K`, `↑`/`↓`, `Esc`, and `Ctrl+1` through `Ctrl+5` worked. The recent-project link opened the inspector for the registered test folder. The registration test supplied a fixture selection to the native chooser.
- The Overview listener count stayed on demand. A test-only TCP IPv4 denial left the aggregate **Unknown** and kept available table counts visible. A separate SQLite denial left CPU/RAM and sockets available. A RAM read denial retained the last verified value and the System layout.
- The observed native CPU read intervals across Overview and System were 2.000 and 2.001 seconds. Bun lint, type checking, 39 frontend tests, the frontend build, Cargo formatting, Clippy, 51 Rust tests, and the optimized Tauri build passed. Two Rust host benchmarks were marked ignored.
- At 1000×650 in nested Niri, three focused 12-second samples per view after warm-up included DevOS and its WebKit subprocesses. Median CPU was 1.16% of one core for System (1.08–1.25%) and 1.50% for Overview (1.41–1.50%). GTK logged a theme warning about `border-spacing`, and GVFS fell back to the session bus in the isolated runtime.

## Out of scope

Predictive analytics and later-phase operational modules.
