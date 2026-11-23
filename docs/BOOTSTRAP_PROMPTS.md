# Antigravity bootstrap prompts
## Plan only
Read AGENTS.md, README.md and every core document in docs/, then docs/modules/00-foundation.md. Summarize product, identify inconsistencies and unresolved decisions, inspect the repository, and propose a small Phase 0 implementation plan including Fedora prerequisites, IPC boundaries, permissions, test commands and acceptance criteria. Do not write application code. Wait for approval.
## Design review
Read the [Design System](DESIGN_SYSTEM.md), the mandatory [Desktop UI Guidelines](DESKTOP_UI_GUIDELINES.md), and the relevant module specs. Apply the pre-flight review checklist and use the approved tokens, workbench shell, and shared states in the design proposal. Prioritize keyboard access, dense readable information, and explicit unavailable states. Keep the review at the design stage and wait for approval before updating design tokens.
## Foundation implementation
Implement only approved Phase 0. Set up Tauri 2, Rust, React/Vite/TypeScript, Bun, SQLite/SQLx migrations, typed IPC, minimal capabilities, responsive desktop shell and tests. No shell execution or privileged actions. Run actual checks, report blockers and update documents with verified status. Stop before Phase 1.
## Subsequent work
Read AGENTS.md and the current module. Inspect actual status. Plan one vertical slice, define DTOs and negative tests, implement only approved scope, verify on fixtures and Fedora, record actual progress. Never treat planned features as completed.
