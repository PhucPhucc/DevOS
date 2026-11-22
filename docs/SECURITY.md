# Security model
## Threats
Untrusted repository manifests, malicious filenames, shell injection, compromised renderer, secret leakage, stale PID reuse, unsafe symlinks, root-equivalent Docker access, malicious logs and destructive configuration changes.
## Controls
No root app, generic shell IPC, remote privileged webviews or telemetry. Validate all IPC in Rust; CSP and minimal Tauri capabilities; no unrestricted filesystem/shell plugins. Use argument arrays with shell disabled, canonical paths plus containment checks, explicit user approval of commands, no automatic execution on discovery. Treat repo scripts and logs as untrusted. Never render logs as HTML; escape control sequences where appropriate. Avoid inherited sensitive environment variables where practical; never dump env or process command lines; redaction is best effort, not a guarantee. Restrict logs and local data to owner access where practical.
## Destructive actions
Confirm exact action and target. Revalidate identity before execution; handle races. No arbitrary process termination in MVP. No Docker prune, volume deletion, package upgrade or recursive file deletion in early releases. Docker socket access can imply host-level power; never auto-add users to docker group or change socket permissions.
## Privilege
Do not invoke sudo via renderer or collect passwords. Future privileged actions require separate design using narrowly scoped system authorization (e.g. polkit), with explicit review. Prefer read-only and user-scoped D-Bus operations.
## Verification
Test injection strings, path traversal, symlink escape, denied permissions, stale process identities, oversized output, unsafe URL schemes, unexpected DTOs and missing binaries. Report vulnerabilities privately until disclosure policy is established.
