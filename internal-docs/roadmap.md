# scpm roadmap

> **Architecture boundary (`scpm` + `mise`):** `scpm` is **`cargo` for Scala**, explicitly paired with **`mise`** (or `just` / `Makefile`) as the outer toolchain and repo-wide task orchestrator:
> - **`scpm` owns:** workspace & cross-variant dependency graph, universal `scpm-lock.yaml`, dependency management, compilation via the shared Zinc daemon, forked test execution, declarative per-module code `generators:`, publishing/MiMa, IDE/agent bridges (`mbt.json`, `.idea`, BSP, MCP), and stable `--json` metadata.
> - **`mise` owns:** tool provisioning (JDKs, `scpm`, `scalafmt`, `scalafix`, polyglot tools) and repo-wide multi-tool workflows (`fmt` → `lint` → `scpm ci`).

Each phase must be useful on its own and has an explicit exit criterion. Rough sizes assume
one to two people.

## Phase 0 — Spikes (2–4 weeks)

Kill the riskiest assumptions with throwaway code before committing to the architecture.

**Spikes:**

- [x] **Config.** Rust loader for `scpm-workspace.yaml` + `scpm.yaml` with JSON Schema validation, presets, catalogs and variants, following the resolution order in design §4.4. Target: under 20 ms for 500 modules. (Loader done; the 500-module timing target is not measured yet.)
- [x] **Resolve.** Check which parts of the resolution context (JDK, OS, arch) the native `cs` CLI can apply. Drive native `cs fetch -j` from Rust and turn the report into a draft `scpm-lock.yaml`, computing sha256 values. (Superseded by the default JVM resolver sidecar.)
- [x] **Lock restore.** Rust fetches locked artifacts into a coursier-layout cache, run concurrently with `cs` against the same cache. This proves the lock and `.part` files interoperate, and seeds the Phase 1 compatibility suite.
- [x] **Worker.** A minimal Scala JVM worker embedding Zinc 2.1, compiling one module over JSON lines on stdio (internal-docs/worker-protocol.md) and streaming diagnostics.
- [x] **Startup economics, JDK 25 AOT caching & helper verdict caching (`#41`):** Project Leyden AOT caching shipped for `resolver` and `compile-worker` (PR #79: 35–38% faster ARM64 CI shards, ~21% faster local `resolver`, ~46% faster local `compile-worker` init; CI caches AOT archives per OS/arch/JDK release hash), and pinned helper JARs cache persisted `(path, size, mtime)` SHA-256 verdicts outside `--verify`.
- [ ] **Portable analysis.** Compile in worktree A, clone the outputs copy-on-write into worktree B, and confirm the next compile in B is incremental.
- [x] **Metals v2.** Hand-write an `.metals/mbt.json` for a two-module project, one Scala 2.13 and one Scala 3.8.4+, and confirm v2.0.0-RC1 gives full navigation in both. (Implemented in `scpm ide metals`; full editor-session check remains in Phase 2.)
- [ ] **IntelliJ baseline.** Import one real project as native sbt, sbt-BSP and bleep-BSP, and write down concretely what is worse in each. That tells us whether the problem is IntelliJ's BSP client or the server, and how early we need `scpm idea` or a plugin.
- [ ] **Talk to the bleep maintainer** about overlap and code reuse, and check the licence.
- [x] **Pick a name**: `scpm`. Still to do: trademark check, and claim the crates.io, npm and GitHub org names and the domain.

**Exit:** a go/no-go decision on Rust CLI + Zinc worker, and numbers to put in the README.

## Phase 1 — "It builds, and CI is fast" (MVP)

**Config and dependencies**
- [x] The full v1 schema (design §4) is accepted. Keys for features not built yet are an error, "`<key>` is not supported yet (planned for Phase N)", whenever they would change behaviour; never silently ignored.
- [x] Workspace + module config: catalogs (default and named), BOMs, overrides, the `workspace:*` protocol, presets with the normative resolution order (§4.4), and four dependency scopes.
- [x] Exact-only versions in dependencies, catalogs, BOMs, and overrides (manifest semver ranges rejected at load time; `VersionSource` provenance tracked in resolved config, §5.5).
- [x] Module settings: sbt/Maven source layout plus `sources`/`resources`/`testSources`/`testResources`, `scala: none` (Java-only), `compilerPlugins`, `javacOptions`, `release`, `mainClass`, `jvmOptions`, `env`. (`generators:` comes in Phase 2.)
- [x] `scpm install` / `--frozen` and `scpm-lock.yaml` (§5.4): variant ids even for single-variant modules, four classpaths per variant, joint resolution over the workspace closure, per-variant `inputsHash`, a fixed resolution context, the boot section, sha256 values.
- [x] Stale lock: locally `compile`/`test`/`run` install first and print what changed; with `CI=true` or `--frozen` it is an error.
- [x] `scpm ci` = `scpm install --frozen`, then `compile` and `test` over the whole workspace (or the `-F` selection), as one run with one summary. With an up-to-date lock it needs only a JDK: no `cs`, no resolver.
- [x] Resolution through the resolver sidecar (universal multi-system locking, `why` graph, and `sources` fetching); legacy `cs` CLI fallback retired (`#37`).
- [x] **Toolchain enforcement (`#39`):** validate the active project JDK major version against configured `toolchain.jdk` (warning locally, erroring under `--frozen` / `scpm ci` with a hint pointing to `mise` / `SCPM_JAVA_HOME`). JDK provisioning itself is delegated to `mise`.
- [x] Rust lock-restore fetcher: direct jar downloads into the coursier cache layout, no POMs, with repository `credentials` and coursier's `COURSIER_CREDENTIALS` / `credentials.properties`. Ships behind a compatibility suite that runs `cs` and Rust concurrently on one cache.

**Build commands**
- [x] `scpm compile|test|run` on JVM Scala 3, Scala 2.13 and Java, compiling for the project JDK's release target on the worker JDK (§6.3).
- [x] Cross-building: Scala 2.13 × 3 variants on the JVM.
- [x] Rust input fingerprinting and no-op compile detection: a no-op `compile` starts no JVM.
- [x] The worker runs in the foreground (or on the shared daemon outside CI); tests run in forked JVMs with sbt test-interface.

**Reporting**
- [x] Event stream; reporters for `tty`, `plain`, `--json` and `github` (annotations ranked within the cap, including run-level `::error` annotations, plus step summary).
- [x] JUnit output.

**Inspection, agents and CI**
- [x] `scpm graph`, `scpm why`, `scpm config` (and `scpm config explain`).
- [x] `scpm mcp` with the read-only and build tools (`compile`, `test`, `diagnostics`, `ls`, `graph`, `why`, `config`, `install`, `classpath`). It falls out of `--json` almost for free, and uses the shared daemon when available, falling back to a warm foreground worker.
- [ ] **`mise` / Aqua registry packaging (`#42`):** ship `scpm` in the `mise`/Aqua registry so `jdx/mise-action` installs JDK + `scpm` + external tools together (replacing a bespoke `setup-scpm` Action).

**Exit:** a real 10–30 module open-source Scala project builds and tests in GitHub Actions faster than its sbt build, with readable annotations.

## Phase 2 — Daily driver

- [x] **M6:** Shared compile daemon with idle timeout and heap cap; `scpm daemon ls|top|stop|logs`. `scpm mcp` and `scpm bsp` use it. (Unix sockets only; Windows transport still to do.)
- [x] **`scpm doctor` (`#42`):** environment and config checks (JDKs, Leyden AOT availability, cache health, credentials, stale daemons, Scala 3 versions below the Metals v2 floor). Remaining in `#42`: `mise`/Aqua registry packaging once `v0.1.0` releases (`#55`).
- IDE: `.metals/mbt.json` generation, a narrow BSP server (`scpm bsp`) with solid run/test environments and source jars, and `scpm idea` to generate native IntelliJ project files.
  - [x] **M8:** `scpm ide metals` writes `.metals/mbt.json` (Metals v2 format as of v2.0.0-RC1), and `scpm idea` writes native IntelliJ project files. Sources jars are fetched on demand and are not locked. A non-frozen `scpm install` keeps both up to date when scpm owns them (an importer-owned `mbt.json` and IntelliJ files scpm didn't write are left alone; design §10).
  - [x] **M9:** `scpm bsp` is a narrow BSP 2.1 server, with `.bsp/scpm.json` written by `scpm bsp --setup`. It covers targets, sources, options, dependency sources and modules, JVM run and test environments, main and test classes, compile/test/run on the shared daemon with diagnostics and cancellation, and `debugSession/start` via `scala-debug-adapter` (design §10.3).
  - [x] **#49 tooling & protocol polish:** `scpm daemon top`, `.idea/compiler.xml` per-module `javacOptions` & bytecode target, Metals v2 `mainClasses`/`testClasses` + opt-in `--write-importer` + `scpm ide launch` + `--jvm-opt`/`--debug`, and BSP `debugSession/start` (`scala-main-class`, `scala-test-suites`, `scala-test-suites-selection`, `scala-attach-remote`), verified by automated DAP socket and CLI E2E tests. (`--watch` split to `#93`.)
  - [ ] Still to do manually in `#49`:
    - interactive GUI session checks in IntelliJ (BSP import and `.idea/`), Metals v1 over BSP, and Metals v2.
- **Declarative per-module `generators:` (`#51`):**
  - Any module (pure schema or hybrid, since `src/main/scala` is optional) declares out-of-process `generators:` in `scpm.yaml`; downstream modules simply declare `workspace:*`.
  - Stage 1: generic `run:` command or locked Maven/Coursier `tool:` (resolved in `scpm-lock.yaml` `boot:` for sha256 restore + JDK 25 Leyden AOT), Rust-owned input hashing over `inputs` globs/config/tool sha256/upstream schemas (`cache: false` and depfile escape hatches), `scpm`-owned `.scpm/gen/` directory with atomic staging/sync, module-scoped by default with opt-in per-variant scoping, and automatic generated source-root registration in `.metals/mbt.json`, `.idea`, and BSP.
  - Stage 2 (only if needed): typed out-of-process JSON-RPC provider protocol if richer generators (`smithy4s`, `twirl`) need structured config/diagnostics.
- `scpm worktree add|prune` with copy-on-write seeding of outputs and analysis.
- Cross-building to Scala.js and Scala Native: `js` and `native` platforms, linking in the worker.
- `scpm console [target]`: interactive Scala REPL on a variant's compile/runtime classpath. (Formatting and linting are delegated to `mise` + native `scalafmt` / external `scalafix` consuming `scpm` SemanticDB and JSON metadata.)
- Dependency maintenance:
  - `scpm add|remove|update|outdated|dedupe`
  - `versionScheme` conflict checks
- MCP write tools: `add_dependency`, `remove_dependency`, `update`, `outdated`.
- [x] `scpm import sbt` (`#48`): imports sbt 1.x/2.x multi-module layouts, cross-Scala variants, dependencies/scopes, `scalacOptions`/`javacOptions`, compiler plugins, repositories, overrides, catalogs, and common sbt plugin mappings, with warnings for unsupported custom settings/tasks.
- Renovate preset (JSONata manager) plus a lock fix-up GitHub Action that works with the free hosted Renovate app (design §5.8).

**Exit:** a team can use scpm instead of sbt for a working week without opening sbt.

## Phase 3 — Remote compile cache & supply chain

- Local content-addressed portable compile cache (Zinc analysis + compiled class outputs), with outputs restored cleanly when inputs + upstream API hashes match.
- Remote compile cache:
  - Turborepo-API or Bazel-remote-cache compatible, plus a GitHub Actions cache backend
  - signed entries
  - portable Zinc analysis seeding (shared with `scpm worktree`)
- Test sharding across matrix jobs, balanced by recorded duration; flaky retry reporting.
- GitHub extras: Checks API reporter for more annotations than the workflow-command cap, SARIF output, Dependency Submission.
- `scpm audit` (OSV querybatch), `minimumReleaseAge` with exact-version, expiring CVE exemptions, and `scpm audit --fix`.
- Resolver sidecar (design §5.2.1): own helper JARs embedded in release binaries (`#97`, replacing GitHub Release asset downloads) and third-party dependencies fetched via Maven repositories; optional Maven Central publishing (`#60`) or native-image later behind the same JSON protocol.
- Universal lock (design §5.4, "Systems"): already default since M2; built-in native mappings and classifier cleanups (`#63`).
- Self-bootstrap: the workspace's `scpm:` version pin makes any `scpm` binary re-exec the pinned version.

**Exit:** a no-change `scpm ci` on a 50-module repo finishes with no JVM started and cached compiles hit cleanly across CI runners and worktrees.

## Phase 4 — Release management

- `scpm change`, `scpm change status`, and `scpm change check` with **validation of the declared bump**: MiMa for every Scala and Java module, plus tasty-mima for Scala 3.
- `scpm version -r`: bumps propagated through `workspace:`, changelogs, append-only ledger.
- Lanes using Maven-ordering-safe pre-release suffixes, fixed groups and epics.
- `scpm publish -r`:
  - rewrites `workspace:` and `catalog:` to concrete versions
  - signs with PGP / Sigstore (`#54`), skipping unchanged/already-published modules automatically
  - targets Central Portal, GitHub Packages and Artifactory, with an atomic multi-module publish
- `info.versionScheme` written to POMs automatically.
- First-party update bot: `scpm upgrade` and the `scpm-upgrade` Action. It groups updates by catalog entry, applies Scalafix migrations, labels semver risk with MiMa, and bypasses the release-age gate for security fixes.

**Exit:** a multi-module library publishes to Central from a GitHub Action using only scpm.

## Phase 5 — Ecosystem and polish

- Config dependencies: presets and catalogs published as artifacts and pinned in the boot section of the lock.
- scala-steward `BuildToolAlg` contribution for scpm.
- Supply chain:
  - signature trust policy
  - a `paranoid` switch that turns on the strict settings together
  - SBOM output
- Native IntelliJ ExternalSystem plugin. It syncs from `scpm config --resolved --json` and watches the YAML, so there is no manual refresh.
- Kotlin support in the worker (maybe).
- Windows as tier 1 (decide in M2 `#40`).

## Explicitly later or never

- In-process plugins.
- sbt-style scoped settings.
- Our own resolution algorithm.
- General repo-wide task orchestration (`tasks:` / `scpm pipeline`), JDK/tool provisioning, and wrapping standalone formatters/linters (`scalafmt` / `scalafix`) inside `scpm` — delegated to `mise` (or `just` / `Makefile`), while `scpm` handles Scala module DAGs, compilation, tests, and declarative per-module `generators:`.
- Multi-language beyond the JVM, e.g. pnpm 12's Cargo/PyPI experiments.
