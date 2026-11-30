# Linux Distribution & Desktop Adapters

Status: planned. Roadmap phase: 7.

## Scope
Expand DevOS beyond Fedora to major Linux distributions (Debian/Ubuntu-based and Arch-based) with read-only package adapters (`dpkg-query`, `pacman -Q`), distributable packaging (`.deb`, `AppImage`, RPM/AUR evaluation), and Wayland compositor/visibility adapters (GNOME Wayland, KDE, Niri/Noctalia, Hyprland/Sway) to improve attention-gated polling and desktop compatibility.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Hide or clearly mark distro-specific package sources that are not present on the current host.

## Native contract
Proposed command names: `Contracts TBD after review`. Finalize DTO schemas before coding; Rust validates all inputs and returns stable error codes. Use bounded work, cancellation where relevant, and capability checks. Reuse architecture and security policies.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Package adapters must run strictly read-only without network refresh or privilege escalation. No new dependency without justification.

## Acceptance criteria
Read-only package inventory works across Fedora (`rpm`), Debian/Ubuntu (`dpkg`), Arch (`pacman`), and Flatpak; missing tools report clean unavailable states without crashing; packaged builds install and run on Fedora, Ubuntu/Debian, and Arch Wayland sessions. Add adapter fixtures, success and failure tests; document actual results.

## Out of scope
External application integrations (LifeOS, OpenDeck), Podman parity, unapproved remote control, and native Windows support (deferred to a separate future evaluation if needed). Do not implement later-phase behavior without approval.
