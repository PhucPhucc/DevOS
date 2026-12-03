# Automation & Profiles

Phase 6 implements saved, ordered local profiles. Open **Profiles** with `Ctrl+7`. Settings moves to `Ctrl+8`.

## Authoring and review

Use **New profile** or **Edit** to set its name and order up to 12 steps. A draft may be empty. Each target may occur once. Choose an existing DevOS service or enter an exact systemd User `.service` name. The DevOS service picker shows each service name and its canonical project path. The allowed actions are Start DevOS service and Start, Stop, or Restart systemd User service.

The inspector shows an ordered preview and per-step blockers. Start a run from a ready preview. GTK names the profile, each operation and target, and the owned services' verified executable and working directory. It defaults to Cancel. The profile uses the arguments already reviewed in Services and does not display them. A stopped or restarted systemd unit can affect its dependencies.

## Execution and results

DevOS admits one profile run or confirmation at a time. It verifies the reviewed revision and target identities after confirmation and again at dispatch. Owned services go through the strict DevOS supervisor and require the reviewed service approval, project root, working directory and executable. Profiles cannot supply command text, executable paths, arguments or environment overrides. The supervisor checks for direct shell targets and retains the existing trust model for already-approved service definitions and scripts. The user systemd adapter rejects observed reloads, manager changes and stale unit snapshots, and confirms completion from the matching systemd job.

DevOS stops at the first failed or unconfirmed step. Owned-service success means supervised exec was acknowledged. An explicit exec rejection is a failed launch. If acknowledgement is lost after the gate opens, the profile reports an unconfirmed launch with the run ID to check in Services. Health and process exit are shown in Services. An unconfirmed systemd job may still complete. **Cancel remaining steps** leaves the claimed step to settle and skips unclaimed steps. Earlier changes stay applied. Results are kept for the latest run in the current app session. Reopening DevOS reloads saved profiles and does not resume or replay automation.

A window-close request pauses new profile runs and pending steps. The already-claimed step can settle while GTK waits for a decision. **Keep app open** resumes pending steps. **Cancel profile and continue quitting** skips pending steps and waits up to 15 seconds for the claimed step, then leaves the window open if it still cannot verify a settled state. The existing owned-service and dotfile close policies apply after automation settles.

## Native contract

All commands use the local, visible `main` webview and strict request objects. Mutations require the owner of the DevOS storage profile.

- `list_profiles({})` returns profile summaries, the latest run summary, and up to 500 owned-service choices containing IDs and safe labels.
- `create_profile({ name, steps })` and `update_profile({ profileId, expectedRevision, name, steps })` return the saved ordered definition. A step contains `{ kind: "startOwnedService", serviceId }` or `{ kind: "startUserUnit" | "stopUserUnit" | "restartUserUnit", unitName }`.
- `delete_profile({ profileId, expectedRevision })` requires target-specific GTK confirmation and returns `deleted` or `cancelled`. A confirming or running profile is protected from edit and deletion.
- `preview_profile({ profileId })` returns an ordered definition, sampled timestamp, safe target previews and blocker codes. Only a ready nonempty preview gets a session-scoped token.
- `run_profile({ profileId, expectedRevision, previewToken })` responds with `accepted` and a run ID after confirmation and revalidation, or `cancelled` when the user dismisses GTK.
- `get_profile_run({ runId })` and `cancel_profile({ runId })` return the latest run's step snapshots. They include outcome reasons, timestamps, and an owned service run ID or systemd job acceptance state where applicable. The Workbench polls at 1 s focused or 5 s visibly unfocused while a run is active. Hidden and off-route views stop polling.

SQLite migration `0009` adds the profile definitions and ordered steps. References prevent deleting an owned service, including through project unregister, while a profile still targets it. Removing the referencing steps or profile releases that restriction. [Database](../DATABASE.md)

## Boundaries

The executable path may still change after final validation, and systemd does not provide an atomic definition check and job dispatch. Phase 6 reuses the existing supervisor and manager boundaries. Scheduling, raw command steps, automatic retries, System-scope mutations, and rollback are outside this module.

## Rust implementation

- `repositories/profiles.rs` validates typed profile definitions and reads data from SQLite.
  It saves reordered steps in one transaction and checks optimistic revisions.
  It also provides safe service labels and reference checks for service and project deletion.
- `commands/profiles.rs` exposes the scoped profile IPC, computes previews, and presents native GTK confirmation.
  It rechecks reviewed targets and delegates execution to the existing service supervisor and user systemd adapter.
  It converts adapter outcomes to stable result codes without exposing command arguments.
- `commands/profiles/runner.rs` owns a single profile reservation and the latest run in memory.
  It serializes cancellation with step admission and retains the outcomes of completed steps.
  Window close uses its admission and settlement state before entering the existing quit flow.

## Verification

- The Rust suite passed 236 tests with 5 ignored across `umask` `0000`, `0002`, and `0022`. Coverage includes migration from schema 8, prior migration checksums, ordered edits, restricted deletion, strict IPC, changed launch identity (for both owned services and systemd user units), cancellation, and unconfirmed jobs. Regression fixtures cover a pending step held during quit confirmation and distinguish definite exec failures from lost acknowledgements. Bun passed 108 tests (3,223 assertions), including coverage for matching service names in projects with different paths, all 8 profile IPC wrappers and 36 `ErrorCode`s, user-unit validation, `ProfileRunMonitor` lifecycle, and preview-error recovery. Formatting, Clippy, lint, typecheck, and the standalone release build passed.
- A Fedora Wayland release smoke ran in nested Niri with temporary XDG directories and a separate network namespace. It verified the Profiles shortcut, GTK Cancel as the default, no dispatch on cancellation, an approved owned-service launch, and saved definitions with session-only results after restart. It verified the reduced-motion refresh treatment and checked the result pane for horizontal overflow at requested sizes 1280×800, 900×600, and 640×460. The smoke used a test-only minimum-size override and did not dispatch systemd actions against the host.
- An isolated Fedora 44 Wayland release smoke delayed the first fixture service's exec acknowledgement until the GTK quit prompt opened. In both dialog branches, the first step settled during the prompt and the next service stayed unstarted. Keeping the window open resumed the next step. Confirming cancellation kept the first outcome and skipped the next step. The smoke also selected two same-named services from same-basename projects and verified both saved service IDs.
