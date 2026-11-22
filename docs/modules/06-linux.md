# Linux Control Center

Status: planned. Roadmap phase: 5.

## Scope
OS information, installed packages, systemd inventory, user-service actions, dotfile preview and backup/restore.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
Proposed command names: `get_os_info`, `list_packages`, `list_units`, `user_unit_action`, `preview_config_change`. Finalize DTO schemas before coding; Rust validates all inputs and returns stable error codes. Use bounded work, cancellation where relevant, and capability checks. Reuse architecture and security policies.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
No sudo; system actions read-only; valid backup before change; restore hash verified; symlinks handled safely. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Out of scope
Package upgrades, system service writes. Do not implement later-phase behavior without approval.
