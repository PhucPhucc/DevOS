# Permissions and capability policy
Tauri capability files must be reviewed per window; expose only necessary core/plugin permissions. Custom Rust commands also require explicit application-level validation and scope checks; capability configuration alone is not an authorization policy. Do not enable shell execute, arbitrary fs or remote origins.
| Action | Policy |
|---|---|
| Read registered project metadata | User-selected root; bounded scan; no execution |
| Launch editor | Explicit user action, approved executable and argv |
| Read ports/metrics | Unprivileged; unknown on denied data |
| Start owned service | Explicit approved definition and working directory |
| Stop owned service | Live run ID and verified ownership; confirmation when disruptive |
| Docker list | User-enabled integration, existing socket permissions |
| Docker start/stop | Target-specific confirmation; no permission escalation |
| systemd user service | Explicit action, user scope only initially |
| Dotfile write | Approved exact path, preview, backup, restore |
| System package writes | Disabled until privilege model reviewed |
Never request blanket sudo. Permission errors must name the missing capability and safe manual alternatives, not modify host permissions automatically. Settings show available/denied/unsupported states. Test renderer cannot invoke unintended operations.
