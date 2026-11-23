# Localhost & Services

Status: Phase 2 checkpoint 2 implemented. Owned service lifecycle is planned.

## Scope
Read-only listener list first; later approved service definitions, owned runs, logs and loopback health checks.

## Sampling

Rust reads `/proc/net/tcp`, `tcp6`, `udp`, and `udp6` as a regular user. The table adapter returns TCP listeners and bound, unconnected UDP sockets separately by address family. It preserves distinct sockets that share an endpoint. Numeric addresses retain their family, with `0.0.0.0` and `::` displayed as family-specific wildcards. The proc tables do not include interface zones.

The Services screen uses the same visibility-and-focus gate as System. Endpoints refresh about every two seconds and process attribution about every ten. Process attribution checks the active route and window state before starting. It matches socket inodes against accessible same-user descriptors and reads only a matched process’s `comm` label. The UI joins attribution by socket identity. Results from an earlier foreground interval are discarded. The count path is available for checkpoint 3 and uses the shared socket-table reader without scanning descriptors.

## UX
The Listening ports panel shows protocol, numeric address, port, socket UID, and process label/PID. It reserves space for coverage and attribution status, UTC timestamps, and the scrollable table. Missing ownership is shown as unknown. Partial coverage and stale results are labeled, and an empty result is shown only after all four tables were read successfully.

> This list shows sockets visible in DevOS’s network namespace. A Docker-published port may appear as `docker-proxy` or may have no host listener here. Sockets in separate container or Flatpak network namespaces are outside this list.

## Native contract

- `list_listeners({})` returns UTC `sampledAt`, per-table coverage and observed counts, typed issues, and up to 1,024 endpoint rows.
- `get_listener_counts({})` returns the same timestamp and table coverage with counts and typed issues.
- `get_listener_processes({})` returns its own UTC timestamp, nullable PID and process label keyed by socket identity, and typed reasons for unavailable attribution.

The local `main` webview is granted these three commands. Each request accepts only an empty object. Table and descriptor scans have byte or entry limits and deadlines. Incomplete tables distinguish an observed count from an exact count.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
Unknown ownership accepted; port conflicts never auto-killed; lifecycle and output limits tested. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Checkpoint 2 verification

- The optimized adapters were measured on the Fedora 44 reference machine as the logged-in user in the host network namespace, with 25 reads of each path. Counts-only wall time was 8.08 ms median and 9.00 ms p95, with CPU at 7.95 ms median and 8.90 ms p95. Descriptor attribution wall time was 11.81 ms median and 14.35 ms p95, with CPU at 11.74 ms median and 14.19 ms p95. Paired work was 21.19 ms wall and 20.96 ms CPU at p95. The attribution scan was within the proposed 250 ms wall and 50 ms CPU budgets.
- `ss -ltnup` (iproute2 6.17.0) and DevOS both found 63 sockets. The endpoint multisets matched across all four protocol and address-family combinations. `ss` printed interface suffixes on ten addresses and an asterisk for six wildcards. The proc tables omit the interface zone, and DevOS uses the numeric wildcard address. Comparing by socket inode confirmed 41 identical PIDs and process labels. Both tools had unknown process attribution for 22 sockets with a different socket UID.
- The optimized app was tested on the real Fedora 44 Niri 26.04 session with an isolated XDG profile. It showed and attributed temporary loopback TCP and UDP sockets. The process interval measured 10.006 seconds. No table reads occurred before first reveal, while on another workspace, or after leaving Services until the test explicitly requested counts. The count response contained only coverage, counts, issues, and a timestamp. The native handler declined attribution outside Services. An injected TCP-table denial left the UDP row visible, and the panel slots retained their bounds across 14 recorded states. Restarting with the same test profile produced fresh endpoint and process snapshots.
- Cargo formatting, Clippy, and 49 automated Rust tests passed. The host benchmark ran separately in release mode. Bun lint, type checking, 28 tests, and the frontend build passed. The optimized Tauri executable was built with `--no-bundle`.

## Out of scope
Arbitrary process kill, remote services. Do not implement later-phase behavior without approval.
