# System Monitor

Status: Phase 3 Checkpoint 3e implemented (expanded host telemetry alongside the Phase 2 two-second focused cadence).

## Scope
CPU and RAM KPIs and bounded history, plus swap, load average, local storage capacity (`/` and `$HOME` with Btrfs pool deduplication), whole-disk I/O rates, non-loopback network RX/TX rates, and hardware thermal sensors; sample only as needed. Read-only process inventory remains deferred to a later phase.

## UX
System places aggregate CPU and used, available, and total RAM above two SVG history panes, followed by a `2×2` subsystem grid (**Swap & Load**, **Storage & Disk I/O**, **Network**, and **Thermal Sensors**) inside `.route-content`'s single scroll container. The chart panes sit side by side at `1024px` or wider, the subsystem cards sit two across at `720px` or wider, and KPI summaries stack below `641px`. Each chart pane has a 0–100% scale and a 28px status footer; each subsystem card uses `contain: layout paint`, `React.memo`, static CSP-safe SVG capacity bars without animation, and a fixed status/timestamp footer. The toolbar shows the sampling cadence and `Ctrl+R` requests a refresh through the existing scheduler.

Initial delta-based reads (**CPU**, **Disk I/O**, and **Network**) — as well as device-set additions or replacements where newly counted disks or interfaces do not yet have a baseline — display **Sampling CPU** or **Collecting baseline…** (`status: 'initializing'`) rather than faking `0`. Unconfigured swap (`SwapTotal == 0`) displays **Not configured · 0 B swap space**; missing thermal chips display **No readable hardware thermal sensors exposed** (`Unavailable`, never `0 °C`); loopback-only or all-down network namespaces display **No active non-loopback network interfaces.** (`Unavailable`, never `Ready` with `0 B/s`). A failed read keeps each subsystem's previous verified value and UTC timestamp with a **Stale** label, or shows **Unavailable** if no verified value exists. Missing or interrupted samples break both the CPU/RAM chart line and its filled area.

## Native contract
`get_system_snapshot({})` returns `sampledAt` in UTC alongside eight independently typed subsystems: `cpu`, `memory`, `swap`, `loadAverage`, `storage`, `diskIo`, `network`, and `thermals`. Each subsystem carries its own `status` (`ready`, `initializing`, `notConfigured` for `swap`, or `unavailable`), nullable values clamped to `MAX_SAFE_INTEGER`, and typed `DataIssue` (`SOURCE_MISSING`, `PERMISSION_DENIED`, `READ_FAILED`, `MALFORMED_DATA`, `COUNTERS_RESET`, `NO_CPU_DELTA`, `NO_TIME_DELTA`, `LIMIT_REACHED`, `UNSUPPORTED_FS`). Tauri grants `allow-get-system-snapshot` to the local `main` webview; Rust accepts only an empty object. Process inventory is planned for a later phase.

## Data and dependencies
Rust reads the aggregate CPU line and `cpu[0-9]+` core count from `/proc/stat` (falling back to `sysconf(_SC_NPROCESSORS_ONLN)`), decoupled `MemTotal`/`MemAvailable` and `SwapTotal`/`SwapFree` from a single `/proc/meminfo` read, `1m`/`5m`/`15m` run-queue averages from `/proc/loadavg`, local filesystem capacity on `/` and `$HOME` by pre-classifying bounded `/proc/self/mountinfo` (`256 KiB` cap, octal unescaping, `" - "` optional-tag separator, last-entry overmount precedence, and whole-component ancestor checks rejecting `nfs*`, `cifs`/`smb*`, `fuse*`, `autofs`, `ceph`, `9p`, `afs`, `ncpfs`, `coda`, `glusterfs`, `lustre`, `sshfs`, and `rclone` with `UNSUPPORTED_FS` before touching VFS or exposing `$HOME`/`mountinfo` paths) followed by a stepwise symlink-safe `O_PATH | O_NOFOLLOW | O_CLOEXEC` walk (`<= 40` hops) + `fstat` + `fstatfs` (keeping magic-number checks as defense-in-depth and opening `"."` with `O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW` only on Btrfs to deduplicate `/` and `/home` subvolumes sharing a `BTRFS_IOC_FS_INFO` `fsid` into `Root & Home`), whole-disk sector counters from `/proc/diskstats` filtered against `/sys/block/<dev>` leaf devices (excluding partitions, `loop*`/`ram*`/`zram*`/`sr*`/`fd*`/`nbd*`/`mtdblock*`, and stacked `dm-*`/`md*` devices with non-empty `slaves/`), non-loopback interface byte counters from `/proc/net/dev` filtered against `/sys/class/net/<iface>` operational state (`flags & IFF_UP != 0` and `operstate` in `"up" | "unknown"`, propagating `/sys/class/net` metadata/permission errors, preferring active `/sys/class/net/<iface>/device` hardware NICs while falling back to active tunnels such as `wg0`/`tun0` when all hardware NICs are down, returning `SOURCE_MISSING` when zero active non-loopback interfaces exist, and never serializing interface names), and curated per-chip temperatures from `/sys/class/hwmon/hwmon*` (following `hwmon*` class symlinks while enforcing `O_NOFOLLOW | O_NONBLOCK` on leaf attributes). One Rust `SamplingState` owns the CPU, per-device Disk I/O, and per-interface Network baselines, holding its mutex strictly for microsecond in-memory coalesce/cache checks and monotonic baseline updates (never across blocking I/O), coalescing concurrent in-flight callers and completed snapshots within the `1s` coalesce window, and isolating storage behind a 1-permit `Semaphore` and `150ms` sub-deadline so a wedged mount degrades only `storage` (`READ_FAILED`) without spawning extra blocked threads or halting `Overview` / `/system` CPU and RAM updates. Changing focus keeps baselines; unmapping the webview or exceeding `12s` between samples resets all three baselines.

The shell owns one scheduler and one TanStack Query cache entry (`Overview` consumes `cpu` and `memory` unchanged while `/system` renders all eight subsystems). System samples about every two seconds while focused and every five seconds while WebKit reports visible without focus. Startup-hidden and WebKit-hidden states start zero new adapter reads. Pausing clears scheduled work and discards results from the previous active interval. The cache retains up to 60 CPU/RAM history points and independent last-verified `TimedReading` slots per subsystem in memory.

On Niri, sampling continues at the unfocused cadence when the window moves off-screen and WebKit still reports it as visible. This keeps a visible second-screen monitor current while focus is in another app. Compositor-aware visibility belongs to Phase 7.

## Acceptance criteria
Units and timestamps correct; first CPU sample handled; unavailable sensors not zero; bounded history. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Checkpoint 1 verification

- On the active Fedora 44 session with Niri 26.04 and WebKitGTK 2.54.2, a temporary probe on the Phase 1 executable recorded `hidden` before startup reveal. Both a workspace switch and an off-screen column left WebKit reporting `visible` and receiving animation frames. Focus dropped on both transitions. GTK's minimize request left the test window mapped and focused on this setup. The probe used isolated XDG profiles.
- On the same real session with isolated profiles, the optimized checkpoint 1 build started sampling after mapping and receiving focus. Six uninterrupted intervals were 1.999–2.002 seconds. There were zero new reads during the tested 4.2-second workspace and off-screen intervals, or after navigating to Foundation. Returning reset the CPU baseline. That checkpoint's focus gate also paused a visible DevOS window when another app had focus.
- An injected RAM permission denial kept the last RAM value and its timestamp marked stale while CPU remained current. RAM recovered on the next successful read. At a 900-pixel window width the value, detail, chart, feedback, and timestamp slots kept the same bounds across 12 recorded states, including loading, sampling, pause, and denial. Restarting with the same test profile took a fresh baseline and resumed CPU updates on the second sample.
- Cargo formatting, Clippy, and 43 tests passed. Bun lint, type checking, 23 tests, and the frontend build passed. `bun run tauri build --no-bundle` produced the optimized binary. GNOME Wayland verification is pending.

## Checkpoint 2b-1 verification

The optimized build ran on the real Fedora 44 Niri 26.04 session with WebKitGTK 2.54.2 and isolated XDG profiles. CPU is the combined user and kernel time of DevOS and its WebKit web and network processes, expressed as a percentage of one core. Memory is the median total PSS across those processes. Each adapter start reads `/proc/stat` and `/proc/meminfo` once.

- **Focused** · 10 starts in 20.03 seconds, or 29.96 per minute. Intervals were 1.998–2.002 seconds. CPU averaged **1.65% of one core** and memory was **221.19 MiB PSS**. This was a stable repeat after the first focused trial lost focus.
- **On-screen and unfocused** · 6 starts in 30.03 seconds, or 11.99 per minute. CPU averaged **0.50%** and memory was **225.44 MiB PSS**.
- **Off-screen on another Niri workspace, WebKit visible** · 6 starts in 30.02 seconds, or 11.99 per minute. CPU averaged **0.57%** and memory was **226.94 MiB PSS**.
- **WebKit hidden** · 0 starts in 30.02 seconds. CPU averaged **0.07%** and memory was **227.29 MiB PSS**. Before the initial window reveal there were also zero starts. Sampling resumed when the window was shown again.

The focused run exceeded the roughly 1% idle CPU budget. The DevOS process used 0.30% and the WebKit web process used 1.35% during that run. The checkpoint stopped for review at this performance gate.

Cargo formatting, Clippy, and 49 automated tests passed. Bun lint, type checking, 29 tests, the frontend build, and the optimized Tauri build passed.

### Focused WebKit profiling pass

The WebKit Inspector Timeline and diagnostic render counters captured three automatic samples on `/system`. System rendered six times. Both cards and both chart functions rendered on request start and again on response. The DOM recorded six `aria-busy` changes and six SVG path changes. WebKit recorded three viewport-sized layouts, six main-column paints, and three composite events. The animation events and active animation count were both zero.

The scoped update reserves the busy indicator for manual refresh, memoizes charts for unchanged history, and contains each card's layout and paint. The native sampling cadence and typed IPC contract are the same.

Three separate isolated XDG profiles ran the optimized build on the real Niri session, with `/system` open for all four modes. Each accepted run measured about 20 seconds. CPU is percent of one core and memory is total PSS for DevOS and its WebKit children. Figures are median (minimum–maximum).

- **Focused** · CPU **1.05% (1.00–1.45%)**, memory **223.16 MiB (222.86–224.44)**, **29.96 starts/min (29.96–29.97)**.
- **On-screen and unfocused** · CPU **0.45% (0.40–0.55%)**, memory **224.11 MiB (223.62–224.52)**, **11.98 starts/min (11.98–11.98)**.
- **Off-screen, WebKit visible** · CPU **0.45% (0.45–0.50%)**, memory **223.93 MiB (223.74–224.17)**, **11.98 starts/min (11.98–11.99)**.
- **WebKit hidden** · CPU **0.05% (0.05–0.20%)**, memory **223.76 MiB (223.47–223.90)**, **0 starts/min (0–0)**.

The measured focused cost is accepted to retain the two-second cadence. The earlier roughly 1% figure was an estimate. In two additional focused process-accounting slices inside the repeats, the WebKit web process used 0.67–0.92% of one core, DevOS used 0.33%, and the WebKit network process recorded zero CPU ticks. The trace identifies layout, paint, and compositing during visible updates, alongside the React and SVG work. The single profiling pass ended here.

## Desktop workbench Slice 4 verification

Renderer tests verified fixed value, timestamp, status, and history slots across 14 telemetry states. They also verified separate SVG area paths across missing and interrupted samples. The optimized Fedora 44 Niri Wayland build displayed two chart columns at 1280×800 and stacked them at 900×600 and 640×460. A test-only RAM read denial kept the last verified reading and chart geometry. The smallest viewport used a test-process geometry override.

The same smoke test exercised the command palette before and after loading the Workspace cache, project registration through a test folder-picker substitute, selection of the cached project in its inspector, toolbar refresh, and Reduced Motion persistence across restart.

The active-session CPU trials lost focus and were discarded. In nested Niri at 1000×650, two focused 12-second samples per build included DevOS and its WebKit subprocesses. The new telemetry view used 1.25% and 1.33% of one core. The previous telemetry view used 1.41% and 1.58% under the same conditions. The small sample covers this setup and viewport.

## Phase 2 gate profiling

The optimized Fedora 44 Niri Wayland build ran at 1000×650 using the [same 20-second trials and isolated XDG profiles as Overview](01-overview.md#release-profiling). Each median and range contains three independent runs and includes DevOS and the WebKit web and network processes.

- **Focused System:** CPU **1.348%** of one core (1.249–1.448%), PSS **194.52 MiB** (194.50–194.58 MiB). Sample intervals were 2.000–2.001 s.
- **Visible-unfocused System:** CPU **0.649%** of one core (0.599–0.699%), PSS **194.48 MiB** (193.19–194.72 MiB). Sample intervals were 4.999–5.001 s.

During the optimized smoke test, a test-only RAM read denial on Overview left the last verified RAM value and panel bounds intact. RAM recovered after lifting the denial. See the [Phase 2 gate checks](01-overview.md#phase-2-gate-verification) for restart and quality results.

## Checkpoint 3e verification

- Automated Rust fixture and failure-path tests (`src-tauri/src/metrics/tests.rs` and `src-tauri/tests/settings_ipc.rs`) verified decoupled `/proc/meminfo` RAM and swap parsing (`SwapTotal == 0` -> `notConfigured` vs active swap vs missing swap lines keeping RAM `ready`), `/proc/loadavg` validation and core counts, Btrfs shared-pool deduplication (`Root & Home` when `fsid` matches) vs distinct `/home` mounts, `/proc/self/mountinfo` pre-classification and stepwise `O_PATH | O_NOFOLLOW` symlink resolution (octal escapes, optional peer-group tags before `" - "`, overmount precedence, Fedora Atomic `/home -> var/home` traversal, pre-`open` rejection of remote/FUSE/autofs targets and symlink escapes with `UNSUPPORTED_FS` without exposing `$HOME` paths, and fail-closed `mountinfo` validation), lock-free `SamplingState` sampling and 1-permit `150ms` hung-storage isolation (keeping `Metrics::state` unlocked during I/O, spawning zero extra blocked storage threads while wedged, keeping live CPU and RAM advancing, and recovering automatically once unblocked), whole-disk `/proc/diskstats` leaf filtering (excluding partitions, `zram*`, and stacked `dm-*` slaves, returning `SOURCE_MISSING` when zero leaf disks exist, and handling `initializing` -> `ready`, `0 B/s` idle deltas, `NO_TIME_DELTA`, `COUNTERS_RESET`, and `>12s` baseline resets), `/proc/net/dev` active-interface filtering (`IFF_UP` + `operstate` in `"up" | "unknown"`, active-tunnel fallback when physical NICs are down, `/sys/class/net` permission-denial propagation, `SOURCE_MISSING` when all non-loopback interfaces are inactive or `lo`-only, and zero interface-name leakage), and `/sys/class/hwmon` class-symlink traversal with leaf `O_NOFOLLOW`, dead-zone filtering, bidi label escaping, and `SOURCE_MISSING` when no valid thermal inputs exist.
- Automated renderer and scheduler tests (`tests/system-ui.test.tsx`, `tests/ipc.test.ts`, and `tests/overview-ui.test.tsx`) verified Phase 2 CPU/RAM slot preservation across 14 states, `Collecting baseline…` -> `ready` rate transitions without adding SVG history charts, unconfigured swap, Btrfs shared vs distinct storage mounts with partial `$HOME` warnings, zero-device disk and loopback-only network states, missing vs bidi-escaped thermal sensors, independent per-subsystem **Stale** retention with UTC timestamps, `[data-motion='reduced']` static rendering, and untouched `Overview` behavior.
- In release mode on the Fedora 44 x86_64 reference host (`cargo test --release --manifest-path src-tauri/Cargo.toml reference_machine_system_snapshot_cost -- --ignored --nocapture`, 25 consecutive reads), `Procfs::default().read()` + `SamplingState::record(...)` measured **3.25 ms median thread CPU** (**4.38 ms p95**, **4.82 ms max**, or **0.16% of one core** at the 2 s focused cadence) and **97.73 ms median wall time** (**165.38 ms p95**, dominated by kernel SMBus/EC hardware thermal reads inside `spawn_blocking` and within the 500 ms command deadline), reading 16 logical cores, 27.1 GiB RAM, 8.0 GiB swap, 2 leaf NVMe disks, and 7 curated hardware thermal sensors (`CPU`, `NVMe 1`, `NVMe 2`, `Memory 1`, `Memory 2`, `Wi-Fi`, `Chassis`).
- Interactive Wayland compositor layout and live WebKitGTK paint profiling for the Checkpoint 3e subsystem cards were not executed inside the CLI sandbox; GNOME Wayland and HiDPI scaling remain unverified.

## Out of scope
GPU tuning, arbitrary termination. Do not implement later-phase behavior without approval.
