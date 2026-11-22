# Workspace Manager

Status: planned. Roadmap phase: 1.

## Scope
Manual project registration, bounded opt-in discovery, manifest detection, Git status, favorites and editor launch.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
Proposed command names: `register_project`, `list_projects`, `remove_project`, `scan_projects`, `get_git_status`, `launch_editor`. Finalize DTO schemas before coding; Rust validates all inputs and returns stable error codes. Use bounded work, cancellation where relevant, and capability checks. Reuse architecture and security policies.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
No execution during discovery; path deduplication; non-Git and missing editor handled; unregister preserves files. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Out of scope
Git writes, secret editor. Do not implement later-phase behavior without approval.
