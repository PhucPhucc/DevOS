# Overview

Status: planned. Roadmap phase: 2.

## Scope
Summarize registered projects, listener counts, CPU/RAM and capability states; timestamps and refresh.

## UX
Provide clear primary action, keyboard navigation, loading/empty/error/unsupported states, timestamp for sampled data and explicit pending state for mutations. Use shared design system. Never display mock operational data as real. Confirm disruptive actions with exact target.

## Native contract
Proposed command names: `get_overview`, `get_system_snapshot`. Finalize DTO schemas before coding; Rust validates all inputs and returns stable error codes. Use bounded work, cancellation where relevant, and capability checks. Reuse architecture and security policies.

## Data and dependencies
Foundation required. Persist configuration only using DATABASE.md; obtain live status from native adapters. Overview depends on actual workspace and metrics implementations. Service and container modules follow PROCESS_MANAGEMENT.md and PERMISSIONS.md. No new dependency without justification.

Checkpoint 3 uses the shell’s shared CPU/RAM scheduler and the count-only socket-table path. The listener card does not trigger a process descriptor scan. The count covers DevOS’s network namespace and carries the socket-table coverage, failure, and sample timestamp independently of the other cards. See the [Services checkpoint plan](03-services.md#phase-2-checkpoint-plan) for the namespace wording and attribution cost gate.

## Acceptance criteria
Unavailable values shown as unknown; no duplicate polling; partial failures isolated. Add adapter fixtures, success and failure tests; demonstrate a Fedora smoke test where possible. Document actual results.

## Out of scope
Predictive analytics. Do not implement later-phase behavior without approval.
