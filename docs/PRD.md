# Product requirements
## Personas and jobs
Single local developer: find a project, inspect Git status, open editor, identify listening ports, see resource pressure and safely manage development services.
## Priorities
| Release | Required | Deferred |
|---|---|---|
| v0.1 | App shell, registered projects, Git status, editor launcher, read-only ports, CPU/RAM | Process termination, containers, privileged operations |
| v0.2 | Owned service lifecycle, bounded logs, HTTP health, system metrics | Arbitrary process control |
| v0.3 | Docker inventory, confirmed lifecycle actions, Compose visibility | Podman writes, destructive pruning |
| v0.4 | Linux read-only inventory, user services, backed-up configuration changes | System package writes pending authorization design |
| v0.5+ | Explicit automation profiles, optional integrations | Autonomous AI/system administration |
## Shared UX requirements
Keyboard navigation, command palette, accessible focus, empty/loading/error/unsupported states, capability discovery, explicit stale timestamps. No invented status. Persistent project registry and settings. No account or Internet requirement.
## Acceptance
On Fedora Wayland, register a directory, detect a manifest without executing it, display Git status or a clear unavailable state, open a configured editor, show listening ports even when process ownership is unavailable, show sampled CPU/RAM and retain registry across restarts. Permission denial must not crash the app. All writes are explicitly initiated; no secrets in logs. Test with fixture repositories and missing tools.
## Performance targets (validate on reference hardware)
Interactive shell within 2 seconds warm start; CPU/RAM sampled every 2 seconds while visible; avoid continuous Git scans; bounded log buffers; idle monitoring reduced when hidden. Measure rather than claim compliance.
