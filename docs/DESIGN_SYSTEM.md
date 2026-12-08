# Design system — Precision Technology

DevOS is a dark-first desktop workbench. Use semantic tokens and shared primitives across modules. Light theme support remains planned.

## Foundation tokens

| Token | Dark value |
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

## Extended Surface & Interaction Tokens

| Token | Dark value | Use |
|---|---|---|
| surface-subtle | #111114 | Sidebar, status bar, table headers, inset regions |
| surface-elevated | #1F1F23 | Popovers, dialogs, command palette |
| border-subtle | #1F1F23 | Hairline row dividers in tables and lists |
| hover | #1D1D22 | Interactive surface on pointer hover |
| active | #26262C | Pressed or selected surface |
| border-selected | #383842 | Neutral border for the selected row or item |
| focus-ring | #818CF8 | Visible `2px solid` outline with `1px` offset |

## Typography & Density

- Use system sans or locally bundled Inter. Use system monospace for paths, ports, PIDs, and logs. Web fonts are prohibited.
- Apply `font-variant-numeric: tabular-nums` to numeric data, including metrics, ports, counts, and timestamps.
- Use 14px base text and sidebar navigation, 16px sidebar branding and project row titles, 20px view titles, 18px inspector and dialog titles, and 17px section/card headings. Use 32px and 28px for primary KPIs and 20px (17px–18px secondary) for subsystem, Overview, and Git telemetry values. Use 15px for primary table identifiers and group summaries, 13px for toolbar controls and secondary table cells, 12px for uppercase table/section labels, metadata, paths, logs, and status bar text, and an 11px floor for keycaps and compact tags.
- Give search and filter controls enough vertical padding to separate them visually from the sections below.
- Space inset rows by 3–4px, with a 2px gap in the compact Overview project list. Use 8px or more of vertical padding to separate rows in hairline lists and tables.
- Use 4–6px radii for controls, 6–8px for floating panels, and 0px for panes separated by a 1px hairline.
- Use text labels alongside status colors and keep focus visible on every interactive surface.

## Desktop Workbench Shell

The redesign targets a native window of 1180×760 with `minWidth: 900` and `minHeight: 600`. The renderer must remain usable at 640×460 when constrained. Retain native window-manager decorations (`decorations: true`) for Fedora GNOME and Niri Wayland and verify HiDPI scaling.

Use a fixed `height: 100vh` shell with `overflow: hidden`. The shell has four regions.

| Region | Size and behavior |
|---|---|
| Sidebar | 200px wide with subtle uppercase section headers (`Workbench`, `Host & Runtime`, `Automation`) and `Settings` pinned to the bottom. Collapse to a 52px icon rail with 1px section dividers below 760px and accessible labels. |
| Contextual Top Bar | 44px high. Hold the current view title and its toolbar actions with vertical padding. |
| Workspace Canvas | Fill the available area edge to edge. Use independently scrolling panes for data and avoid a centered `max-width` layout. |
| Status Bar | 26px high at the bottom. Reserve space for status and timestamp changes. |

Expose routes for implemented modules. Keep Containers, Linux, and Profiles out of the shell until their roadmap phases deliver working views. Open the in-app command palette with `Ctrl+K`. Global shortcuts require opt-in.

## Components

Shared UI primitives in `src/components/ui/` include `CapabilityBanner`, `DataTable`, `EmptyState`, `ErrorState`, `FilterBar`, `LogViewer`, `RefreshButton`, `SearchInput`, `SplitPane` (`InspectorPane`), `StatusIndicator`, `StorageStatus`, and `ViewTabs`, paired with workbench shell slots in `src/app/` (`CommandPalette`, `StatusBar`, and `ToolbarSlot`).

- `SplitPane` divides the canvas into independently scrolling panes.
- `InspectorPane` shows the selected row's details and actions and stays closed until explicit row selection or creation.
- `ViewTabs` gives multi-surface views (`Services`, `Containers`, `Linux`/`Windows`) one consistent WAI-ARIA tab strip with optional item counts and a trailing status slot.
- `CommandPalette` (`Ctrl+K`) groups keyboard-accessible navigation, quick actions, and cached projects.
- `ToolbarSlot` gives the active view a stable position for toolbar actions.
- `FilterBar` gives Workspace and Services a shared search layout with room for accessible status and trailing controls.
- `RefreshButton` acknowledges manual refresh with a 360ms icon pulse that stays active while the request is pending. Use a static border cue under reduced motion and keep automatic polling visually idle.
- `StatusBar` gives workbench status and sampled timestamps a fixed bottom slot.
- Destructive confirmations (project unregister, service deletion, `SIGKILL` force stop, close-with-active-runs) and service approvals use native GTK modal dialogs rather than an in-webview confirmation component.

Keep numeric units explicit and charts labelled. Render unknown readings as `Unknown` and reserve `0` for a measured zero. Render logs as plain text in bounded or virtualized views. Destructive confirmation names the exact target and effect.

## Review

Read and apply the [Desktop UI Guidelines](DESKTOP_UI_GUIDELINES.md) before implementing or reviewing any UI change. Complete the pre-flight checklist for every UI pull request.
