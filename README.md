# DevOS
Your development environment, under control.

DevOS is a planned local-first Linux desktop application unifying project discovery, Git status, localhost services, system monitoring, containers and Linux controls. It is not a Linux distribution or an IDE.

## Status
Documentation baseline only; implementation not started. First milestone: manually registered projects, Git status, IDE launcher, listening ports, CPU and memory overview.

## Stack and setup plan
Tauri 2 + Rust, React + Vite + TypeScript, Bun, SQLite/SQLx. Install Rust stable, Bun and Fedora prerequisites documented by [Tauri](https://v2.tauri.app/start/prerequisites/). Verify Fedora release and package availability before installing dependencies. After the foundation is implemented, intended commands are `bun install`, `bun run tauri dev`, `bun run tauri build`. These commands are not yet guaranteed to exist.

## Documentation
Start with [AGENTS.md](AGENTS.md), [Vision](docs/VISION.md), [PRD](docs/PRD.md), [Roadmap](docs/ROADMAP.md), [Architecture](docs/ARCHITECTURE.md), [Design system](docs/DESIGN_SYSTEM.md), [Database](docs/DATABASE.md), [Security](docs/SECURITY.md), [Permissions](docs/PERMISSIONS.md), [Linux integration](docs/LINUX_INTEGRATION.md), [Process management](docs/PROCESS_MANAGEMENT.md). Module specifications live in `docs/modules/`.

LifeOS and ZenBudget are separate applications; optional integration is deferred. License and distribution policy are undecided.
