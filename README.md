<h1><img src="docs/assets/branding/devos-logo.png" alt="DevOS" width="420"></h1>

Your development environment, under control.

DevOS (`0.7.0`) is a local-first desktop workbench for developer projects, local services, containers, and host operations on **Linux (`x86_64`)** and **Windows 11 (`x64`)**. It runs offline as a regular user with no cloud account, no telemetry, and no root or elevated Administrator daemon.

## Features

DevOS organizes eight keyboard-accessible views (`Ctrl+1`–`Ctrl+8`) into sidebar sections alongside a `Ctrl+K` command palette, `/` search focus, and `Ctrl+R` refresh.

### Workbench

- **Overview (`Ctrl+1`)** — Summarizes registered projects, listening TCP/UDP socket counts, live CPU and RAM usage, and local SQLite storage readiness. [Overview](docs/modules/01-overview.md)
- **Workspace (`Ctrl+2`)** — Manual folder registration through native dialogs, stable root-identity verification (Btrfs/POSIX on Linux; `ntfs:v1:`/`refs:v1:` on Windows) with legacy reverification, filename-only manifest detection, on-demand Git status in a confined read-only Gitoxide worker (Landlock on Linux; Job Object on Windows; `.env` excluded), and shell-free editor launch (GIO desktop ID on Linux; verified `.exe` on Windows). [Workspace](docs/modules/02-workspace.md)
- **Services (`Ctrl+3`)** — Split into **Owned services** and **Listening ports** tabs with on-demand inspection. Combines read-only IPv4/IPv6 TCP and UDP listener attribution (linked to registered Workspace projects) with natively approved, shell-free owned services (`pidfd`/subreaper on Linux; Win32 Job Object + IOCP on Windows), bounded `1 MiB`/run in-memory logs, and loopback HTTP(S) health checks. [Services](docs/modules/03-services.md)

### Host & Runtime

- **System (`Ctrl+4`)** — Six tabs (**Overview**, **CPU & Memory**, **Network**, **Storage**, **GPU**, and **Processes**) with **Adaptive** (slows when unfocused, pauses when hidden or off-workspace) and **Continuous** sampling modes. Monitors CPU, RAM, swap/pagefile, local storage capacity, whole-disk I/O, non-loopback network throughput, optional GPU telemetry (demand-gated), and demand-gated process inventory with natively confirmed same-user single-process termination (`SIGTERM`/`SIGKILL` via `PidFd` on Linux; `WM_CLOSE`/`TerminateProcess` on Windows, protecting Owned Services and critical session/compositor processes). [System](docs/modules/04-system.md)
- **Containers (`Ctrl+5`)** — Opt-in local Docker Engine integration (disabled by default in **Settings → Integrations**) over `/run/docker.sock` (with `ENOENT`-only rootless fallback) on Linux or `\\.\pipe\docker_engine` on Windows. Includes **Containers**, **Images**, **Networks**, and **Volumes** tabs, label-only Compose grouping correlated with Workspace projects, secret-free **Details**, natively confirmed `start`/`stop`/`restart`, and bounded `1 MiB`/container streaming **Logs**. [Containers](docs/modules/05-containers.md)
- **Linux / Windows (`Ctrl+6`)** — Adaptive Host Control Center:
  - **Linux**: OS identity, installed native packages (`rpm`, `dpkg`, or `pacman`) plus Flatpak (user and system), systemd User and System units (with confirmed start/stop/restart for eligible User services), and preview, private SHA-256 backup, and atomic restore for selected Niri and Foot configuration files. [Host Control Center](docs/modules/06-linux.md)
  - **Windows**: OS edition/build and Developer environment flags (Developer Mode, Win32 long paths, WSL), 3-hive Registry `Uninstall` packages (`Current user`, `System (x64)`, `System (x86)`), read-only Windows SCM User/System services, and read-only portable dotfile backup metadata. [Windows Parity](docs/modules/09-windows.md)

### Automation & Settings

- **Profiles (`Ctrl+7`)** — Saved ordered profiles (up to 12 steps) targeting approved DevOS Owned Services (Linux and Windows) and systemd User services (Linux), with live target previews bound to SHA-256 preview tokens, native confirmation, sequential execution, cancellation of unclaimed steps, and quit-prompt coordination. [Automation & Profiles](docs/modules/07-automation.md)
- **Settings (`Ctrl+8`)** — **Appearance** (`System` / `Reduced` motion), **Integrations** (Docker toggle), **Monitoring** (`Adaptive` / `Continuous` mode and four saved intervals), **Storage** readiness, and **Shortcuts** reference.

## Platform support and boundaries

| Area | Linux (`x86_64`) | Windows 11 (`x64`) |
|---|---|---|
| Shell & visibility pausing | Wayland/GTK + Niri workspace hint | Native Win32 + `DWMWA_CLOAKED` / `IsIconic` |
| Private storage | Owner-only XDG SQLite (`0700`/`0600`) | Protected Owner-Only NTFS DACL SQLite |
| Workspace, Git & editor launch | Btrfs/POSIX identity, Landlock Gitoxide, GIO | `ntfs:v1:`/`refs:v1:`, Job-Object Gitoxide, `.exe` |
| Owned services & health checks | `pidfd` + subreaper, `1 MiB` logs, HTTP(S) | Job Object + IOCP, `1 MiB` logs, SChannel HTTP(S) |
| Listening ports & attribution | `/proc` TCP/UDP + Workspace correlation | `GetExtendedTcp/UdpTable` + SID/NTFS attribution |
| System telemetry & GPU | CPU, RAM, swap, load, storage, disk/net I/O, thermals, GPU (+ optional Intel companion) | CPU, RAM, pagefile, storage, disk/net I/O, DXGI/PDH GPU (+ optional `nvidia-smi.exe`) |
| Process inventory & signaling | `/proc` + confirmed `PidFd` `SIGTERM`/`SIGKILL` | Toolhelp (`PROCESS_QUERY_LIMITED_INFORMATION`) + `WM_CLOSE`/`TerminateProcess` |
| Containers (opt-in) | `/run/docker.sock` (+ rootless fallback) | `\\.\pipe\docker_engine` (pinned local named pipe) |
| Host Control Center (`Ctrl+6`) | OS, RPM/`dpkg`/`pacman`/Flatpak, systemd units (User actions), Niri/Foot dotfiles | OS & Dev flags, 3-hive Registry packages, read-only SCM services, read-only portable backup metadata |
| Automation & Profiles (`Ctrl+7`) | Approved Owned Services + systemd User units | Approved Owned Services (`systemd --user` steps truthfully `UNAVAILABLE`) |

- **Truthful unavailable states on Windows**: `loadAverage`, hardware `thermals`, Windows SCM service mutations, `systemd --user` profile execution, and Linux dotfile preview/backup/restore return explicit unavailable states rather than simulated data.
- **Out of scope / deferred**: Bounded project auto-discovery, Workspace favorites, Podman parity, macOS, cloud sync, and external app integrations. See [Roadmap](docs/ROADMAP.md).
- **Verified combinations**: Linux packages and sessions are recorded in [Linux distribution adapters](docs/modules/08-integrations.md#verification) and [Changelog](docs/CHANGELOG.md); Windows 11 x64 verification is recorded in [Windows verification](docs/modules/09-windows.md#verification).

## Security model

- **Unprivileged only**: DevOS refuses to run as `root` on Linux or as an elevated Administrator token on Windows.
- **Scoped IPC & strict CSP**: The main webview is limited to 52 typed Tauri 2 commands with no remote content, no generic renderer-to-shell bridge, and separate development and production Content Security Policies.
- **Shell-free execution & native confirmation**: Service launches, editor launches, container lifecycle actions, process termination, unit actions, dotfile restores, and profile runs use shell-free argument arrays and native OS dialogs (GTK on Linux; plain-text `TaskDialogIndirect` on Windows).
- **Privacy by default**: `.env` files are excluded from Git status, container environment values and CLI secrets are scrubbed from inspection and logs, recognized credentials are masked in dotfile previews, and SQLite databases are restricted to the current user.

See [Security](docs/SECURITY.md) and [Permissions](docs/PERMISSIONS.md) for full details.

## Development and build

DevOS is built with **Tauri 2**, **Rust** (edition 2024), **SQLx** (bundled SQLite), **React 19**, **Vite 8**, **TypeScript 5.9**, **Tailwind CSS v4**, **TanStack Router & Query**, and **Bun**.

### Prerequisites

- **Common**: Stable Rust with `rustfmt` and `clippy`, and [Bun](https://bun.sh/).
- **Linux**: [Tauri Linux prerequisites](https://v2.tauri.app/start/prerequisites/). Verify native headers with `pkg-config --modversion webkit2gtk-4.1 gtk+-3.0`.
- **Windows 11 (`x64`)**: Rust (`x86_64-pc-windows-msvc`), Visual Studio C++ Build Tools, Windows 10/11 SDK, WebView2 Runtime, and NSIS (for installer packaging).

### Run and build locally

From the repository root, install the locked frontend dependencies and launch the development app as a regular user:

```sh
bun install --frozen-lockfile
bun run tauri:dev
```

The development build uses the `io.github.phucphucc.devos.dev` identifier and serves Vite strictly on `127.0.0.1:1420`. Build and launch the standalone production binary with embedded assets:

```sh
bun run tauri build --no-bundle
./src-tauri/target/release/devos      # Linux
.\src-tauri\target\release\devos.exe  # Windows
```

### Quality gates

Run frontend checks from the repository root, then run the Rust workspace checks from `src-tauri/` after building frontend assets:

```sh
bun run lint
bun run typecheck
bun run test
bun run build
(cd src-tauri && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test)
```

## Linux packages (`0.7.0`)

Build native `x86_64` packages as a regular user with locked Bun and Cargo dependencies:

```sh
bun run package:linux deb
bun run package:linux rpm
bun run package:linux arch
bun run package:linux release
```

Use an `x86_64` environment with the target distro's Tauri prerequisites (build `.deb` on the oldest supported runtime). `rpm` requires `rpmbuild` and `arch` uses `makepkg` (or rootless `podman` fallback on non-Arch hosts). Each build verifies that the release binary embeds the Linux production CSP (`connect-src ipc:;`) with no development origins or `.dev` identifier.

`release` stages all three archives and `SHA256SUMS` under `src-tauri/target/release/bundle/release-0.7.0/` (optionally signing the RPM and generating `SHA256SUMS.asc` when `DEVOS_GPG_KEY_ID` is set).

Verify an archive against `SHA256SUMS` before installing, then launch **DevOS** from your desktop menu as a regular user:

```sh
sudo apt install ./DevOS_0.7.0_amd64.deb
sudo dnf install ./DevOS-0.7.0-1.x86_64.rpm
sudo pacman -U ./devos-0.7.0-1-x86_64.pkg.tar.zst
```

Remove DevOS with `sudo apt remove dev-os`, `sudo dnf remove dev-os`, or `sudo pacman -R devos`. User data is preserved under `${XDG_DATA_HOME:-$HOME/.local/share}/io.github.phucphucc.devos/`.

For Intel `i915` GPU engine load and power on systems that restrict performance counters, optional companion packages can be built via `bun run package:linux intel-gpu-deb|intel-gpu-rpm|intel-gpu-arch`. See [Install, enroll, and revoke Intel GPU access](docs/modules/04-system.md#install-the-optional-intel-gpu-companion).

## Windows installer (`0.7.0`)

On Windows 11 (`x64`), build the standard-user NSIS installer without Administrator elevation:

```powershell
bun install --frozen-lockfile
bun run package:windows
```

`scripts/package-windows.ps1` builds the `currentUser` NSIS installer (`src-tauri/target/release/bundle/nsis/DevOS_0.7.0_x64-setup.exe`) with an embedded silent WebView2 bootstrapper (`embedBootstrapper`), verifies the embedded Windows production CSP (`connect-src ipc: http://ipc.localhost;`) and clean WinSxS application manifest, stages the installer with `DevOS_0.7.0_x64-setup.exe.sha256` into `src-tauri/target/release/bundle/release-0.7.0/`, and merges its checksum into `SHA256SUMS`.

Run the installer as a standard user. DevOS installs under `%LOCALAPPDATA%\DevOS\` and stores private SQLite data under `%LOCALAPPDATA%\io.github.phucphucc.devos\storage\` with a Protected Owner-Only NTFS DACL. Uninstalling removes the application binary while leaving user data intact. See [Windows verification](docs/modules/09-windows.md#verification).

## CI/CD and releases

GitHub Actions ([ci-release.yml](.github/workflows/ci-release.yml)) runs Linux (`ubuntu-24.04`) and Windows (`windows-latest`) quality gates on pull requests and pushes to `main`. When a push to `main` introduces a new synchronized `X.Y.Z` version whose `vX.Y.Z` git tag does not exist yet, the workflow automatically:

1. Builds all four `x86_64` installers (`DevOS-<version>-1.x86_64.rpm`, `DevOS_<version>_amd64.deb`, `devos-<version>-1-x86_64.pkg.tar.zst`, and `DevOS_<version>_x64-setup.exe`).
2. Verifies package metadata and creates a unified `SHA256SUMS`.
3. Tags the tested commit as `v<version>` and publishes the official GitHub Release with release notes extracted from [Changelog](docs/CHANGELOG.md).

To prepare a new release locally before pushing to `main`:

```sh
bun run version:bump <patch|minor|major|X.Y.Z>
# Add a "## X.Y.Z" section to docs/CHANGELOG.md, commit, and push to main
```

You can also run the workflow manually via `workflow_dispatch` with `dry_run: true` to build and inspect all four installers without tagging or publishing.

## Documentation

- **Project & planning**: [AGENTS.md](AGENTS.md), [Vision](docs/VISION.md), [PRD](docs/PRD.md), [Roadmap](docs/ROADMAP.md), [Changelog](docs/CHANGELOG.md)
- **Architecture & UI**: [Architecture](docs/ARCHITECTURE.md), [Design system](docs/DESIGN_SYSTEM.md), [Desktop UI guidelines](docs/DESKTOP_UI_GUIDELINES.md), [Database](docs/DATABASE.md)
- **Security & platform**: [Security](docs/SECURITY.md), [Permissions](docs/PERMISSIONS.md), [Linux integration](docs/LINUX_INTEGRATION.md), [Process management](docs/PROCESS_MANAGEMENT.md)
- **Module specifications**: `docs/modules/` ([00 Foundation](docs/modules/00-foundation.md) through [09 Windows](docs/modules/09-windows.md))

## License

DevOS is closed-source freeware (`LicenseRef-DevOS-Freeware`). Prebuilt release installers are published directly via GitHub Releases on this repository.
