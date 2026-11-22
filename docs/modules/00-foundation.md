# Foundation

Phase 0 is implemented. The optimized build and Niri Wayland results are recorded below.

## Scope
Tauri shell, design tokens, Foundation storage status, Settings motion preference, embedded SQLite migrations, typed IPC, and window-scoped capabilities.

## UX
Foundation shows storage readiness. Settings offers `system` and `reduced`, reports the save state, and keeps the last confirmed preference visible and in effect after a failed write. Keyboard users can navigate the sidebar, open the in-app command palette with `Ctrl+K`, select a preference, and save it.

## Native contract
The local `main` webview can invoke `get_capabilities`, `get_settings`, and `update_settings`. `get_capabilities` reports only settings-storage readiness. See [Architecture](../ARCHITECTURE.md#ipc-contract) for the DTOs and error codes.

## Data and dependencies
SQLx stores the motion preference in an owner-only app-local SQLite database. See [Database](../DATABASE.md#phase-0-storage) for the file layout and migration policy.

## Release gate

- **Build and tests.** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `bun run lint`, `bun run typecheck`, `bun run test`, and `bun run build` passed. Cargo ran 13 tests and Bun ran eight. `bun run tauri build --no-bundle` built the optimized `src-tauri/target/release/devos` executable.
- **Production policy.** The executable contains the exact production CSP and frontend assets. A literal scan found zero occurrences of the development CSP, Vite `devUrl`, or Vite HMR URL. With a loopback canary listening on `127.0.0.1:1420`, WebKitGTK reported `connect-src` violations for HTTP fetch and WebSocket attempts. Popup and navigation attempts left the webview on `tauri://localhost`. The canary received zero HTTP requests.
- **Offline desktop.** The release binary ran as UID 1000 in a private network namespace with only loopback and no IPv4 or IPv6 default route. Niri Wayland passed startup with Vite absent, keyboard navigation, visible focus, resize from 900×600 to 640×460 and back, saving Reduced motion, persistence after restart, and permission-denied feedback. A real SQLite write lock left the confirmed preference visible and active after the save failed.
- **Warm start.** Fedora 44 x86_64, Intel Core i5-13450HX, Niri 26.04 on Wayland, WebKitGTK 2.54.2 and GTK 3.24.52. A monotonic timer measured from immediately before `exec` of the release binary to WebDriver observing Foundation with storage available and opening the command palette. One warm-up was discarded, and the seven timed launches reused the same temporary settings and cache. The median was 0.408 s, the range was 0.397–0.433 s, and all seven were under the PRD target of 2 s. The timing includes WebDriver observation overhead.
- **Wayland rendering.** In nested Niri, the first compositor capture after DOM readiness briefly showed a blank webview in three out of three default launches. Content appeared in the next capture each time. Later captures showed visible content during navigation and palette use. The largest sampled animation-frame interval in the default runs was 20 ms. With `WEBKIT_DISABLE_DMABUF_RENDERER=1`, all 24 captures across two diagnostic launches showed content, including the first startup captures. The override was scoped to those tests. These samples cover one host and do not establish renderer behavior on other hardware. GTK also logged a `border-spacing` theme warning during the smoke test.
- **Compositor coverage.** Niri Wayland was the only active Wayland session. GNOME Wayland was not tested. The optimized binary was built without an installable bundle.

## Out of scope
All operational modules. Do not implement later-phase behavior without approval.
