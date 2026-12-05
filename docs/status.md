# Current Status & Roadmap

`scpm` is an **early work in progress**. Core JVM workflows (milestones M1–M6 and M8–M9) have landed on `main`, while the remaining `v0.1.0` consolidation and Phase 2–5 work is tracked in [GitHub Milestones & Issues on `gatorcse/scpm`](https://github.com/gatorcse/scpm/milestones).

Instead of silently ignoring unimplemented config keys, `scpm` validates them against the schema and fails fast with a clear message telling you why they are gated.

## What works today

### Workspaces & Configuration
- Single-module `scpm.yaml` and multi-module `scpm-workspace.yaml` + `modules/*/scpm.yaml`
- `scpm init` (single-module, `--workspace`, or add module inside existing workspace), `scpm convert workspace`, and `scpm import sbt` (importing sbt 1.x/2.x multi-module builds, cross-Scala variants, dependencies/scopes, `scalacOptions`, compiler plugins, and plugin mappings)
- Presets (`extends:` with depth-first merging and cycle detection) and `variants:` overlays
- YAML `!replace` tag to override/reset merged lists or maps
- Default `catalog:` and named `catalogs:`, workspace and module `boms:`, and exact `overrides:`
- `workspace:*` inter-module dependencies
- Four dependency scopes: `dependencies`, `providedDependencies`, `runtimeDependencies`, `testDependencies`, plus `compilerPlugins`
- JSON Schema generation via `scpm schema <workspace|module|single-module|user-config>`

### Dependency Locking & Restore
- Default JVM resolver sidecar wrapping Coursier `2.1.27`
- Universal `scpm-lock.yaml` (`lockfileVersion: 1`) covering 5 default systems (`linux-aarch64`, `linux-x86_64`, `macos-aarch64`, `macos-x86_64`, `windows-x86_64`)
- Built-in native classifier mappings (Netty epoll/kqueue/io_uring, LWJGL 3.3+) with hints when hand-declared classifiers are covered, plus per-dependency `natives:` and `lock.nativeClassifiers` overrides
- Exclusive repository `exclusiveGroups:` and non-exclusive `alsoServes:` routing
- Pure-Rust HTTP/2 lock restore into the shared Coursier cache (interoperable `.part` + file locks, with cached fallback SHA-256 verdicts), needing no JVM or `cs` when the lock is current
- Machine-local user config (`credentials`, `mirrors`, `proxy`) and `scpm config explain` (including reporting ignored `~/.m2/settings.xml`, Coursier mirrors, and Scala CLI configs)
- `scpm why` (offline graph queries without restoring JARs, eviction display, and chain/step truncation reporting) and `scpm classpath` (with `--system` cross-system inspection)
- Persistent lazy resolver sidecar per `scpm bsp` / `scpm mcp` server with 10-minute idle shutdown and automatic restart on crash or classpath change

### Compilation, Testing & Runtime
- JVM builds for **Scala 3**, **Scala 2.13**, **Scala 2.12** (in workspace configs), and **Java-only** (`scala: none`)
- Cross-building across multiple Scala versions on the JVM
- `toolchain.jdk` enforcement: warns locally and fails under `--frozen` / `scpm ci` (with GitHub annotations) when the active JDK major version does not match
- Rust SHA-256 input fingerprinting (skips unchanged variants with zero JVM launches)
- Incremental compilation via Zinc `2.1.0` (`compile-worker`)
- Forked plain-Java test runner auto-detecting MUnit, ScalaTest, Weaver, ZIO Test, uTest, Specs2, ScalaCheck, and JUnit 4 (`junit-interface`)
- `scpm test` filters (`--suite`, `-t/--test`), per-variant timeouts, and JUnit XML output
- `scpm run` (inherits caller's actual CWD), `--jvm-opt` / `--debug[=PORT]` on `run` and `test`, and `scpm ci` (frozen install + compile + test, foreground worker only, with GitHub annotations for run-level errors)

### Performance, Reporting & Tooling
- Shared Unix compile daemon (`scpm daemon ls|top|stop|logs`) with 1-hour idle shutdown and ZGC heap cap
- JDK 25+ Project Leyden AOT caching for `compile-worker` and `resolver`
- Persisted `(path, size, mtime)` SHA-256 verdict caching for pinned helper JARs (`--verify` and metadata mismatches still re-hash in full)
- `scpm doctor` read-only environment & workspace health diagnostics (`--json` supported)
- Structured `.scpm/runs/*.ndjson` run logs, `--json` output mode, and automatic GitHub Actions annotations + step summaries
- IDE integration: `scpm ide metals` (`.metals/mbt.json` with discovered `mainClasses`/`testClasses` and opt-in `--write-importer`), `scpm ide launch` (Metals v2 run/test/debug launcher), `scpm idea` (native `.idea/` with per-module `javacOptions` & bytecode target), `scpm bsp` / `scpm bsp --setup` (BSP `2.1.0` with cached workspace stamp, `ide.semanticdb`, and `debugSession/start` via `scala-debug-adapter`)
- MCP server (`scpm mcp`) with 9 read/build tools and 2 workspace/run resources

---

## Roadmap & open gaps

### Initial Release (`v0.1.0`)
- **First release & distribution**: Ship `v0.1.0` binaries (`#55`), publish helper JARs to Maven Central (`#60`), sign/notarize macOS binaries (`#59`), ship third-party license notices (`#58`), and validate `scpm ci` on a real 10–30 module OSS project (`#56`).

### Toolchain & Platform Parity
- **`mise` / Aqua registry packaging**: Publish `scpm` in the `mise` / Aqua registry once `v0.1.0` is released (`#42`, `#55`).

### Windows Support
- **Windows parity**: Named-pipe shared daemon transport and Windows CI/release artifacts (`#40`). Today Windows runs cold foreground workers.

### Phase 2 — Daily Driver
- **Dependency maintenance & MCP write tools**: `scpm add`, `scpm remove`, `scpm update`, `scpm outdated`, `scpm dedupe`, `versionScheme` conflict checks, and MCP write tools (`#44`).
- **Declarative per-module code generators (`generators:`)**: Out-of-process `run:` / `tool:` code generation with Rust input hashing, `.scpm/gen/` outputs, and IDE integration (`#51`)—replacing the legacy `tasks:`/`pipelines:`/`generatedSources:` placeholders.
- **Worktrees (`scpm worktree add|prune`)**: Copy-on-write seeding of `.scpm/out/` and portable Zinc analysis (`#45`).
- **Scala.js & Scala Native**: `platforms: [js, native]` are currently rejected at load time (`#46`).
- **Interactive REPL**: `scpm console` (`#47`). (`scpm import sbt` `#48` has landed.)
- **IDE session verification (`#49`)**: Real interactive GUI verification in IntelliJ IDEA (BSP import and `.idea/`), Metals v1 over BSP, and Metals v2 editor sessions (plus Metals `--watch` in `#93`).

### Phase 3 — Remote Compile Cache & Supply Chain
- **Portable Zinc compile cache & CI extras**: Local and remote content-addressed compile cache (Turborepo / Bazel / GHA cache backends), duration-balanced test sharding, GitHub Checks API reporter, SARIF, and Dependency Submission (`#52`).
- **Supply-chain policy & self-bootstrap**: `scpm audit` (`--fix`), `policy.minimumReleaseAge`, `policy.versionConflicts`, and workspace `scpm:` pin re-exec (`#53`). (These `policy.*` and `scpm:` keys are currently rejected at load time.)

### Phase 4 — Release Management
- **`scpm change`, `scpm version`, `scpm publish`**: MiMa / tasty-mima compatibility checks, workspace version propagation, keyless Sigstore signing on by default (plus PGP where Central requires it), per-group signature verification policies, and `scpm upgrade` (`#54`). (`versioning:` is currently rejected at load time; `publish:` and `versionScheme:` are stored but not yet acted on.)

### Phase 5 — Ecosystem & Future
- Optional **Web UI** for watching shared daemons, worktrees, and build diagnostics (`#29`).

---

## Intentionally delegated outside `scpm`

Following the **"Cargo for Scala" paired with `mise`** model, these areas are deliberately left to `mise` and standalone tools rather than built into `scpm`:

- **JDK & `scpm` installation**: Delegated to `mise` (`#39`, `#42`)—`toolchain.jdk` will enforce the version, not download JDKs.
- **Repo-wide shell tasks & CI orchestration (`tasks:`, `pipelines:`, `pipelineBase:`, `scpm pipeline`)**: Delegated to `mise` (`#51`, `#52`). Legacy `tasks`/`pipelines`/`generatedSources` keys remain rejected at load time until `#51` replaces them with `generators:`.
- **Formatting & linting (`scalafmt`, `scalafix`)**: Delegated to `mise` and standalone tools consuming `scpm`'s SemanticDB and `--json` metadata (`#47`).
- **Bespoke `setup-scpm` GitHub Action**: Replaced by `jdx/mise-action` + `actions/cache` once `scpm` lands in the `mise` / Aqua registry (`#42`).

For the full historical design notes and milestone log, see [`internal-docs/design.md`](https://github.com/gatorcse/scpm/blob/main/internal-docs/design.md) and [`internal-docs/roadmap.md`](https://github.com/gatorcse/scpm/blob/main/internal-docs/roadmap.md) in the repository.
