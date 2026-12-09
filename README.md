<h1><img src="docs/assets/branding/devos-logo.png" alt="DevOS" width="420"></h1>

Your development environment, under control.

DevOS is a local-first Linux desktop application for developer workspaces and local system operations. The roadmap covers project discovery, Git status, localhost services, system monitoring, containers, Linux controls, and automation profiles.

## Status
The workbench opens to Overview with registered projects, listening socket counts, CPU and RAM, and settings storage readiness. Workspace supports manual folder registration, stable Btrfs and POSIX root-identity verification with legacy folder reverification, manifest detection by filename, unregistering projects, on-demand Git status, and native editor launch. Services combines read-only TCP and UDP socket attribution with natively approved owned service definitions, `pidfd` and per-run subreaper lifecycle control, bounded `1 MiB`/run in-memory logs, and active loopback HTTP(S) health checks. System monitors CPU, RAM, swap, load average, local storage capacity, whole-disk I/O, non-loopback network throughput, hardware thermal sensors, optional GPU telemetry, and demand-gated `/proc` process inventory with natively confirmed `PidFd`-verified single-process `SIGTERM`/`SIGKILL` signaling. Containers provides opt-in local Docker Engine inventory (`/run/docker.sock` with `ENOENT`-only rootless fallback), label-only Compose grouping with read-only Workspace correlation, secret-free inspection, natively confirmed container `start`/`stop`/`restart`, and bounded `1 MiB`/container in-memory logs. See [Overview](docs/modules/01-overview.md), [Workspace](docs/modules/02-workspace.md), [Services](docs/modules/03-services.md), [System](docs/modules/04-system.md), and [Containers](docs/modules/05-containers.md).

Phase 5 adds the Linux workbench with OS details, installed RPM and Flatpak packages, and User and System units. User services support confirmed start, stop, and restart. Dotfiles can preview, privately back up and restore selected Niri and Foot configuration files. [Linux Control Center](docs/modules/06-linux.md)

Phase 6 adds Automation & Profiles with saved ordered profiles (up to 12 steps targeting approved DevOS services or systemd User services), live target previews, native GTK confirmation, sequential execution with cancellation of unclaimed steps, and quit-prompt coordination. [Automation & Profiles](docs/modules/07-automation.md)

The Phase 7 preview adds Debian/Ubuntu and Arch package inventory, native Linux packages, and workspace-aware polling on Niri. See the tested combinations in [Linux distribution adapters](docs/modules/08-integrations.md#verification).

The Phases 8–14 native Windows 11 x64 parity release adds the desktop shell (`DWMWA_CLOAKED`/`IsIconic` visibility pausing), Protected Owner-Only NTFS storage and Settings, Workspace project registration (`ntfs:v1:` / `refs:v1:` identity) with native Win32 dialogs, Job-Object-confined Gitoxide status, read-only Windows editor discovery with shell-free `.exe` launch, unprivileged host telemetry (CPU, RAM, Pagefile Swap, local Storage deduplicated by `VolumeSerialNumber`, `PhysicalDriveN` Disk I/O, `GetIfTable2` Network I/O), IPv4/IPv6 TCP/UDP listening ports with `TokenUser` SID ownership and NTFS Workspace attribution, demand-gated GPU telemetry (DXGI VRAM, PDH GPU Engine counters, optional pinned `System32\nvidia-smi.exe`), demand-gated Process Inventory and confirmed same-user signaling (`WM_CLOSE`/`TerminateProcess`, zero `PROCESS_VM_READ`), opt-in Docker Desktop named-pipe (`\\.\pipe\docker_engine`) Container Manager with confirmed lifecycle actions and streaming logs, 100% shell-free Job-Object + IOCP Owned Services with bounded in-memory logs and SChannel loopback HTTPS health checks, Automation & Profiles (`/profiles`) targeting approved Owned Services, an adaptive **Windows** (`Ctrl+6`) Host Control Center (Edition/OS build, Developer environment flags, 3-hive Registry `Uninstall` packages, read-only Windows SCM User/System services, and read-only portable dotfile backup metadata), and a standard-user NSIS installer, while returning truthful unavailable states for `loadAverage`, `thermals`, SCM service mutations, `systemd --user` execution, and Linux dotfile preview/backup/restore. See [Native Windows Preview](docs/modules/09-windows.md#verification).

The [roadmap](docs/ROADMAP.md) defers bounded project discovery and favorites beyond Phase 1.

The Phase 0 optimized binary was smoke-tested offline on Fedora 44 x86_64 with nested Niri 26.04 on Wayland and WebKitGTK 2.54.2. GNOME Wayland was not tested.

## Development and build

DevOS uses Tauri 2, Rust, React, Vite, TypeScript, Bun, and SQLite through SQLx. Install stable Rust with rustfmt and Clippy, Bun, and the [Tauri Fedora prerequisites](https://v2.tauri.app/start/prerequisites/). Verify the native headers with `pkg-config --modversion webkit2gtk-4.1 gtk+-3.0`.

From the repository root, install the locked frontend dependencies and launch the development app as a regular user.

```sh
bun install --frozen-lockfile
bun run tauri:dev
```

The development app uses the `.dev` identifier and Vite at `127.0.0.1:1420`. Build and launch the production binary with embedded assets using these commands.

```sh
bun run tauri build --no-bundle
./src-tauri/target/release/devos
```

Run frontend checks from the repository root. Run the Cargo checks from `src-tauri/` after building the frontend assets.

```sh
bun run lint
bun run typecheck
bun run test
bun run build
(cd src-tauri && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test)
```

## Linux preview packages

Build a package as a regular user with the locked Bun and Cargo dependencies.

```sh
bun run package:linux deb
bun run package:linux rpm
bun run package:linux arch
bun run package:linux release
```

Use an x86_64 build environment with the target distro's Tauri prerequisites. Build the Debian-family package on the oldest supported runtime. The RPM build requires `rpmbuild` and the Arch build uses `makepkg` (or rootless `podman` fallback on non-Arch hosts). Packages are written under `src-tauri/target/release/bundle/`, and `release` stages the three archives with `SHA256SUMS` under `src-tauri/target/release/bundle/release-0.7.0/`.

Verify an archive against its supplied SHA-256 before installing it. Run one of the following on the matching distro, then open **DevOS** from the desktop menu as your regular user.

```sh
sudo apt install ./DevOS_0.7.0_amd64.deb
sudo dnf install ./DevOS-0.7.0-1.x86_64.rpm
sudo pacman -U ./devos-0.7.0-1-x86_64.pkg.tar.zst
```

Remove the application with `sudo apt remove dev-os`, `sudo dnf remove dev-os`, or `sudo pacman -R devos`, respectively. DevOS keeps user data under `${XDG_DATA_HOME:-$HOME/.local/share}/io.github.phucphucc.devos/`. See the [Phase 7 verification notes](docs/modules/08-integrations.md#verification) for tested distro and desktop combinations.

For Intel `i915` engine load and GPU power on systems that restrict performance counters, install the optional companion with a DevOS build that includes S3.2 support. [Install, enroll, and revoke Intel GPU access](docs/modules/04-system.md#install-the-optional-intel-gpu-companion)

## Windows preview installer

On Windows 11 x64 with Rust (`x86_64-pc-windows-msvc`), Bun, Visual Studio C++ Build Tools, Windows 10/11 SDK, WebView2 Runtime, and NSIS installed, build the standard-user NSIS installer without Administrator elevation:

```powershell
bun install --frozen-lockfile
bun run package:windows
```

The script writes `src-tauri/target/release/bundle/nsis/DevOS_0.7.0_x64-setup.exe` (`currentUser` install mode), stages it alongside `DevOS_0.7.0_x64-setup.exe.sha256` and `SHA256SUMS` under `src-tauri/target/release/bundle/release-0.7.0/`, and prints its SHA-256 checksum. Run the installer as a standard user; DevOS installs under `%LOCALAPPDATA%\DevOS\` and stores private SQLite data under `%LOCALAPPDATA%\io.github.phucphucc.devos\storage\` with a Protected Owner-Only NTFS DACL. Uninstalling removes the application binary while leaving user data intact. See [Native Windows Preview](docs/modules/09-windows.md#verification).

## Documentation
Start with [AGENTS.md](AGENTS.md), [Vision](docs/VISION.md), [PRD](docs/PRD.md), [Roadmap](docs/ROADMAP.md), [Architecture](docs/ARCHITECTURE.md), [Design system](docs/DESIGN_SYSTEM.md), [Database](docs/DATABASE.md), [Security](docs/SECURITY.md), [Permissions](docs/PERMISSIONS.md), [Linux integration](docs/LINUX_INTEGRATION.md), [Process management](docs/PROCESS_MANAGEMENT.md). Module specifications live in `docs/modules/`.

DevOS is closed-source freeware (`LicenseRef-DevOS-Freeware`). Release binaries are distributed through a separate public repository.
