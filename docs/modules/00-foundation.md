# Foundation

Status: planned. Roadmap phase: 0.

## Scope
Tauri shell, SQLite migrations, IPC error envelope, capability discovery, mockable adapters, design tokens.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
Proposed command names: `get_capabilities`, `get_settings`, `update_settings`. Finalize DTO schemas before coding; Rust validates all inputs and returns stable error codes. Use bounded work, cancellation where relevant, and capability checks. Reuse architecture and security policies.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
Fresh database and upgrade tests; denied capability visible; frontend and Rust build; no generic shell IPC. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Out of scope
All operational modules. Do not implement later-phase behavior without approval.
