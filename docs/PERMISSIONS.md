# Permissions and capability policy
Tauri capability files must be reviewed per window; expose only necessary core/plugin permissions. Custom Rust commands also require explicit application-level validation and scope checks; capability configuration alone is not an authorization policy. Do not enable shell execute, arbitrary fs or remote origins.
| Action | Policy |
|---|---|
| Read registered project metadata | User-selected root; bounded scan; no execution |
| Launch editor | Explicit user click, installed GIO app ID, verified registered folder |
| Read ports/metrics | Unprivileged; unknown on denied data |
| Start owned service (Phase 3) | Explicitly approved executable, shell-free arguments, and verified working directory |
| Run automation (Phase 6) | Explicitly approved steps, executables, shell-free arguments, and verified working directories |
| Stop owned service | Live run ID and verified ownership; confirmation when disruptive |
| Docker list | User-enabled integration, existing socket permissions |
| Docker start/stop | Target-specific confirmation; no permission escalation |
| systemd user service | Explicit action, user scope only initially |
| Dotfile write | Approved exact path, preview, backup, restore |
| System package writes | Disabled until privilege model reviewed |
Never request blanket sudo. Permission errors must name the missing capability and safe manual alternatives, not modify host permissions automatically. Settings show available/denied/unsupported states. Test renderer cannot invoke unintended operations.
