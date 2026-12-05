# `scpm import`

Import an existing sbt project (sbt 1.x or sbt 2.x) into `scpm-workspace.yaml` and per-module `scpm.yaml` files.

`scpm import sbt` runs `sbt` once with a temporary in-memory `AutoPlugin` injected via `--addPluginSbtFile` (without modifying your `build.sbt` or `project/` files), extracts the evaluated build graph—including per-`crossScalaVersions` snapshots, dependencies/scopes, `scalacOptions`, `javacOptions`, compiler plugins, repositories, enabled plugins, and user-authored custom settings/tasks—and validates written files with `scpm`'s own workspace loader and graph builder (rolling back on error), while `--dry-run` validates YAML syntax/schema without writing to disk.

## Examples

```bash
# Preview the import and any warnings without writing files
scpm import sbt --dry-run

# Import an sbt build in the current directory
scpm import sbt

# Replace existing scpm-workspace.yaml / scpm.yaml files
scpm import sbt --force

# Inline all dependency versions instead of generating a workspace catalog
scpm import sbt --no-catalog

# Save the raw evaluated sbt JSON snapshot for inspection or offline re-import
scpm import sbt --write-export sbt-export.json
scpm import sbt --from-export sbt-export.json --dry-run
```

## Supported sbt Features

- **Project layouts:** Single-module sbt builds become a single root `scpm.yaml`; multi-module builds become `scpm-workspace.yaml` plus per-module `scpm.yaml` files (skipping empty root aggregate projects).
- **Cross-Scala builds:** Evaluates each entry in `crossScalaVersions` (`2.12`, `2.13`, `3`), factors common dependencies/options into the module base, and places version-specific entries into quoted `variants:` overlays (`'2.13'`, `'3'`, `'2.12'`).
- **Java-only modules:** Modules with `crossPaths := false` and `autoScalaLibrary := false` map to `scala: none`.
- **Dependencies & scopes:** Maps `Compile`, `Provided` / `compile-internal`, `Runtime`, `Test` / `test-internal`, `compilerPlugin` (`plugin`), `workspace:*` inter-module `.dependsOn(...)`, `exclusions`, `classifier`, artifact `type`, `intransitive()`, `CrossVersion` (`java` / `binary` / `full` / `For3Use2_13` / `For2_13Use3`), `dependencyOverrides`, and custom `MavenRepository` resolvers.
- **Options & IDE settings:** Lifts `--release` / `-release` / `-java-output-version` to `release:`, strips machine-local `-Xplugin:` paths, maps `SemanticdbPlugin` (`semanticdbEnabled := true`) to `ide.semanticdb: true`, and hoists shared dependency versions across 2+ modules into `catalog:`.
- **Diagnostics:** Emits clear warnings for unsupported custom sbt settings/tasks (with file and line number), non-Maven resolvers, version ranges, `sourceGenerators`, unmanaged JARs, `test->test` dependencies, and non-JVM platforms.

## Common sbt Plugin Mappings

| sbt plugin | `scpm` handling / migration |
|---|---|
| `SemanticdbPlugin` | Mapped to `ide.semanticdb: true` when enabled |
| `JUnitXmlReportPlugin`, `DependencyTreePlugin` | Built into `scpm test`, `scpm graph`, and `scpm why` |
| `sbt-tpolecat`, `sbt-typelevel-settings`, `sbt-wartremover` | Evaluated `scalacOptions` and compiler plugins imported directly |
| `sbt-bloop`, `sbt-metals` | Replaced by `scpm ide metals`, `scpm idea`, and `scpm bsp --setup` |
| `sbt-scalafmt`, `sbt-scalafix` | Warned; run standalone `scalafmt` / `scalafix` via `mise` |
| `sbt-buildinfo`, `sbt-protoc`, `smithy4s`, `sbt-twirl` | Warned with detected hints (planned `generators:` in Phase 2, `#51`) |
| `sbt-assembly`, `sbt-native-packager` | Warned with recipe using `scpm classpath --kind runtime` / `mise` |
| `ScalaJSPlugin`, `ScalaNativePlugin`, `scalajs-bundler` | Skips non-JVM targets with warning (`platforms: [js, native]` planned in Phase 2, `#46`) |
| `sbt-ci-release`, `sbt-pgp`, `sbt-sonatype`, `sbt-dynver`, `sbt-mima` | Preserves `publish:` & `versionScheme:`; warns (`scpm publish` / `change` planned in Phase 4, `#54`) |
| `sbt-updates`, `sbt-dependency-check` | Warned (planned `scpm outdated`/`update` and `scpm audit`) |
| Unrecognized AutoPlugins | Warned by plugin FQCN and affected modules |

## Reference

<!-- BEGIN:CLI:import -->
### `scpm import --help`

```text
Import an existing project from another build tool

Usage: scpm import [OPTIONS] <COMMAND>

Commands:
  sbt   Import an sbt project into `scpm-workspace.yaml` and per-module `scpm.yaml` files
  help  Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm import sbt --help`

```text
Import an sbt project into `scpm-workspace.yaml` and per-module `scpm.yaml` files

Usage: scpm import sbt [OPTIONS]

Options:
  -C, --dir <DIR>            Run as if started in this directory
      --force                Overwrite existing `scpm-workspace.yaml` and `scpm.yaml` files
      --dry-run              Show what would be generated and any warnings without writing files
      --json                 Machine-readable JSON output (including errors)
      --no-catalog           Inline every dependency version instead of creating a workspace `catalog:`
      --no-daemon            Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>    Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --sbt <PATH>           Path to the `sbt` executable (default: `sbt` from PATH)
      --from-export <FILE>   Import from a pre-exported JSON build description instead of running sbt
      --write-export <FILE>  Also save the raw sbt build export JSON to this file
  -h, --help                 Print help
```
<!-- END:CLI:import -->
