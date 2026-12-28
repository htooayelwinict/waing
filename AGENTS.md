# Waing development

Use the Cargo workspace at the repository root. Keep user state under
`~/.waing` and use disposable profiles for tests. Keep secrets out of the
repository, terminal output, unit files and logs.

Use Lewis AI-DLC when available. Preserve explicit provider and tool approval,
turn ordering, bounded concurrency, interruption recovery and delivery receipts.
Write focused regression tests before defect fixes. Use one shared Cargo target
per platform across worktrees. Verify offline first. Treat live calls, external
delivery and installation as separate actions requiring owner authorization.

## Core and Code change log

Record every change under `crates/waing-core/` and `crates/waing-code/` in
the local `docs/sdk-changes.md` after each edit and before handoff or commit.
Create the log if missing. Include tests, manifests, generated files, renames,
deletions and reversals. A single entry may cover related edits.

Append the date, task, affected paths and symbols, what changed, why, and the
verification result or pending check. Record follow-up results and reversals
without erasing earlier entries. Check the staged, unstaged and untracked
files in both crates against the log before reporting progress. Keep the log
private and free of secrets.


<!-- LEWIS-AI-DLC:START -->
## Lewis AI-DLC

Use Lewis AI-DLC for development and diagnosis. Preserve project rules and approval boundaries.
Before authorized edits, run setup from the trusted controller and read the existing plan,
progress, changes, blockers and relevant lessons. Reuse the authoritative project and store.
Record each logical edit with its task, agent, paths, symbols, reason and pending or actual checks.
Update progress at milestones and handoff. Keep written work separate from verification.
Reconcile staged, unstaged and untracked changes before reporting, handing off or committing.
Keep records private. Preserve repair limits and Type 1 deferral. Log blockers and lessons.
<!-- LEWIS-AI-DLC:END -->
