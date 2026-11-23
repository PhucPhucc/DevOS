# System Monitor

Status: Phase 2 checkpoint 2b-1 accepted. System keeps the two-second focused cadence.

## Scope
CPU/RAM first; later disk, network, sensors and read-only process inventory; sample only as needed.

## UX
System places aggregate CPU and used, available, and total RAM above two SVG history panes. The panes sit side by side at a viewport of 1024px or wider and stack at smaller widths. Each pane has a 0–100% scale and a 28px status footer. The toolbar shows the sampling cadence and `Ctrl+R` requests a refresh through the existing scheduler.

The initial CPU read displays **Sampling CPU**. A failed read keeps the previous verified value and UTC timestamp with a **Stale** label, or shows **Unknown** if no verified value exists. Missing or interrupted samples break both the chart line and its filled area.

## Native contract
`get_system_snapshot({})` returns `sampledAt` in UTC, CPU usage in percent with its interval in milliseconds, and RAM in bytes. CPU and RAM have independent status and nullable values with typed issues. Tauri grants `allow-get-system-snapshot` to the local `main` webview. Rust accepts only an empty object. Process inventory is planned for a later phase.

## Data and dependencies
Rust reads the aggregate line from `/proc/stat` and `MemTotal` and `MemAvailable` from `/proc/meminfo`. One Rust sampler owns the CPU baseline. It serializes reads and shares the completed sample across overlapping requests. Changing focus keeps the baseline. Unmapping the webview or going more than 12 seconds between samples resets it.

The shell owns one scheduler and one TanStack Query cache entry. System samples about every two seconds while focused and every five seconds while WebKit reports visible without focus. Startup-hidden and WebKit-hidden states start zero new adapter reads. Pausing clears scheduled work and discards results from the previous active interval. The cache retains up to 60 history points in memory.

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

## Out of scope
GPU tuning, arbitrary termination. Do not implement later-phase behavior without approval.
