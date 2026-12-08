# Desktop UI Guidelines

Apply these rules to the DevOS desktop workbench and each UI slice. Use the [Design System](DESIGN_SYSTEM.md) for token values, shell dimensions, and shared primitives. The [Roadmap](ROADMAP.md) governs when modules ship.

## Design Dials

| Dial | Fixed value | Implementation |
|---|---|---|
| `VARIANCE` | `1` | Reuse the workbench shell, toolbar slots, and pane structure across modules. |
| `MOTION` | `2` | Use 120–160ms CSS transitions for direct interaction and a 360ms pulse for manual refresh. Keep page entry, charts, and automatic polling still. |
| `DENSITY` | `8` | Use compact rows, controls, and spacing. Preserve readable labels and minimize unused space. |

Disable transitions and animation with both `[data-motion='reduced']` and `@media (prefers-reduced-motion: reduce)`. Use CSS classes and attributes for interaction state.

## Anti-Web-SaaS Banlist

- No document-level scrolling or `min-height: 100dvh` on the shell. Scroll within the pane that owns the data.
- No `max-width: 768px` with `margin-inline: auto`, or equivalent centered width limits, for lists, tables, or telemetry.
- No double header that repeats the view title below the contextual top bar.
- No cards with 24–32px padding or corner radii over 10px. Use the compact dimensions in the Design System.
- No backdrop blur, gradients, glows, or heavy box shadows.
- No 42–44px mobile-height controls. Keep controls compact with visible focus.
- No `<details>` as an action dropdown and no nested `<details>` in tables. Use inline row controls or the inspector for contextual actions.
- No double scrollbar for the same content. Give each pane one scroll owner.
- No accent-colored leading stripes on active sidebar, list, or table rows. Use `--color-active` and `--color-border-selected` for selection. Reserve `--color-accent` for primary actions, links, charts, and visible focus.

## Desktop Ergonomics

- Apply `user-select: none` to chrome such as `aside`, `header`, `footer`, `button`, `th`, `label`, and `summary`.
- Apply `user-select: text` to paths, ports, addresses, logs, and alert messages, including when they appear within chrome.
- Use thin, dark scrollbars for scrolling panes with `scrollbar-width: thin`.
- Use 20px view titles, 18px inspector and dialog titles, 17px section headings, and 16px branding and project row names alongside 14px sidebar navigation and base content. Keep a 44px top bar, a 26px status bar, 15px primary table identifiers and group summaries, 13px controls and secondary table cells, 12px metadata and uppercase column headers, and an 11px minimum for keycaps and stream badges.
- Use rounded inset rows with a transparent resting border and a 3–4px gap. The compact Overview project list uses a 2px gap.
- Use zero gap and at least 8px vertical padding for hairline lists. Keep row gaps and leading block dividers in separate list styles.
- Stack the Services groups flush with one separator at each group boundary.
- Use `FilterBar` for in-view search. Let trailing controls wrap on narrow screens so search and status labels stay reachable.
- Use `RefreshButton` for refresh actions. Start feedback on activation and tie `aria-busy` to the manual request.
- Keep toolbar actions, status, and metadata in fixed slots through loading, refresh, stale, empty, and error states.
- Keep an open action menu inside the viewport at narrow sizes so every item stays reachable.
- Use accessible names for icon controls and labels for statuses. Flag stale readings with the last successful sample time.
- Show distinct states for missing capability, denied permission, unavailable data, and measured values. Render an unknown reading as `Unknown`.

### Keyboard

| Key | Behavior |
|---|---|
| `Ctrl+K` | Open the in-app command palette. |
| `Ctrl+1` through `Ctrl+8` | Switch among available primary views in sidebar order. |
| `Ctrl+R` | Refresh the active view through its toolbar action. |
| `↑` / `↓` | Move through results, rows, or menu items while that list has focus. |
| `/` | Focus search in the active view when it is available and focus is outside an editable control. |
| `Esc` | Dismiss the topmost menu, palette, or inspector and return focus to its origin. |

Keep shortcuts scoped to the focused DevOS window. Preserve normal text editing and native dialog behavior. Give every action a keyboard path with a visible focus indicator. Opening a popover moves focus into it, and closing it returns focus to its trigger.

### Master-detail and inspector

- Keep the list or table as the primary surface and keep `InspectorPane` closed by default until the user selects a row or triggers a creation flow. Open `InspectorPane` for a selected row when it has details or actions that need more space.
- Use `ViewTabs` for multi-surface views (`Services`, `Containers`, `Linux`/`Windows`) and keep `FilterBar` focused on search, match counts, and compact trailing status controls without duplicating persistent sampling/timestamp strips in healthy state.
- Use independent pane scrolling through `SplitPane`. Keep the row selection and list scroll position while the inspector is open and when focus returns.
- Give the inspector an accessible name and a close action. Keep the master list reachable by keyboard at every supported size.
- Keep the view title in the contextual top bar and place its shared actions in `ToolbarSlot`. Put row-specific actions inline on the row or in the inspector.

| Roadmap phase | Master view | Inspector content |
|---|---|---|
| 3 | Owned services and runs | Run status, bounded logs, health, and approved lifecycle actions |
| 4 | Docker container inventory | Selected container state and permitted actions |
| 5 | Linux inventory, systemd user units, and dotfiles | Selected item details, change preview, and backup or restore status where supported |
| 6 | Profiles and ordered steps | Step preview, run result, and partial failure |
| 7 | Multi-distro Linux package adapters | Source capability and selected package details |

Add these views when their phase and capabilities support them. Use the same layout with actual module data. Keep future operational modules out of navigation until they ship.

## Runtime and Security

- Keep React 19, Tailwind CSS v4, `lucide-react`, TanStack Router, and TanStack Query. Keep shared primitives in `src/components/ui/` compatible with `renderToStaticMarkup` without a DOM harness. Add no Motion, Framer Motion, Radix, or shadcn packages for the redesign.
- Keep production `style-src 'self'`, `connect-src ipc:`, and `frame-src 'none'`. Use bundled styles and assets. Inline styles, CDNs, and Google Fonts are prohibited.
- Retain `create: false`, `visible: false`, and native window decorations. Match the webview canvas token to the native background `#09090B`.
- Scope IPC to the declared commands of the local `main` webview. Keep validation in Rust and keep `core:event:*` and `core:window:*` disabled.
- Keep the Workspace `displayPath()` sanitization for control and bidi characters and native confirmation when unregistering a project. Name the exact target and effect for destructive actions.
- Render logs as bounded plain text through the decoupled shared `LogViewer` across Services and Containers. Preserve the trust and permission boundaries defined in [Security](SECURITY.md), [Architecture](ARCHITECTURE.md), and [Permissions](PERMISSIONS.md).
- Use `contain: layout paint` on telemetry and chart blocks and memoize SVG charts. Keep chart updates free of animation.
- Preserve attention-aware polling through `window-attention.ts` and `attention-poll.ts`. Keep each read scoped to the active route and the existing window-attention rules. Avoid duplicate timers and `aria-busy` driven by automatic polling.

## Pre-flight Review Checklist

Complete this checklist for every UI pull request. Record which checks ran and the results. Use the production build for Fedora Wayland checks.

- [ ] Compare the implementation with the Design System tokens, density, and workbench shell.
- [ ] Check CSP using the production build. Check that styles and fonts are local and that IPC remains scoped to the existing capability.
- [ ] Run `tests/scaffold.test.ts` to verify the native canvas match, hidden startup, IPC allowlist, and dev/production policy boundaries. Confirm native decorations are retained.
- [ ] Check WebKitGTK CPU and idle work on the reference setup for telemetry changes. Compare focused sampling with the [recorded 1.05% median of one core](modules/04-system.md#focused-webkit-profiling-pass) and verify hidden and inactive views follow their polling gates.
- [ ] Check that toolbar, status, row, and chart slots stay fixed across initial load, refresh, unavailable, and error states.
- [ ] Check contrast for text, metadata, focus outlines, and status states. Confirm labels convey status alongside color.
- [ ] Use the UI with only a keyboard. Exercise menus, palette, search, list navigation, selection, dismissal, and focus return.
- [ ] Test at 1280×800, 900×600, and 640×460. Check icon rail labels, pane scroll ownership, and access to every action without document scrolling.
- [ ] Check text readability and visible focus on a scaled Wayland display.
- [ ] Verify system and app-level reduced motion. Check that charts and data stay readable with motion disabled.
- [ ] Verify unknown, missing dependency, and denied-permission states with real responses or test fixtures. Check that status messages stay truthful and long paths remain selectable.
