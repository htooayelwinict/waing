# Waing development

Use the Cargo workspace at the repository root. Keep user state under
`~/.waing` and use disposable profiles for tests. Keep secrets out of the
repository, terminal output, unit files and logs.

Use Lewis AI-DLC when available. Preserve explicit provider and tool approval,
turn ordering, bounded concurrency, interruption recovery and delivery receipts.
Write focused regression tests before defect fixes. Use one shared Cargo target
per platform across worktrees. Verify offline first. Treat live calls, external
delivery and installation as separate actions requiring owner authorization.
