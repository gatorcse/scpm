# CLI Reference

Every `scpm` command supports global flags (`-C/--dir`, `--json`, `--no-daemon`, `-F/--filter`), and command reference blocks on these pages are verified directly against `scpm --help`.

## Global usage

<!-- BEGIN:CLI:root-help -->
```text
A fast, package-manager-first workspace tool for Scala

Usage: scpm [OPTIONS] <COMMAND>

Commands:
  init       Start a single-module project (or with --workspace, a workspace with one app module), or add a module to the workspace around DIR. Never overwrites a file; needs no network
  convert    Convert a project to another layout
  ls         List modules and their variants
  config     Print the resolved configuration of modules or variants
  graph      Print the module graph
  install    Lock stale variants and restore every locked artifact into the coursier cache
  compile    Compile modules (and what they depend on). Unchanged variants are skipped without a JVM
  test       Compile and run tests (forked JVM per variant; JUnit XML in .scpm/out/<id>/test-reports). Tests run with the module directory as their working directory
  ci         What CI runs: a frozen install (a missing or stale lock is an error), then compile every selected variant with its test sources and run its tests. Covers the whole workspace unless `-F` narrows it. Needs only a JDK when the lock is up to date: no `cs`. Compiles on a worker of its own, never the shared daemon, so nothing outlives the build
  run        Compile a module and run its main class with the remaining arguments. The program runs in the current directory (not the module's, and not `-C`'s), like `java` would
  daemon     Manage the shared compile daemon
  mcp        Serve the Model Context Protocol on stdio for agents (keeps a compile worker warm)
  bsp        Serve the Build Server Protocol on stdio, for IntelliJ, Metals v1 and other BSP clients (they start it through `.bsp/scpm.json`; `--setup` writes that file)
  why        Explain why an artifact is on the classpath (`org::name`, `org:name_3` or `name`)
  classpath  Print a variant's classpath (installs first if the lockfile is stale)
  schema     Print the JSON Schema of a configuration file
  ide        Generate IDE project files from the workspace and the lockfile (installs first if the lock is stale). A non-frozen `scpm install` keeps generated files up to date
  idea       Generate native IntelliJ project files in `.idea/` (same as `scpm ide idea`)
  doctor     Check JDKs, Leyden AOT availability, caches, daemons, credentials, and workspace health
  worktree   Manage git worktrees with copy-on-write seeding of `.scpm/out/` build outputs
  help       Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
  -V, --version            Print version
```
<!-- END:CLI:root-help -->

## Commands

<!-- BEGIN:CLI:command-table -->
| Command | Summary |
|---|---|
| [`scpm init`](/cli/init) | Start a single-module project (or with --workspace, a workspace with one app module), or add a module to the workspace around DIR. Never overwrites a file; needs no network |
| [`scpm convert`](/cli/convert) | Convert a project to another layout |
| [`scpm ls`](/cli/ls) | List modules and their variants |
| [`scpm config`](/cli/config) | Print the resolved configuration of modules or variants |
| [`scpm graph`](/cli/graph) | Print the module graph |
| [`scpm install`](/cli/install) | Lock stale variants and restore every locked artifact into the coursier cache |
| [`scpm compile`](/cli/compile) | Compile modules (and what they depend on). Unchanged variants are skipped without a JVM |
| [`scpm test`](/cli/test) | Compile and run tests (forked JVM per variant; JUnit XML in .scpm/out/&lt;id&gt;/test-reports). Tests run with the module directory as their working directory |
| [`scpm ci`](/cli/ci) | What CI runs: a frozen install (a missing or stale lock is an error), then compile every selected variant with its test sources and run its tests. Covers the whole workspace unless `-F` narrows it. Needs only a JDK when the lock is up to date: no `cs`. Compiles on a worker of its own, never the shared daemon, so nothing outlives the build |
| [`scpm run`](/cli/run) | Compile a module and run its main class with the remaining arguments. The program runs in the current directory (not the module's, and not `-C`'s), like `java` would |
| [`scpm daemon`](/cli/daemon) | Manage the shared compile daemon |
| [`scpm mcp`](/cli/mcp) | Serve the Model Context Protocol on stdio for agents (keeps a compile worker warm) |
| [`scpm bsp`](/cli/bsp) | Serve the Build Server Protocol on stdio, for IntelliJ, Metals v1 and other BSP clients (they start it through `.bsp/scpm.json`; `--setup` writes that file) |
| [`scpm why`](/cli/why) | Explain why an artifact is on the classpath (`org::name`, `org:name_3` or `name`) |
| [`scpm classpath`](/cli/classpath) | Print a variant's classpath (installs first if the lockfile is stale) |
| [`scpm schema`](/cli/schema) | Print the JSON Schema of a configuration file |
| [`scpm ide`](/cli/ide) | Generate IDE project files from the workspace and the lockfile (installs first if the lock is stale). A non-frozen `scpm install` keeps generated files up to date |
| [`scpm idea`](/cli/idea) | Generate native IntelliJ project files in `.idea/` (same as `scpm ide idea`) |
| [`scpm doctor`](/cli/doctor) | Check JDKs, Leyden AOT availability, caches, daemons, credentials, and workspace health |
| [`scpm worktree`](/cli/worktree) | Manage git worktrees with copy-on-write seeding of `.scpm/out/` build outputs |
<!-- END:CLI:command-table -->

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success (including a closed stdout pipe such as `scpm ls \| head`) |
| `1` | Command ran and failed (compile/test failure, resolution/download failure, stale or corrupt lockfile, output I/O error, or `scpm bsp` exiting without `build/shutdown`) |
| `2` | Invalid configuration (YAML/schema/validation diagnostics, credential clash) or invalid CLI usage (bad filter, unknown system, ambiguous target) |
| `1..=255` | Passed through from the child JVM process in `scpm run` |

## `--json` error envelope

When `--json` is set, normal `scpm` commands emit a single JSON document on stdout (excluding `--help`, `--version`, and CLI parse output handled before command dispatch, `scpm run` which hands stdout to the launched JVM program, and the stdio protocol servers `scpm mcp` and `scpm bsp` in serving mode; `scpm bsp --setup` and pre-launch errors from `scpm run` still emit JSON):
- Config error (exit `2`): `{"ok": false, "error": {"kind": "config", "diagnostics": [...]}}`
- Usage error (exit `2`): `{"ok": false, "error": {"kind": "usage", "message": "..."}}`
- Command error (exit `1`): `{"ok": false, "error": {"kind": "command", "message": "..."}}`
