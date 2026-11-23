# Process management
## Model
Definitions are persisted; live runs are owned by Rust supervisor. State machine: starting -> running -> stopping -> exited/failed; unknown when state cannot be verified. Each start creates a unique run ID. Serialize operations per service. Never treat PID alone as identity; use retained child handle and Linux start time where relevant.
## Launch
Resolve canonical registered project and validated cwd; preview executable and argv; explicit approval of script definition before execution. No `sh -c` construction. Repository scripts can themselves run arbitrary code; user approval is required. Capture stdout/stderr asynchronously with bounded buffers and truncation notice. No automatic restart in MVP.
## Stop
Only stop owned live runs. Use isolated process group where supported, verify group identity, send graceful termination, wait bounded timeout, then require explicit force-stop action if needed. Avoid killing unrelated/reused PIDs; descendants that escape containment may survive and must be reported. On app exit prompt to stop owned services; document that crashes can leave processes running. On restart mark previous unfinished runs unknown and never reclaim by PID alone.

## Editor launch

Editor launches use a fresh process session and discard standard streams. Rust reap support does not retain a PID for process control. DevOS rejects selected executables carrying setuid, setgid, or file capabilities. It does not set `no_new_privs` on the editor, so descendants use the session's normal privilege rules. A flag already inherited by DevOS remains in force. The Git worker still requires `no_new_privs` with Landlock. The kernel handles explicitly selected shebang executables. A plain file that the kernel cannot execute fails without a shell fallback.

After successful execution, DevOS observes the immediate child for up to two seconds without blocking the desktop thread. An early exit reports the exit code or signal. A child still running at the deadline continues independently. PID and exit status describe the immediate child, which can hand off to an already running editor. Launch details display the environment variable names only.

- `HOME` locates editor preferences and user data.
- `DISPLAY` and `WAYLAND_DISPLAY` identify the active graphical server.
- `XDG_RUNTIME_DIR` locates Wayland and other user-session sockets.
- `XDG_DATA_DIRS` and `XDG_CONFIG_HOME` locate desktop data and user configuration.
- `XDG_CURRENT_DESKTOP` and `XDG_SESSION_TYPE` identify the desktop and session backend.
- `XAUTHORITY` supports authentication to the X server.
- `DBUS_SESSION_BUS_ADDRESS` supports activation and existing-instance handoff.
- `LANG` preserves the desktop locale.
- `PATH` comes from the DevOS parent environment. DevOS keeps existing canonical absolute directories outside the selected project, in their original order. If none survive, it uses `/usr/bin:/bin`. Terminal and desktop launches may start with different paths.

The editor receives only these allowlisted variables. DevOS does not forward `SSH_AUTH_SOCK`, so a shell or tool that needs SSH agent access must establish it separately. Credentials and loader and language injection variables are excluded.
## Health and ports
Listening socket existence != HTTP health. Track protocol/address/port separately; IPv4/IPv6 and wildcard handling. Health checks only user-configured loopback HTTP(S), short timeout, bounded response, no redirects to external hosts. Do not automatically kill conflicts. Unknown ownership is valid.
## Logs
Per-run sequence and timestamp, distinct stream, bounded memory (initial target 1 MiB/run), backpressure or dropped-line marker. No persistent raw logs by default. Never claim redaction catches all secrets.
## Tests
Duplicate starts, spawn failure, immediate exit, stop during startup, child tree, PID reuse simulation, timeout, output flood, denied access, shutdown and crash recovery. Use harmless fixture processes.
