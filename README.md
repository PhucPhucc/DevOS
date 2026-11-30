# DevOS
Your development environment, under control.

DevOS is a local-first Linux desktop application for developer workspaces and local system operations. The roadmap covers project discovery, Git status, localhost services, system monitoring, containers and Linux controls.

## Status
The v0.4 workbench opens to Overview with registered projects, listening socket counts, CPU and RAM, and settings storage readiness. Workspace supports manual folder registration, stable Btrfs and POSIX root-identity verification with legacy folder reverification, manifest detection by filename, unregistering projects, on-demand Git status, and native editor launch. Services combines read-only TCP and UDP socket attribution with natively approved owned service definitions, `pidfd` and per-run subreaper lifecycle control, bounded `1 MiB`/run in-memory logs, and active loopback HTTP(S) health checks. System monitors CPU, RAM, swap, load average, local storage capacity, whole-disk I/O, non-loopback network throughput, and hardware thermal sensors. Containers provides opt-in local Docker Engine inventory (`/run/docker.sock` with `ENOENT`-only rootless fallback), label-only Compose grouping with read-only Workspace correlation, secret-free inspection, natively confirmed container `start`/`stop`/`restart`, and bounded `1 MiB`/container in-memory logs. See [Overview](docs/modules/01-overview.md), [Workspace](docs/modules/02-workspace.md), [Services](docs/modules/03-services.md), [System](docs/modules/04-system.md), and [Containers](docs/modules/05-containers.md).

Phase 5 adds the Linux workbench with OS details, installed RPM and Flatpak packages, and User and System units. User services support confirmed start, stop, and restart. Dotfiles can preview, privately back up and restore selected Niri and Foot configuration files. [Linux Control Center](docs/modules/06-linux.md)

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

## Documentation
Start with [AGENTS.md](AGENTS.md), [Vision](docs/VISION.md), [PRD](docs/PRD.md), [Roadmap](docs/ROADMAP.md), [Architecture](docs/ARCHITECTURE.md), [Design system](docs/DESIGN_SYSTEM.md), [Database](docs/DATABASE.md), [Security](docs/SECURITY.md), [Permissions](docs/PERMISSIONS.md), [Linux integration](docs/LINUX_INTEGRATION.md), [Process management](docs/PROCESS_MANAGEMENT.md). Module specifications live in `docs/modules/`.

LifeOS and ZenBudget are separate applications; optional integration is deferred. License and distribution policy are undecided.
