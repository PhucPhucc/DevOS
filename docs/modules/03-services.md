# Localhost & Services

Status: planned. Roadmap phase: 2–3.

## Scope
Read-only listener list first; later approved service definitions, owned runs, logs and loopback health checks.

### Phase 2 checkpoint plan

- Read the socket tables for counts and endpoints independently of process attribution. Overview uses counts only. Services refreshes endpoints about every two seconds while active, with process attribution on its own proposed ten-second interval. This gives newly bound ports prompt visibility and limits repeated descriptor walks. Match returned attribution to the current socket identity before displaying it.
- Before closing checkpoint 2, measure descriptor scan wall time and CPU time on the reference machine during normal browser and IDE use. Compare counts-only sampling with attribution enabled and cross-check socket rows and available owners against `ss -ltnup`. Start with a proposed p95 budget of 50 ms of CPU per ten-second cycle (0.5% of one core) and 250 ms wall time. If scans exceed that budget, report the results and propose on-demand attribution before accepting continuous scans.
- Use this scope note on the Services screen.

  > This list shows sockets visible in DevOS’s network namespace. A Docker-published port may appear as `docker-proxy` or may have no host listener here. Sockets in separate container or Flatpak network namespaces are outside this list.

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
