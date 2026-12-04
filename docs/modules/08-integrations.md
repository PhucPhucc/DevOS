# Linux Distribution & Desktop Adapters

Status: `0.6.0` preview packages built and smoke-tested. Roadmap phase: 7.

## Scope
The x86_64 preview targets Debian, Ubuntu, Arch Linux, and Fedora with read-only package inventory and native packages. GNOME, KDE Plasma, and Niri are the initial Wayland validation targets. Niri provides a workspace visibility hint. AppImage, AUR publication, and compositor-specific integrations for Noctalia, Hyprland, and Sway are deferred beyond the initial preview.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Hide or clearly mark distro-specific package sources that are not present on the current host.

## Checkpoints

- **7a — Baseline and test machines.** Verify a snapshot of Phase 6 and bring up isolated Fedora/Niri, Ubuntu 24.04 and 26.04/GNOME, Debian 13/GNOME, and Arch/Plasma test sessions. Record the runtime versions and test the baseline before attributing regressions to Phase 7.
- **7b — Native package inventory.** Add installed-package readers for Debian and Arch. Verify fixtures and compare the displayed package inventory to each distro's local query.
- **7c — Wayland compatibility.** Exercise the installed shell, GTK dialogs, GIO, scaling, visibility and polling in the target sessions. Add a read-only Niri visibility signal with the existing GTK/WebKit behavior as the fallback.
- **7d — Preview release.** Package and verify `.deb`, `.rpm`, and `.pkg.tar.zst` for x86_64. Test clean installation, offline startup, upgrade, and removal in disposable guests. Publish support claims only for verified combinations.

## Native contract

`list_packages({})` returns `sampledAt`, `native`, `flatpakUser`, and `flatpakSystem`. The native reading is `{ source, reading }` with `source` equal to `rpm`, `dpkg`, or `pacman`, or `null` when no supported source can be identified. Exact distro IDs take precedence over the ordered family hints in `ID_LIKE`. The selected tool may still return an unavailable reading.

Debian reads installed rows from `dpkg-query` with architecture and version. Arch reads name and version from `pacman -Q` and leaves architecture unknown. Flatpak readings remain independent.

`watch_window_visibility({ onChange })` is scoped to local `main`. It sends a boolean over one Tauri channel. Rust opens one read-only Niri event stream beneath the owner-only runtime directory, verifies the socket and peer UID, and identifies the DevOS window using PID and app ID. The hint is true only for an unambiguous DevOS window in an inactive workspace on a known output. Overview, a missing socket, a dropped connection, or incomplete state falls back to GTK/WebKit.

## Verification

- The Fedora Phase 6 baseline passed format, Clippy, 236 Rust tests with 5 ignored, 109 Bun tests, frontend lint and typecheck, and the standalone production build. A detached snapshot excluded local agent skill files.
- The Phase 7 automated gate passed format, Clippy, 240 Rust tests with 6 ignored, 110 Bun tests, frontend lint and typecheck, and the frontend build. Package fixtures cover distro selection, Debian installed state and multiarch, Arch version and unknown architecture, and unavailable package sources. Desktop visibility fixtures cover inactive workspaces, separate outputs, overview, and missing windows.
- The native-package reference test matched 2,521 RPM records on Fedora 44, 966 dpkg records on Ubuntu 24.04.5, 1,111 on Ubuntu 26.04.1, and 845 on Debian 13. It compares adapter rows with an independent local package-manager query.
- The same Fedora-built `.deb` version 0.6.0 installed and started in disposable x86_64 VMs on Ubuntu 24.04.5 with GNOME 46, Ubuntu 26.04.1 with GNOME 50, and Debian 13 with GNOME 48. Each run negotiated a Wayland surface, created a private SQLite database, and preserved user files when removed through APT. The VMs had the required GTK and WebKitGTK runtimes installed before the package check.
- On Fedora 44 with nested Niri 26.04, the release app sent the fixed `EventStream` subscription and closed normally. WebKitWebDriver observed Overview timestamps stop for more than five seconds while DevOS was on an inactive workspace and resume when it returned, even though WebKit continued to report it visible. The Linux Packages view rendered live RPM rows. A separate adapter fixture covers a window on an active second output.
- On Ubuntu 24.04.5, the installed 0.6.0 build opened with a 0.5.0 data directory and preserved its saved preference. Removing the package left the SQLite data in place.
- The RPM installed and uninstalled with DNF in a clean Fedora 44 rootless container. Its extracted executable launched and exited twice in nested Fedora/Niri without a network route and retained private SQLite storage.
- The Arch recipe produced `devos-0.6.0-1-x86_64.pkg.tar.zst` using `makepkg` in a rootless Arch environment. Installation and removal through pacman succeeded, and the adapter matched 292 pacman records while the package was installed. The installed package also negotiated a Wayland surface and initialized SQLite at mode `0600` under KWin 6.8.3 with WebKitGTK 2.54.4. This used the virtual compositor backend in the rootless environment. A complete Plasma login session remains to be verified.
- The separate Intel GPU companion passed package-manager lifecycle, collision and `nosuid` scenarios on Fedora 44, Ubuntu 24.04, Ubuntu 26.04, Debian 13 and Arch in disposable rootless containers. The installed RPM then supplied Intel load and power to the normal DevOS UI on Fedora 44 hardware. [Package verification](04-system.md#s32d3-package-manager-verification) · [Fedora hardware verification](04-system.md#s32d4-fedora-hardware-verification)
- These are preview smoke results. Full native-dialog, editor handoff, Docker and systemd action, and fractional scaling scenarios on every distro remain outside this verification pass.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Package adapters must run strictly read-only without network refresh or privilege escalation. No new dependency without justification.

## Acceptance criteria
Read-only package inventory works across Fedora (`rpm`), Debian/Ubuntu (`dpkg`), Arch (`pacman`), and Flatpak; missing tools report clean unavailable states without crashing; packaged builds install and run on Fedora, Ubuntu/Debian, and Arch Wayland sessions. Add adapter fixtures, success and failure tests; document actual results.

## Out of scope
External application integrations (LifeOS, OpenDeck), Podman parity, and unapproved remote control are out of scope. Native Windows support belongs to the proposed Phase 8.
