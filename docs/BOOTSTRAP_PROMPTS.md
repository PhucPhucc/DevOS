# Antigravity bootstrap prompts
## Plan only
Read AGENTS.md, README.md and every core document in docs/, then docs/modules/00-foundation.md. Summarize product, identify inconsistencies and unresolved decisions, inspect the repository, and propose a small Phase 0 implementation plan including Fedora prerequisites, IPC boundaries, permissions, test commands and acceptance criteria. Do not write application code. Wait for approval.
## Design review
Use UI UX Pro Max if installed. Read DESIGN_SYSTEM.md and module specs. Propose semantic tokens, app shell, command palette and reusable states for the Linux desktop. Prioritize keyboard access, dense readable information and honest unavailable states. Do not implement operational modules. Wait for approval before updating design tokens.
## Foundation implementation
Implement only approved Phase 0. Set up Tauri 2, Rust, React/Vite/TypeScript, Bun, SQLite/SQLx migrations, typed IPC, minimal capabilities, responsive desktop shell and tests. No shell execution or privileged actions. Run actual checks, report blockers and update documents with verified status. Stop before Phase 1.
## Subsequent work
Read AGENTS.md and the current module. Inspect actual status. Plan one vertical slice, define DTOs and negative tests, implement only approved scope, verify on fixtures and Fedora, record actual progress. Never treat planned features as completed.
