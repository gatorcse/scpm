# `scpm worktree`

Manage git worktrees with copy-on-write seeding of `.scpm/out/` build outputs and portable Zinc analysis so the first compile in a new worktree can run incrementally when a sibling worktree has reusable outputs.

## Examples

```bash
scpm worktree add ../feat-branch -b feat
scpm worktree prune --dry-run
scpm worktree prune
```

## Reference

<!-- BEGIN:CLI:worktree -->
### `scpm worktree --help`

```text
Manage git worktrees with copy-on-write seeding of `.scpm/out/` build outputs

Usage: scpm worktree [OPTIONS] <COMMAND>

Commands:
  add    Create a git worktree and copy-on-write seed `.scpm/out/` from the nearest sibling worktree
  prune  Prune stale git worktrees, scpm worktree metadata, and stale daemon workspace entries
  help   Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm worktree add --help`

```text
Create a git worktree and copy-on-write seed `.scpm/out/` from the nearest sibling worktree

Usage: scpm worktree add [OPTIONS] <PATH> [BRANCH]

Arguments:
  <PATH>    Path where the new worktree will be created
  [BRANCH]  Existing branch or commit to check out

Options:
  -b <NEW_BRANCH>          Create a new branch at the starting point
  -C, --dir <DIR>          Run as if started in this directory
  -B <BRANCH>              Create or reset a branch at the starting point
      --json               Machine-readable JSON output (including errors)
      --detach             Detach HEAD in the new worktree
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --no-seed            Do not seed `.scpm/out/` from an existing worktree
      --from <WORKTREE>    Seed `.scpm/out/` from this worktree instead of auto-selecting the nearest one
  -h, --help               Print help
```

### `scpm worktree prune --help`

```text
Prune stale git worktrees, scpm worktree metadata, and stale daemon workspace entries

Usage: scpm worktree prune [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
  -n, --dry-run            Report what would be pruned without removing anything
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:worktree -->
