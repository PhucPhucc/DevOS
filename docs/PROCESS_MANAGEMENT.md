# Process management
## Model
Definitions are persisted; live runs are owned by Rust supervisor. State machine: starting -> running -> stopping -> exited/failed; unknown when state cannot be verified. Each start creates a unique run ID. Serialize operations per service. Never treat PID alone as identity; use retained child handle and Linux start time where relevant.
## Launch
Resolve canonical registered project and validated cwd; preview executable and argv; explicit approval of script definition before execution. No `sh -c` construction. Repository scripts can themselves run arbitrary code; user approval is required. Capture stdout/stderr asynchronously with bounded buffers and truncation notice. No automatic restart in MVP.
## Stop
Only stop owned live runs. Use isolated process group where supported, verify group identity, send graceful termination, wait bounded timeout, then require explicit force-stop action if needed. Avoid killing unrelated/reused PIDs; descendants that escape containment may survive and must be reported. On app exit prompt to stop owned services; document that crashes can leave processes running. On restart mark previous unfinished runs unknown and never reclaim by PID alone.

## Editor launch

Editor launches use a fresh process session and discard standard streams. Rust reap support does not retain a PID for process control. Linux `no_new_privs` prevents gaining privileges through the selected binary. The kernel handles explicitly selected shebang executables. A plain file that the kernel cannot execute fails without a shell fallback.

- `HOME` locates editor preferences and user data.
- `DISPLAY` and `WAYLAND_DISPLAY` identify the active graphical server.
- `XDG_RUNTIME_DIR` locates Wayland and other user-session sockets.
- `XAUTHORITY` supports authentication to the X server.
- `DBUS_SESSION_BUS_ADDRESS` supports activation and existing-instance handoff.
- `LANG` preserves the desktop locale.
- The fixed `PATH=/usr/bin:/bin` supports executables that rely on system utilities.
## Health and ports
Listening socket existence != HTTP health. Track protocol/address/port separately; IPv4/IPv6 and wildcard handling. Health checks only user-configured loopback HTTP(S), short timeout, bounded response, no redirects to external hosts. Do not automatically kill conflicts. Unknown ownership is valid.
## Logs
Per-run sequence and timestamp, distinct stream, bounded memory (initial target 1 MiB/run), backpressure or dropped-line marker. No persistent raw logs by default. Never claim redaction catches all secrets.
## Tests
Duplicate starts, spawn failure, immediate exit, stop during startup, child tree, PID reuse simulation, timeout, output flood, denied access, shutdown and crash recovery. Use harmless fixture processes.
