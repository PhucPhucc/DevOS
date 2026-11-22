# Container Manager

Status: planned. Roadmap phase: 4.

## Scope
Opt-in Docker inventory, images, networks, volumes, Compose grouping; later confirmed start/stop/restart and logs.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
Proposed command names: `list_containers`, `get_container_details`, `container_action`. Finalize DTO schemas before coding; Rust validates all inputs and returns stable error codes. Use bounded work, cancellation where relevant, and capability checks. Reuse architecture and security policies.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
Missing socket and denied permissions clear; target revalidated; logs bounded; no destructive prune. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Out of scope
Podman writes, volume removal, image pull automation. Do not implement later-phase behavior without approval.
