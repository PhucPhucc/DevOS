# Foundation

Phase 0 is implemented. The optimized build and Niri Wayland results are recorded below.

## Scope
Tauri shell, design tokens, Foundation storage status, Settings motion preference, embedded SQLite migrations, typed IPC, and window-scoped capabilities.

## UX
The Overview now includes the settings-storage readiness introduced in Foundation. Settings groups Appearance, Storage, and Shortcuts. The Motion preference uses a segmented `system` and `reduced` control with an explicit save. The last confirmed preference stays visible and in effect after a failed write. See [Overview](01-overview.md).

`Ctrl+K` opens Navigation, Quick Actions, and any Projects already in the renderer cache. Selecting a cached project opens its Workspace inspector. Register Project uses the existing folder chooser and refresh commands invoke the active view's refresh action.

## Native contract
The local `main` webview can invoke `get_capabilities`, `get_settings`, and `update_settings`. `get_capabilities` reports only settings-storage readiness. See [Architecture](../ARCHITECTURE.md#ipc-contract) for the DTOs and error codes.

## Data and dependencies
SQLx stores the motion preference in an owner-only app-local SQLite database. See [Database](../DATABASE.md#phase-0-storage) for the file layout and migration policy.

When DevOS cannot prepare its private storage directory, Tauri uses a private temporary directory for an incognito WebView. This lets the desktop report storage unavailability. SQLite still opens only at the configured app-local path.

## Release gate

- **Build and tests.** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `bun run lint`, `bun run typecheck`, `bun run test`, and `bun run build` passed. Cargo ran 13 tests and Bun ran eight. `bun run tauri build --no-bundle` built the optimized `src-tauri/target/release/devos` executable.
- **Production policy.** The executable contains the exact production CSP and frontend assets. A literal scan found zero occurrences of the development CSP, Vite `devUrl`, or Vite HMR URL. With a loopback canary listening on `127.0.0.1:1420`, WebKitGTK reported `connect-src` violations for HTTP fetch and WebSocket attempts. Popup and navigation attempts left the webview on `tauri://localhost`. The canary received zero HTTP requests.
- **Offline desktop.** The release binary ran as UID 1000 in a private network namespace with only loopback and no IPv4 or IPv6 default route. Niri Wayland passed startup with Vite absent, keyboard navigation, visible focus, resize from 900×600 to 640×460 and back, saving Reduced motion, persistence after restart, and permission-denied feedback. A real SQLite write lock left the confirmed preference visible and active after the save failed.
- **Warm start.** Fedora 44 x86_64, Intel Core i5-13450HX, Niri 26.04 on Wayland, WebKitGTK 2.54.2 and GTK 3.24.52. A monotonic timer measured from immediately before `exec` of the release binary to WebDriver observing Foundation with storage available and opening the command palette. One warm-up was discarded, and the seven timed launches reused the same temporary settings and cache. The median was 0.408 s, the range was 0.397–0.433 s, and all seven were under the PRD target of 2 s. The timing includes WebDriver observation overhead.
- **Wayland rendering.** In nested Niri, the first compositor capture after DOM readiness briefly showed a blank webview in three out of three default launches. Content appeared in the next capture each time. Later captures showed visible content during navigation and palette use. The largest sampled animation-frame interval in the default runs was 20 ms. With `WEBKIT_DISABLE_DMABUF_RENDERER=1`, all 24 captures across two diagnostic launches showed content, including the first startup captures. The override was scoped to those tests. These samples cover one host and do not establish renderer behavior on other hardware. GTK also logged a `border-spacing` theme warning during the smoke test.
- **Compositor coverage.** Niri Wayland was the only active Wayland session. GNOME Wayland was not tested. The optimized binary was built without an installable bundle.

## Startup flash fix on active Niri

The main window previously mapped before WebKitGTK drew the UI. A compositor capture at about 379 ms from launch showed a white 900 × 600 webview region at the upper left of the already-mapped window. The native GTK background behind it was dark. The main window now starts hidden, and Tauri applies the `#09090B` canvas color to the window and webview. Rust shows the window on the allowed origin's page-load completion or after a 2.5-second fallback. The compositor captures of the fixed build showed the dark canvas followed by Foundation, with no white rectangle. Both builds used the default renderer and the renderer environment was left alone.

Both series ran on the active Fedora 44 Niri 26.04 Wayland session (`wayland-1`, built-in `eDP-1` display), with WebKitGTK 2.54.2, Intel Alder Lake integrated graphics, and an NVIDIA RTX 3050 laptop GPU. Each series discarded one warm-up and measured five optimized launches with the same temporary app data and cache. From immediately before exec, median Niri mapping moved from 182 to 312 ms and WebKit first contentful paint from 447 to 414 ms. The median gap between mapping and first content fell from 266 to 103 ms. WebDriver observed an interactive Foundation screen with settings available and working `Ctrl+K` at a median of 461 ms before and 423 ms after, a 37 ms improvement. The fixed range was 417–432 ms, within the PRD's 2-second warm-start target. GNOME Wayland is untested.

To check the fallback, run the optimized build with a temporary test-only interposer that returns from `webkit_web_view_load_uri` without starting the initial page load. Watch `niri msg event-stream` for the test window's map event. With no load event, Niri recorded the window 2.70 seconds after exec and its first GTK buffer was `#09090B`. The interposer was used only for this test.

## Out of scope
All operational modules. Do not implement later-phase behavior without approval.
