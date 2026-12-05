# Permissions and capability policy
Tauri capability files must be reviewed per window; expose only necessary core/plugin permissions. Custom Rust commands also require explicit application-level validation and scope checks; capability configuration alone is not an authorization policy. Do not enable shell execute, arbitrary fs or remote origins.
| Action | Policy |
|---|---|
| Read registered project metadata | User-selected root; bounded scan; no execution |
| Launch editor | Explicit user click, installed GIO app ID (Linux) or canonical fixed-drive `.exe` app ID (Windows), verified registered folder, shell-free handoff |
| Read ports/metrics | Unprivileged; unknown on denied data (Linux `/proc`/`/sys`; Windows IP Helper, Win32 telemetry, DXGI/PDH, optional pinned `System32\nvidia-smi.exe`, `PROCESS_QUERY_LIMITED_INFORMATION` + `TOKEN_QUERY` only, zero `PROCESS_VM_READ`) |
| Start owned service (Phase 3) | Explicitly approved executable, shell-free arguments, and verified working directory |
| Run automation (Phase 6) | Owning instance and native confirmation of the exact ordered targets. Owned-service starts reuse the reviewed approval and launch verification. Systemd actions remain User-scope and reject observed reloads. |
| Stop owned service | Live run ID and verified ownership; confirmation when disruptive |
| End or kill a same-UID process | Scoped `signal_system_process` command; same effective UID, `PidFd` + `(pid, starttime)` identity revalidation, self/subprocess/ancestor/session/compositor and Owned Service guards, and native GTK confirmation before single-process `SIGTERM`/`SIGKILL` |
| Docker list | User-enabled integration, existing socket permissions |
| Docker start/stop | Target-specific confirmation; no permission escalation |
| Read OS and installed packages | Unprivileged local reads using fixed queries |
| Observe desktop visibility | The local `main` webview can receive a polling hint for its own window. The Niri adapter sends only a fixed read-only subscription to a same-user socket; the Windows adapter checks its own live `HWND` via `DWMWA_CLOAKED` and `IsIconic`. |
| Read systemd units | Unprivileged User or System bus reads through the scoped `list_units` command |
| Start, stop or restart a systemd user service | Native confirmation for the exact service and action, then revalidate against the current user's manager and reject observed daemon reloads |
| Preview and back up a dotfile | Explicit preview of an allowlisted user file, native confirmation for backup, private target storage and post-confirmation source revalidation |
| Restore a dotfile | Checksum-verified backup, reviewed original path, native confirmation and source revalidation. Back up the current file and verify that its group, mode and POSIX access ACL can be reproduced before replacing it. |
| System package writes | Disabled until privilege model reviewed |
Never request blanket sudo. Permission errors must name the missing capability and safe manual alternatives, not modify host permissions automatically. Settings show available/denied/unsupported states. Test renderer cannot invoke unintended operations.
