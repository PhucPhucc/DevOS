# Automation & Profiles

Status: planned. Roadmap phase: 6.

## Scope
User-authored ordered steps using typed approved actions; preview, run, cancel, step results.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
Proposed command names: `list_profiles`, `preview_profile`, `run_profile`, `cancel_profile`. Finalize DTO schemas before coding; Rust validates all inputs and returns stable error codes. Use bounded work, cancellation where relevant, and capability checks. Reuse architecture and security policies.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

## Acceptance criteria
No arbitrary shell step; stop on failure by default; cancellation and partial results; no fictitious rollback. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Out of scope
Autonomous execution, scheduled privileged actions. Do not implement later-phase behavior without approval.
