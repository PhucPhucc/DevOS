# Localhost & Services

Status: Phase 3 checkpoint 3a (service definitions, package.json script suggestions, and native GTK approval) implemented for review. Owned process lifecycle, bounded logs, and loopback health checks remain planned for Checkpoints 3b–3d.

## Scope
Read-only listener list (Phase 2); approved service definitions with package.json script suggestions and native one-time approval (Checkpoint 3a); later owned runs, bounded logs, and loopback health checks.

## Sampling

Rust reads `/proc/net/tcp`, `tcp6`, `udp`, and `udp6` as a regular user. The table adapter returns TCP listeners and bound, unconnected UDP sockets separately by address family. It preserves distinct sockets that share an endpoint. Numeric addresses retain their family, with `0.0.0.0` and `::` displayed as family-specific wildcards. The proc tables do not include interface zones.

Endpoints refresh about every two seconds while focused and every five seconds while WebKit reports visible without focus. Process and project attribution refreshes about every ten seconds while Services is visible and focused. The native handler checks the active route and focus before starting. The UI joins attribution by socket identity and timestamps the last verified result. The count path for checkpoint 3 uses the shared socket-table reader without reading the registry, descriptors, or working directories.

For a socket owned by the current user, Rust checks the matching process’s working directory through its pinned `/proc/PID` directory. It bounds the `readlinkat` read, verifies the registered root, and compares the working directory’s identity with a directory opened beneath that root. Rust picks the deepest matching registered project and rechecks the socket descriptor. The renderer receives the project ID or a typed reason. Process command lines, environments, and working-directory paths are outside the response.

## UX
The full-height socket table groups rows under **Project dev servers**, **My other ports**, and **System / other users**. The last two groups start collapsed. Exact port search opens matching groups. Select a row with a click or `↑`/`↓` to inspect its address, inode, UID, process status, and attribution reason. The inspector stacks below the table at narrow widths. `Ctrl+R` refreshes listener data on the Services route.

Loopback displays **This computer only**. Wildcards display **Reachable on the network**, subject to firewall and routing rules. A verified outside match shows **Not inside a registered project**. Listener and process attribution badges, a fixed sample-status line, and the **Scope** dialog expose coverage, UTC timestamps, and any sampling issues.

> This list shows sockets visible in DevOS’s network namespace. A Docker-published port may appear as `docker-proxy` or may have no host listener here. Sockets in separate container or Flatpak network namespaces are outside this list.

## Native contract

- `list_listeners({})` returns UTC `sampledAt`, per-table coverage and observed counts, typed issues, and up to 1,024 endpoint rows. Rows include `ownerScope` and a nullable decimal-string `inode`.
- `get_listener_counts({})` returns the same timestamp and table coverage with counts and typed issues.
- `get_listener_processes({})` returns its own UTC timestamp, nullable PID and process label keyed by socket identity, a nullable `projectId`, and a typed `projectMatchReason` when a match cannot be verified.

The local `main` webview is granted these three listener commands plus the six Checkpoint 3a service definition commands below (and Workspace's `reverify_project` updates service-definition state via `['services', 'definitions']` invalidation). Each request accepts only an empty object or its strict camelCase schema (`deny_unknown_fields`). Table and descriptor scans have byte or entry limits and deadlines. Incomplete tables distinguish an observed count from an exact count.

### Checkpoint 3a service definition contract

- `list_service_definitions({})` returns `services`, evaluating live project root identity (`rootState === 'unavailable'` and non-available roots surface as `Project unavailable` and are excluded from project suggestions/attribution), verified `relative_cwd`, resolved executable, `package.json` script drift/removal/unreadable status, approval digest match, and environment variable name preview (`passedNames` and `filteredCount`, never values). Service approval digests bind stable `btrfs:v1:` `root_identity` when present (preserving approvals across Btrfs `st_dev` changes on reboot) and `(device, inode, birth_time)` for legacy `root_identity IS NULL` rows, so reverifying a legacy project preserves definitions/runs and triggers a one-time `Needs review` prompt requiring native re-approval.
- `suggest_project_scripts({ projectId })` reads `package.json` from the verified registered project root via `openat2` (`RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS`, `O_NONBLOCK`, regular files only, 256 KiB cap, 128-script cap), infers the runner from regular lockfiles (`bun.lock`/`bun.lockb` → `pnpm-lock.yaml` → `yarn.lock` → `package-lock.json`, defaulting to `bun`), escapes control/bidi characters for display, and hashes original script text with SHA-256.
- `create_service_definition({ ... })` validates the name, executable, `argv` array, `relativeCwd`, loopback-only HTTP(S) `healthUrl` (no userinfo), and manifest binding (tracked `package.json` services must run in the registered project root; subdirectories are available for manual commands); opens a native GTK approval modal attached to the main window showing the resolved executable, every `argv` entry, verified `cwd`, health URL, complete escaped current `package.json` script (never falling back to a bounded preview; missing full script text fails with `MANIFEST_UNAVAILABLE` before approval), and sorted passed env variable names; and revalidates the reviewed snapshot before persisting.
- `update_service_definition({ ... })` performs a name-only update (`approvalGranted: false`) without opening the approval dialog or renewing approval/clearing drift; any change to execution or manifest fields requires native GTK re-approval (`approvalGranted: true`) and post-dialog snapshot revalidation.
- `approve_service_definition({ serviceId })` re-evaluates the stored definition against current files and `package.json`, detects changes by SHA-256 hash even past the 1,024-character preview limit, requires complete current script text when `manifest_source` is set (failing with `MANIFEST_UNAVAILABLE` before approval if unavailable), labels any stored previous script as a preview while displaying the complete current script in a scrollable plain-text view (noting the hash covers the `package.json` script string only), and persists after native confirmation and revalidation.
- `delete_service_definition({ serviceId })` requires native GTK confirmation (defaulting to Cancel) naming the service, project name, and full registered project path, and explaining that run history will be deleted. `remove_project` coordinates with the same dialog lock and reports the exact number of saved service definitions that will cascade-delete.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
Unknown ownership accepted; port conflicts never auto-killed; lifecycle and output limits tested. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Checkpoint 2 verification

- The optimized adapters were measured on the Fedora 44 reference machine as the logged-in user in the host network namespace, with 25 reads of each path. Counts-only wall time was 8.08 ms median and 9.00 ms p95, with CPU at 7.95 ms median and 8.90 ms p95. Descriptor attribution wall time was 11.81 ms median and 14.35 ms p95, with CPU at 11.74 ms median and 14.19 ms p95. Paired work was 21.19 ms wall and 20.96 ms CPU at p95. The attribution scan was within the proposed 250 ms wall and 50 ms CPU budgets.
- `ss -ltnup` (iproute2 6.17.0) and DevOS both found 63 sockets. The endpoint multisets matched across all four protocol and address-family combinations. `ss` printed interface suffixes on ten addresses and an asterisk for six wildcards. The proc tables omit the interface zone, and DevOS uses the numeric wildcard address. Comparing by socket inode confirmed 41 identical PIDs and process labels. Both tools had unknown process attribution for 22 sockets with a different socket UID.
- The optimized app was tested on the real Fedora 44 Niri 26.04 session with an isolated XDG profile. It showed and attributed temporary loopback TCP and UDP sockets. The process interval measured 10.006 seconds. No table reads occurred before first reveal, while on another workspace, or after leaving Services until the test explicitly requested counts. The count response contained only coverage, counts, issues, and a timestamp. The native handler declined attribution outside Services. An injected TCP-table denial left the UDP row visible, and the panel slots retained their bounds across 14 recorded states. Restarting with the same test profile produced fresh endpoint and process snapshots.
- Cargo formatting, Clippy, and 49 automated Rust tests passed. The host benchmark ran separately in release mode. Bun lint, type checking, 28 tests, and the frontend build passed. The optimized Tauri executable was built with `--no-bundle`.

## Checkpoint 2b-2 verification

- The optimized host benchmark alternated plain and project-aware attribution over 26 pairs with an isolated registry and a real loopback listener. The median paired addition was **0.53 ms wall time** and **0.51 ms CPU time**. The complete project-aware pass measured **12.48 ms wall** and **12.37 ms CPU** at p95. The registry query alone measured **0.35 ms wall** and **0.27 ms CPU** at median.
- An optimized smoke test on the real Fedora Niri session used an isolated XDG profile and DevOS's normal Rust registration path with a temporary folder-picker substitute. A loopback server launched through a symlink into the registered root appeared under **Project dev servers**. A second server launched through a link out of the root appeared under **My other ports** with the outside-project reason. Exact port search opened its group, the raw details started closed, and moving the registered root cleared the project match on the next scan.
- Tests verified cwd inside and outside a project, symlink entry paths, a missing or replaced root, a disappearing working directory, and a cwd change between reads. Renderer tests verified group defaults, exact port search, bind labels, the outside-project reason, and the slower endpoint cadence without an unfocused attribution scan. Cargo formatting, Clippy, 51 automated Rust tests, Bun lint, type checking, 29 Bun tests, and both builds passed.

## Desktop workbench Slice 3 verification

The optimized build ran on Fedora 44 Niri Wayland with isolated app data and real loopback sockets. It passed exact-port search, row selection by click and arrow key, focus return after closing the inspector or Scope dialog, and the Services `Ctrl+R` shortcut. A test-only TCP IPv4 read denial produced a partial-inventory banner in the fixed status slot. The table and inspector fit at 1280×800, 1180×760, 900×600, and 640×460 with independent pane scrolling. The smallest viewport used a test-process geometry override and a restart of the app.

## Phase 2 gate verification

- A renderer regression test advanced the Services scheduler across two 2-second endpoint refreshes, a visible-unfocused interval, refocus while awaiting attribution, and a timed-out attribution refresh. The verified project and process labels stayed visible. The inspector showed **Last verified** for paused, awaiting-fresh, and failed attribution.
- The existing Rust test `project_attribution_distinguishes_inside_outside_and_a_replaced_root` resolves a process working in a registered project’s subdirectory and rejects a sibling directory.

## Out of scope
Arbitrary process kill, remote services. Do not implement later-phase behavior without approval.
