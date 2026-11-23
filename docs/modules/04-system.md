# System Monitor

Status: Phase 2 checkpoint 1 implemented. Expanded monitoring is planned.

## Scope
CPU/RAM first; later disk, network, sensors and read-only process inventory; sample only as needed.

## UX
System shows aggregate CPU and used, available, and total RAM. Each card has fixed space for its value, feedback, UTC timestamp, and hand-drawn SVG history. The initial CPU read displays **Sampling CPU**. A failed read preserves the previous verified value and timestamp with a **Stale** label, or shows **Unknown** if a verified value is absent. Missing samples leave gaps in the charts.

## Native contract
`get_system_snapshot({})` returns `sampledAt` in UTC, CPU usage in percent with its interval in milliseconds, and RAM in bytes. CPU and RAM have independent status and nullable values with typed issues. Tauri grants `allow-get-system-snapshot` to the local `main` webview. Rust accepts only an empty object. Process inventory is planned for a later phase.

## Data and dependencies
Rust reads the aggregate line from `/proc/stat` and `MemTotal` and `MemAvailable` from `/proc/meminfo`. One Rust sampler owns the CPU baseline. It serializes reads and shares the completed sample across overlapping requests. Losing native window focus invalidates its baseline, as does a sampling gap over five seconds.

The shell owns one scheduler and one TanStack Query cache entry. The System route samples about every two seconds while the webview is visible and focused. Pausing clears scheduled work, and results arriving from the previous active interval are discarded. The cache retains up to 60 history points in memory.

A visible DevOS window pauses when another app has focus. Slower sampling, for example every ten seconds while visible but unfocused, is an alternative to evaluate after real use.

## Acceptance criteria
Units and timestamps correct; first CPU sample handled; unavailable sensors not zero; bounded history. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Checkpoint 1 verification

- On the active Fedora 44 session with Niri 26.04 and WebKitGTK 2.54.2, a temporary probe on the Phase 1 executable recorded `hidden` before startup reveal. Both a workspace switch and an off-screen column left WebKit reporting `visible` and receiving animation frames. Focus dropped on both transitions. GTK's minimize request left the test window mapped and focused on this setup. The probe used isolated XDG profiles.
- On the same real session with isolated profiles, the optimized checkpoint 1 build started sampling after mapping and receiving focus. Six uninterrupted intervals were 1.999–2.002 seconds. There were zero new reads during the tested 4.2-second workspace and off-screen intervals, or after navigating to Foundation. Returning reset the CPU baseline. The focus gate also pauses a visible DevOS window when another app has focus.
- An injected RAM permission denial kept the last RAM value and its timestamp marked stale while CPU remained current. RAM recovered on the next successful read. At a 900-pixel window width the value, detail, chart, feedback, and timestamp slots kept the same bounds across 12 recorded states, including loading, sampling, pause, and denial. Restarting with the same test profile took a fresh baseline and resumed CPU updates on the second sample.
- Cargo formatting, Clippy, and 43 tests passed. Bun lint, type checking, 23 tests, and the frontend build passed. `bun run tauri build --no-bundle` produced the optimized binary. GNOME Wayland verification is pending.

## Out of scope
GPU tuning, arbitrary termination. Do not implement later-phase behavior without approval.
