# Design system — Precision Technology
Dark-first, light theme supported eventually. Compact but readable, inspired by developer tools without copying their branding. Use semantic tokens and shared primitives.
| Token | Dark initial value |
|---|---|
| canvas | #09090B |
| surface | #18181B |
| border | #27272A |
| text | #F4F4F5 |
| muted | #A1A1AA |
| accent | #818CF8 |
| success | #22C55E |
| warning | #F59E0B |
| danger | #FB7185 |
Use system sans or Inter; system monospace for paths/logs. Base 14px; 12px metadata; 18–24px headings. Spacing 4/8/12/16/24/32px; radii 6–10px. Verify contrast, visible focus, reduced motion and text labels for statuses.
## Shell
Sidebar: Overview, Workspace, Services, System, Containers, Linux, Profiles, Settings. Hide unavailable modules or mark them planned clearly. Main area with toolbar and detail panel; command palette Ctrl+K; no global shortcuts without opt-in. Support resizing; target 900x600 minimum initial layout, test smaller windows and HiDPI.
## Components
ProjectRow, StatusIndicator, MetricCard, DataTable, LogViewer, EmptyState, ErrorState, ConfirmDialog, CapabilityBanner, SearchInput. Numeric units explicit; charts labelled; unknown is not zero. Logs plain text, virtualized/bounded. Destructive confirmation names exact target and effect. Motion 120–200ms, no excessive chart animation.
## Review
Use UI UX Pro Max for a proposed token/component plan before implementation; do not let skill suggestions override safety or stack. Test keyboard-only and contrast.
