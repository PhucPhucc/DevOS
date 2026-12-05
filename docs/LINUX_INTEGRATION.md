# Linux integration
## Target
Fedora first, expanding in Phase 7 to Debian/Ubuntu-based and Arch-based distributions; test GNOME Wayland, KDE, and Niri/Wayland compositors separately. Detect `/etc/os-release`, session environment and available commands; environment variables are hints, not proof. Noctalia integration is optional and version-dependent. Do not hard-code distro version or assume X11.
## Read adapters
Direct `/proc` and `/sys` adapters (via `rustix` and `libc`) for CPU, memory, swap, load average, mount-aware local storage capacity, whole-disk I/O, active network throughput, `hwmon` thermal sensors, optional GPU telemetry, and bounded `/proc/<pid>` process inventory with `PidFd`-verified single-process `SIGTERM`/`SIGKILL` signaling; `/proc/net` and `/proc/<pid>/fd` for sockets with partial ownership; systemd user/system inventory via D-Bus or structured CLI; RPM/DNF, Debian/Ubuntu `dpkg`, Arch `pacman`, and Flatpak read-only package inventory (avoiding network refresh without explicit action). Prefer machine-readable outputs; use locale-stable parsing if necessary.

The Services inventory covers DevOS’s network namespace. Docker-published ports can appear as `docker-proxy` or use forwarding with no host listener visible in the socket tables. Ports in separate container or Flatpak network namespaces are outside this inventory. See [listener verification](modules/03-services.md#checkpoint-2-verification).

Phase 5 checkpoint 5a uses `os-release` and `uname` for OS identity and fixed local queries for installed RPMs and Flatpak refs in the user and default system installations. See [Linux Control Center](modules/06-linux.md#native-contract).

Checkpoint 5b uses `zbus` over Fedora's local system and current-user bus sockets. It reads loaded units and installed unit files from the existing systemd manager in the selected scope. See [Linux Control Center](modules/06-linux.md#native-contract).
## Desktop
Opening a project in an editor follows the desktop file-manager model. Use the installed GIO DesktopAppInfo entry and a GDK launch context to hand off the verified folder. GIO handles desktop activation and the selected app receives the session environment or its activation environment. Flatpak and Snap rely on the installed desktop entry and packaging permissions. Phase 3 service launching and Phase 6 automation use the strict execution policy in [Process management](PROCESS_MANAGEMENT.md). Validate schemes (http/https only for service links); use portal/file chooser where appropriate. Avoid X11-only APIs; do not claim global shortcut compatibility on all Wayland compositors.

The main window starts hidden with the canvas color on both the GTK window and WebKit webview. It shows after the initial page load or the 2.5-second fallback. The startup flash fix was verified with the default renderer on the active Niri Wayland session. GNOME Wayland is untested. See [startup flash verification](modules/00-foundation.md#startup-flash-fix-on-active-niri).
## Containers
Docker first; Unix socket access opt-in. Machines without Docker report unavailable/disabled states without requiring Podman. Detect tools and versions, display unsupported features.
## Packaging
Start with local development; evaluate `.deb`, `AppImage`, RPM, and Arch packaging in Phase 7. Verify WebKitGTK and native build prerequisites against target Linux releases. Test installed builds, not just dev mode. Flatpak sandbox integration requires separate design.
## Compatibility
Workspace Git status requires Landlock ABI 3 or later. If the kernel or session cannot enforce it, Git status reports `engineUnavailable` and the Workspace registry remains usable.
Missing binaries, unreadable procfs, absent sensors, unavailable D-Bus and sandbox restrictions are normal states, not crashes. Document tested versions and known limitations.
