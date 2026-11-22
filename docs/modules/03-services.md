# Localhost & Services

Status: planned. Roadmap phase: 2–3.

## Scope
Read-only listener list first; later approved service definitions, owned runs, logs and loopback health checks.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
Proposed command names: `list_listeners`, `start_service`, `stop_service`, `get_service_state`. Finalize DTO schemas before coding; Rust validates all inputs and returns stable error codes. Use bounded work, cancellation where relevant, and capability checks. Reuse architecture and security policies.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
Unknown ownership accepted; port conflicts never auto-killed; lifecycle and output limits tested. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Out of scope
Arbitrary process kill, remote services. Do not implement later-phase behavior without approval.
