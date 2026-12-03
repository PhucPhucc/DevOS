# Overview

Status: Implemented for Phase 2 checkpoint 3.

## Scope

Overview is the starting view at `/`. It summarizes Workspace, listener counts, CPU and RAM, and local settings storage. Each panel owns its loading, unavailable, partial, and error states. Unknown readings never stand in for a measured zero.

## UX

Workspace shows the registry count, **Register project**, and up to five recently registered projects. Each project opens its Workspace inspector. Listening ports shows separate TCP and UDP counts for IPv4 and IPv6. With incomplete coverage, **At least N** sums the available and partial table counts. An exact **0** requires four complete empty tables. With no usable count, the total is **Unknown**. A failed refresh keeps the last usable counts and timestamp with a **Stale** message. The counts cover DevOS’s network namespace.

CPU and RAM show the last verified reading, independently dated when necessary, with a sparkline and freshness status. Settings-storage readiness uses the SQLite capability. Recent projects sit directly below the registry count, with registration feedback below the list. The toolbar refresh and `Ctrl+R` request another read through the existing interfaces.

## Native contract and scheduling

- `list_projects({})` uses the shared Workspace cache. Registration uses the existing native picker through `register_project({})`.
- `get_listener_counts({})` uses the shared attention scheduler while Overview is mounted. It samples on entry, every 2 seconds when focused, and every 5 seconds when visible and unfocused. Hiding the page or leaving Overview stops new count reads. The native command reads socket tables without scanning process descriptors. See [Services sampling](03-services.md#sampling).
- `get_system_snapshot({})` uses the shared System monitor, history, and attention gates. The shell keeps the same scheduler active when switching between Overview and System.
- `get_capabilities({})` reports SQLite readiness through the shared settings provider.

## Checkpoint 3 verification

- The optimized build ran on Fedora 44 under nested Niri Wayland as a regular user with isolated XDG data and the default WebKit renderer. The window opened at 1180×760. Across 65 compositor captures, no white startup frame was observed. Overview used a single scroll container at 1180×760, 900×600, and 640×460. The 640×460 case used a test-process geometry override.
- Tab showed a visible focus ring. `Ctrl+K`, `↑`/`↓`, `Esc`, and `Ctrl+1` through `Ctrl+5` worked. The recent-project link opened the inspector for the registered test folder. The registration test supplied a fixture selection to the native chooser.
- At checkpoint 3, the on-demand listener count kept the available table counts visible during a test-only TCP IPv4 denial. A separate SQLite denial left CPU/RAM and sockets available. A RAM read denial retained the last verified value and the System layout.
- The observed native CPU read intervals across Overview and System were 2.000 and 2.001 seconds. Bun lint, type checking, 39 frontend tests, the frontend build, Cargo formatting, Clippy, 51 Rust tests, and the optimized Tauri build passed. Two Rust host benchmarks were marked ignored.
- At 1000×650 in nested Niri, three focused 12-second samples per view after warm-up included DevOS and its WebKit subprocesses. Median CPU was 1.16% of one core for System (1.08–1.25%) and 1.50% for Overview (1.41–1.50%). GTK logged a theme warning about `border-spacing`, and GVFS fell back to the session bus in the isolated runtime.

## Phase 2 gate verification

- The optimized build ran as a regular user under nested Niri 26.04 on Fedora 44 with WebKitGTK 2.54.2 and the default renderer. Tests used isolated XDG profiles on the reference x86_64 Intel Core i5-13450HX host.
- At 1180×760, the four Overview panel heights stayed at 316.59, 316.59, 195.08, and 195.08 px across loading, an empty registry, five projects, partial socket coverage, and stale socket and RAM readings. A recent-project link opened the correct Workspace inspector.
- The optimized restart returned to Overview with five persisted projects and the **Reduced** motion preference. Socket counts and System telemetry resumed. A separate SQLite permission denial affected Workspace and settings storage while counts and telemetry stayed available.
- A test-only TCP IPv4 denial produced **At least N**. Denying all four tables kept the last total and timestamp with **Stale** feedback. A separate RAM read denial retained the last verified RAM value. Both reads recovered after removing the denials. A native read probe observed 2.001 s and 2.000 s between focused count samples, and no Overview count reads during a 4.2 s visit to System. A scheduler test verified the visible-unfocused cadence, hidden and route-exit pauses, and count-only IPC.
- Seven warm launches reached an interactive Overview in **0.531 s median** (**0.489–0.548 s**), within the **2 s** PRD target. Timing started at process launch and ended when WebDriver confirmed that `Ctrl+K` opened the palette and focused its input. The launches reused the initialized SQLite registry with fresh isolated WebKit profiles.
- Bun lint, type checking, 41 frontend tests, the frontend build, Cargo formatting, Clippy, 51 Rust tests, and the optimized Tauri build passed. Two Rust host benchmarks were ignored by the standard suite.

### Release profiling

Each view and attention mode had three 20-second trials at 1000×650, with a fresh XDG profile for each trial and seven seconds of settling before measurement. CPU is the percentage of one core for DevOS and its WebKit web and network processes. PSS is the combined proportional set size, sampled at the start, midpoint, and end of each trial. Each range spans the three trial results. A DOM observer recorded sample timestamps, and WebDriver checked focus and visibility. GTK emitted its theme parsing warning, and GVFS used the session bus fallback in the isolated runtime.

- **Focused Overview:** CPU **2.347%** (2.347–2.448%), PSS **192.13 MiB** (192.00–193.04 MiB).
- **Visible-unfocused Overview:** CPU **0.849%** (0.849–0.899%), PSS **191.01 MiB** (190.80–191.77 MiB).
- Overview socket sample intervals were **1.993–2.005 s** focused and **4.996–5.004 s** visible-unfocused. The shared CPU telemetry intervals were **1.999–2.002 s** and **4.999–5.001 s**. See [System profiling](04-system.md#phase-2-gate-profiling) for the System view results.

### Not verified

- GNOME Wayland.
- HiDPI and fractional display scaling.
- Hardware other than the Fedora reference host.
- Flatpak and Snap packages.

## Out of scope

Predictive analytics and later-phase operational modules.
