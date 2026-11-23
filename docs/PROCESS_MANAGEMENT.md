# Process management
## Model
Definitions are persisted; live runs are owned by Rust supervisor. State machine: starting -> running -> stopping -> exited/failed; unknown when state cannot be verified. Each start creates a unique run ID. Serialize operations per service. Never treat PID alone as identity; use retained child handle and Linux start time where relevant.
## Strict execution for Phase 3 services and Phase 6 automation
Resolve canonical registered project and validated cwd; preview executable and argv; explicit approval of script definition before execution. No `sh -c` construction. Repository scripts can themselves run arbitrary code; user approval is required. Capture stdout/stderr asynchronously with bounded buffers and truncation notice. No automatic restart in MVP.
## Stop
Only stop owned live runs. Use isolated process group where supported, verify group identity, send graceful termination, wait bounded timeout, then require explicit force-stop action if needed. Avoid killing unrelated/reused PIDs; descendants that escape containment may survive and must be reported. On app exit prompt to stop owned services; document that crashes can leave processes running. On restart mark previous unfinished runs unknown and never reclaim by PID alone.

## Opening an editor

Editor launch intentionally follows the file-manager trust model. The user clicks an installed application or opens a project with a previously saved choice. DevOS verifies the registered directory and passes its absolute path as a local file to GIO with the GDK launch context. GIO owns desktop entry expansion, launch environment and activation. The desktop responds with acceptance or a launch error. DevOS does not supervise the editor process or infer that a window opened. Git status still uses the separate Landlock-confined worker with `no_new_privs`.

## Health and ports
Listening socket existence != HTTP health. Track protocol/address/port separately; IPv4/IPv6 and wildcard handling. Health checks only user-configured loopback HTTP(S), short timeout, bounded response, no redirects to external hosts. Do not automatically kill conflicts. Unknown ownership is valid.
## Logs
Per-run sequence and timestamp, distinct stream, bounded memory (initial target 1 MiB/run), backpressure or dropped-line marker. No persistent raw logs by default. Never claim redaction catches all secrets.
## Tests
Duplicate starts, spawn failure, immediate exit, stop during startup, child tree, PID reuse simulation, timeout, output flood, denied access, shutdown and crash recovery. Use harmless fixture processes.
