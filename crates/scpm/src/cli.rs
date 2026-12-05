//! Command-line interface.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::compile;
use crate::config::{ModuleFile, WorkspaceFile};
use crate::diag::Diagnostics;
use crate::filter;
use crate::graph::Graph;
use crate::ide;
use crate::install::{self, ClasspathKind, InstallOptions, InstallSummary};
use crate::lockfile::Lockfile;
use crate::report::{Event, Mode, Reporter, RunError};
use crate::testing;
use crate::workspace::{self, Workspace};

#[derive(Debug, Parser)]
#[command(name = "scpm", version, about = "A fast, package-manager-first workspace tool for Scala")]
pub struct Cli {
    /// Run as if started in this directory.
    #[arg(short = 'C', long = "dir", global = true, value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// Machine-readable JSON output (including errors).
    #[arg(long, global = true)]
    pub json: bool,
    /// Don't use the shared compile daemon; run a worker for this command only (also
    /// `SCPM_NO_DAEMON=1`; always the case in CI).
    #[arg(long, global = true)]
    pub no_daemon: bool,
    /// Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`,
    /// `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`.
    #[arg(short = 'F', long = "filter", global = true, value_name = "SELECTOR")]
    pub filter: Vec<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start a single-module project (or with --workspace, a workspace with one app module), or
    /// add a module to the workspace around DIR. Never overwrites a file; needs no network.
    Init {
        /// The directory to initialize (created if missing). Inside a workspace, it becomes a
        /// new library module, and the workspace's `modules:` must match it.
        // Not `dir`: that id is the global `-C/--dir`, and clap would fill both.
        #[arg(default_value = ".", value_name = "DIR")]
        path: PathBuf,
        /// The module's name: default `app` in a new workspace, else the directory's name.
        #[arg(long)]
        name: Option<String>,
        /// A full Scala version, e.g. `2.13.18`: the new project's or workspace's (default
        /// `3.9.0`), or the new module's own.
        #[arg(long, value_name = "VERSION")]
        scala: Option<String>,
        /// Start a workspace (`scpm-workspace.yaml` and the module in `modules/<name>`) instead
        /// of a single-module project.
        #[arg(long)]
        workspace: bool,
    },
    /// Convert a project to another layout.
    Convert {
        #[command(subcommand)]
        to: ConvertTarget,
    },
    /// Import an existing project from another build tool.
    Import {
        #[command(subcommand)]
        from: ImportSource,
    },
    /// List modules and their variants.
    Ls,
    /// Print the resolved configuration of modules or variants.
    #[command(args_conflicts_with_subcommands = true)]
    Config {
        #[command(subcommand)]
        action: Option<ConfigCommand>,
        /// Module names or variant ids; shorthand for `-F`.
        targets: Vec<String>,
    },
    /// Print the module graph.
    Graph {
        #[arg(long, value_enum, default_value_t = GraphFormat::Text)]
        format: GraphFormat,
    },
    /// Lock stale variants and restore every locked artifact into the coursier cache.
    Install {
        /// Fail if the lockfile is out of date instead of updating it (default when CI=true).
        #[arg(long)]
        frozen: bool,
        /// Re-hash cached artifacts against the lock and re-download any that don't match.
        #[arg(long)]
        verify: bool,
        /// Also restore these systems' files (e.g. `linux-x86_64`), besides the host system's.
        #[arg(long = "system", value_name = "SYSTEM", value_delimiter = ',', conflicts_with = "all_systems")]
        systems: Vec<String>,
        /// Restore every system's files, not just the host system's.
        #[arg(long)]
        all_systems: bool,
        /// Lock for scpm's current default system set, replacing the one the lock's header
        /// recorded (only when `lock.systems` is unset).
        #[arg(long)]
        reset_systems: bool,
    },
    /// Compile modules (and what they depend on). Unchanged variants are skipped without a JVM.
    Compile {
        /// Module names or variant ids; shorthand for `-F`.
        targets: Vec<String>,
        /// Also compile test sources.
        #[arg(long)]
        tests: bool,
        #[arg(long)]
        frozen: bool,
    },
    /// Compile and run tests (forked JVM per variant; JUnit XML in .scpm/out/<id>/test-reports).
    /// Tests run with the module directory as their working directory.
    Test {
        /// Module names or variant ids; shorthand for `-F`.
        targets: Vec<String>,
        /// Only suites whose fully qualified name matches this glob (repeatable).
        #[arg(long = "suite", value_name = "GLOB")]
        suites: Vec<String>,
        /// Only test cases with this name (repeatable).
        #[arg(short = 't', long = "test", value_name = "NAME")]
        tests: Vec<String>,
        /// Kill a variant's test JVM after this many seconds (0: never; default 1800, or disabled under --debug).
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Extra JVM option passed to the test JVM (repeatable).
        #[arg(long = "jvm-opt", value_name = "OPT", allow_hyphen_values = true)]
        jvm_opts: Vec<String>,
        /// Start the test JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port).
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "5005", value_name = "PORT")]
        debug: Option<u16>,
        #[arg(long)]
        frozen: bool,
    },
    /// What CI runs: a frozen install (a missing or stale lock is an error), then compile every
    /// selected variant with its test sources and run its tests. Covers the whole workspace
    /// unless `-F` narrows it. Needs only a JDK when the lock is up to date: no `cs`. Compiles on
    /// a worker of its own, never the shared daemon, so nothing outlives the build.
    Ci {
        /// Kill a variant's test JVM after this many seconds (0: never).
        #[arg(long, default_value_t = TEST_TIMEOUT_SECS)]
        timeout: u64,
    },
    /// Compile a module and run its main class with the remaining arguments. The program runs
    /// in the current directory (not the module's, and not `-C`'s), like `java` would.
    Run {
        /// Variant id or a module with a single variant; may be left out when there is only one
        /// module.
        target: Option<String>,
        /// Main class (default: the module's `mainClass`).
        #[arg(long)]
        main: Option<String>,
        /// Extra JVM option passed to the JVM (repeatable).
        #[arg(long = "jvm-opt", value_name = "OPT", allow_hyphen_values = true)]
        jvm_opts: Vec<String>,
        /// Start the JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port).
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "5005", value_name = "PORT")]
        debug: Option<u16>,
        #[arg(long)]
        frozen: bool,
        /// Arguments for the program (after `--`).
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Manage the shared compile daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Serve the Model Context Protocol on stdio for agents (keeps a compile worker warm).
    Mcp,
    /// Serve the Build Server Protocol on stdio, for IntelliJ, Metals v1 and other BSP clients
    /// (they start it through `.bsp/scpm.json`; `--setup` writes that file).
    Bsp {
        /// Write `.bsp/scpm.json` (pointing at this scpm binary) instead of serving, so BSP
        /// clients find scpm. A non-frozen `scpm install` keeps it up to date afterwards.
        #[arg(long)]
        setup: bool,
        /// With --setup: replace a `.bsp/scpm.json` that scpm didn't write.
        #[arg(long, requires = "setup")]
        force: bool,
    },
    /// Explain why an artifact is on the classpath (`org::name`, `org:name_3` or `name`).
    Why {
        artifact: String,
        /// Explain this system's classpath instead of the host system's.
        #[arg(long, value_name = "SYSTEM")]
        system: Option<String>,
    },
    /// Print a variant's classpath (installs first if the lockfile is stale).
    Classpath {
        /// Variant id, e.g. `core@jvm-3`, or a module with a single variant.
        target: String,
        #[arg(long, value_enum, default_value_t = ClasspathKind::Compile)]
        kind: ClasspathKind,
        #[arg(long)]
        frozen: bool,
        /// Print this system's classpath (e.g. `linux-x86_64`) instead of the host system's;
        /// its files are restored too.
        #[arg(long, value_name = "SYSTEM")]
        system: Option<String>,
    },
    /// Print the JSON Schema of a configuration file.
    Schema {
        #[arg(value_enum)]
        file: SchemaFile,
    },
    /// Generate IDE project files from the workspace and the lockfile (installs first if the
    /// lock is stale). A non-frozen `scpm install` keeps generated files up to date.
    Ide {
        #[command(subcommand)]
        target: IdeTarget,
    },
    /// Generate native IntelliJ project files in `.idea/` (same as `scpm ide idea`).
    Idea(IdeaArgs),
    /// Check JDKs, Leyden AOT availability, caches, daemons, credentials, and workspace health.
    Doctor,
}

#[derive(Debug, Subcommand)]
pub enum ConvertTarget {
    /// Turn a single-module project into a workspace: the module moves to `modules/<name>`
    /// (its scpm.yaml and source directories) and the workspace settings move into a new
    /// scpm-workspace.yaml, comments included. The lock stays valid.
    Workspace {
        /// Where the module goes, relative to the root (default `modules/<name>`).
        #[arg(long, value_name = "DIR")]
        module_dir: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ImportSource {
    /// Import an sbt project into `scpm-workspace.yaml` and per-module `scpm.yaml` files.
    Sbt {
        /// Overwrite existing `scpm-workspace.yaml` and `scpm.yaml` files.
        #[arg(long)]
        force: bool,
        /// Show what would be generated and any warnings without writing files.
        #[arg(long)]
        dry_run: bool,
        /// Inline every dependency version instead of creating a workspace `catalog:`.
        #[arg(long)]
        no_catalog: bool,
        /// Path to the `sbt` executable (default: `sbt` from PATH).
        #[arg(long, value_name = "PATH")]
        sbt: Option<PathBuf>,
        /// Import from a pre-exported JSON build description instead of running sbt.
        #[arg(long, value_name = "FILE", conflicts_with = "sbt")]
        from_export: Option<PathBuf>,
        /// Also save the raw sbt build export JSON to this file.
        #[arg(long, value_name = "FILE")]
        write_export: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum IdeTarget {
    /// Write `.metals/mbt.json`, the build description Metals v2 reads.
    Metals {
        /// Write the file here instead (e.g. `"$MBT_OUTPUT_FILE"` in a Metals `*.mbt.sh`
        /// importer script).
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Also generate an executable `scpm.mbt.sh` Metals v2 importer script at the workspace root.
        #[arg(long, conflicts_with = "output")]
        write_importer: bool,
        /// With --write-importer: replace an existing `scpm.mbt.sh` that scpm didn't generate.
        #[arg(long, requires = "write_importer")]
        force: bool,
        #[command(flatten)]
        sources: SourcesArgs,
        #[arg(long)]
        frozen: bool,
    },
    /// Run or test a Metals v2 namespace (e.g. `app@jvm-3` or `app@jvm-3:test`).
    Launch {
        /// Namespace id (`<variant>` or `<variant>:test`).
        namespace: String,
        /// Main class (main namespaces only; default: the module's `mainClass`).
        #[arg(long)]
        main: Option<String>,
        /// Only suites whose fully qualified name matches this glob (test namespaces only).
        #[arg(long = "suite", value_name = "GLOB")]
        suites: Vec<String>,
        /// Only test cases with this name (test namespaces only).
        #[arg(short = 't', long = "test", value_name = "NAME")]
        tests: Vec<String>,
        /// Kill a test JVM after this many seconds (0: never).
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Extra JVM option passed to the launched JVM (repeatable).
        #[arg(long = "jvm-opt", value_name = "OPT", allow_hyphen_values = true)]
        jvm_opts: Vec<String>,
        /// Start the JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port).
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "5005", value_name = "PORT")]
        debug: Option<u16>,
        /// Print the launch command after compiling instead of running it.
        #[arg(long)]
        print_command: bool,
        #[arg(long)]
        frozen: bool,
        /// Arguments for a main class (after `--`).
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Write native IntelliJ project files in `.idea/`: one module per scpm module (its
    /// `ide.primary` variant), libraries, Scala SDKs and the project JDK.
    Idea(IdeaArgs),
}

#[derive(Debug, Clone, Copy, clap::Args)]
pub struct SourcesArgs {
    /// Don't download missing sources jars; use only those already in the coursier cache.
    #[arg(long)]
    no_sources: bool,
    /// Ask again for sources jars of modules recorded as publishing none.
    #[arg(long, conflicts_with = "no_sources")]
    refresh_sources: bool,
}

impl SourcesArgs {
    fn options(self) -> ide::SourcesOptions {
        ide::SourcesOptions { fetch: !self.no_sources, refresh: self.refresh_sources }
    }
}

#[derive(Debug, Clone, clap::Args)]
pub struct IdeaArgs {
    #[command(flatten)]
    sources: SourcesArgs,
    /// Also replace IntelliJ files that scpm didn't generate (by default they are left alone).
    #[arg(long)]
    force: bool,
    #[arg(long)]
    frozen: bool,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Show where each repository's credentials, mirror and proxy come from (machine-local
    /// settings), and which settings of other tools are ignored.
    Explain,
}

#[derive(Debug, Subcommand)]
pub enum DaemonAction {
    /// List running daemons.
    Ls,
    /// Stop every running daemon (waiting up to 30 s for active compiles).
    Stop {
        /// Cancel active compiles instead of waiting for them.
        #[arg(long)]
        force: bool,
    },
    /// Print the log of the most recently active daemon.
    Logs {
        /// Only the last N lines.
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
    },
    /// Monitor running daemons (snapshot when piped or `--once`).
    Top {
        /// Refresh interval in seconds for the interactive view.
        #[arg(long, default_value_t = 1.0, value_name = "SECS")]
        interval: f64,
        /// Print one snapshot and exit.
        #[arg(long)]
        once: bool,
    },
    /// Run a daemon in the foreground (started automatically by other commands).
    #[command(hide = true)]
    Serve {
        #[arg(long)]
        key: String,
        /// A worker classpath entry (repeated).
        #[arg(long = "cp")]
        classpath: Vec<PathBuf>,
        /// A worker JVM option (repeated), e.g. `--jvm-opt=-Xmx4g`.
        #[arg(long = "jvm-opt", allow_hyphen_values = true)]
        jvm_options: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum GraphFormat {
    Text,
    Json,
    Dot,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SchemaFile {
    Workspace,
    Module,
    /// A single-module project's `scpm.yaml`: module and workspace keys.
    SingleModule,
    /// The user config with machine-local settings (design §5.9).
    UserConfig,
}

/// Exit codes: 0 success, 1 the command failed (including writing its output), 2 invalid
/// configuration or usage.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    let is_ci = matches!(cli.command, Command::Ci { .. });
    let dir = cli.dir.clone();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Config(diags)) => {
            if json {
                let error = serde_json::json!({"ok": false, "error": {"kind": "config", "diagnostics": diags}});
                print_json(&error).unwrap_or_else(report_write_error);
            } else {
                eprintln!("{diags}");
                if is_ci && Mode::detect(json) == Mode::Github {
                    let prefix = ci_repo_prefix(dir.as_deref());
                    let report_diags = crate::report::github::from_config_diagnostics(&diags, "ci", &prefix);
                    crate::report::github::emit(&report_diags, &[], &[], "ci", false, None);
                }
            }
            ExitCode::from(2)
        }
        Err(Failure::Usage(message)) => {
            if json {
                let error = serde_json::json!({"ok": false, "error": {"kind": "usage", "message": message}});
                print_json(&error).unwrap_or_else(report_write_error);
            } else {
                eprintln!("error: {message}");
                if is_ci && Mode::detect(json) == Mode::Github {
                    let err = RunError::new(message);
                    crate::report::github::emit(&[], &[], &[], "ci", false, Some(&err));
                }
            }
            ExitCode::from(2)
        }
        Err(Failure::Silent) => ExitCode::FAILURE,
        Err(Failure::Exit(code)) => ExitCode::from(code),
        // A closed pipe (`scpm ls | head`) is not an error.
        Err(Failure::Output(e)) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(Failure::Output(e)) => {
            report_write_error(e);
            ExitCode::FAILURE
        }
        Err(Failure::Command(message)) => {
            if json {
                let _ = print_json(&serde_json::json!({"ok": false, "error": {"kind": "command", "message": message}}));
            } else {
                eprintln!("error: {message}");
                if is_ci && Mode::detect(json) == Mode::Github {
                    let err = RunError::new(message);
                    crate::report::github::emit(&[], &[], &[], "ci", false, Some(&err));
                }
            }
            ExitCode::FAILURE
        }
    }
}

/// Reports a failed stdout write on stderr (a closed pipe is not reported). When the output was
/// a JSON error, the exit code stays that error's.
fn report_write_error(e: io::Error) {
    if e.kind() != io::ErrorKind::BrokenPipe {
        eprintln!("error: cannot write output: {e}");
    }
}

enum Failure {
    Config(Diagnostics),
    Usage(String),
    /// The command ran and failed (resolution, download, stale lock): exit code 1.
    Command(String),
    /// Failed, and the reporter already said why: exit code 1, nothing more to print.
    Silent,
    /// Pass through a child process's exit code (`scpm run`).
    Exit(u8),
    /// Writing to stdout failed.
    Output(io::Error),
}

impl From<install::InstallError> for Failure {
    fn from(e: install::InstallError) -> Self {
        match e {
            install::InstallError::MachineConfig(diags) | install::InstallError::Workspace(diags) => {
                Failure::Config(diags)
            }
            install::InstallError::Repo(crate::repo::RepoError::CredentialClash(d)) => Failure::Config(d.into()),
            other => Failure::Command(other.to_string()),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::Output(e)
    }
}

impl From<Diagnostics> for Failure {
    fn from(d: Diagnostics) -> Self {
        Failure::Config(d)
    }
}

impl From<filter::FilterError> for Failure {
    fn from(e: filter::FilterError) -> Self {
        Failure::Usage(e.to_string())
    }
}

fn run(cli: Cli) -> Result<(), Failure> {
    if cli.no_daemon {
        crate::daemon::disable();
    }
    let cwd = std::env::current_dir().map_err(|e| Failure::Usage(e.to_string()))?;
    let start = match &cli.dir {
        Some(d) => cwd.join(d),
        None => cwd,
    };
    match cli.command {
        Command::Init { path, name, scala, workspace } => {
            let target = start.join(&path);
            let opts = crate::init::InitOptions { name, scala, workspace };
            let report = crate::init::init(&target, &opts).map_err(|e| {
                let message = e.to_string();
                match e {
                    // Said first, then the diagnostics that explain it.
                    crate::init::InitError::Invalid(d) | crate::init::InitError::Workspace(d) => {
                        eprintln!("error: {message}");
                        Failure::Config(d)
                    }
                    crate::init::InitError::Io(_) => Failure::Command(message),
                    crate::init::InitError::Usage(_) => Failure::Usage(message),
                }
            })?;
            if cli.json {
                print_json(&report)?;
            } else {
                print_init(&report)?;
            }
            Ok(())
        }
        Command::Convert { to: ConvertTarget::Workspace { module_dir } } => {
            let opts = crate::convert::ConvertOptions { module_dir };
            let report = crate::convert::to_workspace(&start, &opts).map_err(|e| {
                let message = e.to_string();
                match e {
                    crate::convert::ConvertError::Project(d) | crate::convert::ConvertError::Invalid(d) => {
                        eprintln!("error: {message}");
                        Failure::Config(d)
                    }
                    crate::convert::ConvertError::Io(_) => Failure::Command(message),
                    crate::convert::ConvertError::Usage(_) => Failure::Usage(message),
                }
            })?;
            if cli.json {
                print_json(&report)?;
            } else {
                print_convert(&report)?;
            }
            Ok(())
        }
        Command::Import { from: ImportSource::Sbt { force, dry_run, no_catalog, sbt, from_export, write_export } } => {
            reject_filter(&cli.filter, "import")?;
            let opts = crate::import::ImportOptions { force, dry_run, no_catalog, sbt, from_export, write_export };
            let report = crate::import::import_sbt(&start, &opts).map_err(|e| {
                let message = e.to_string();
                match e {
                    crate::import::ImportError::Invalid(d) => {
                        eprintln!("error: {message}");
                        Failure::Config(d)
                    }
                    crate::import::ImportError::Io(_) | crate::import::ImportError::Sbt(_) => Failure::Command(message),
                    crate::import::ImportError::Usage(_) => Failure::Usage(message),
                }
            })?;
            if cli.json {
                print_json(&report)?;
            } else {
                print_import(&report)?;
            }
            Ok(())
        }
        Command::Schema { file } => {
            let schema = match file {
                SchemaFile::Workspace => schemars::schema_for!(WorkspaceFile),
                SchemaFile::Module => schemars::schema_for!(ModuleFile),
                SchemaFile::SingleModule => crate::config::single_module_schema(),
                SchemaFile::UserConfig => schemars::schema_for!(crate::machine::UserConfigFile),
            };
            Ok(print_json(&schema)?)
        }
        Command::Ls => {
            let (ws, graph) = load(&start)?;
            let selected = filter::select(&ws, &graph, &cli.filter, &invocation_dir(&start)?)?;
            let rows: Vec<LsRow> = ws
                .modules
                .iter()
                .flat_map(|m| m.variants.iter().map(move |v| (m, v)))
                .filter(|(_, v)| selected.contains(&v.id))
                .map(|(m, v)| LsRow { id: v.id.clone(), module: m.name.clone(), dir: m.dir.clone() })
                .collect();
            if cli.json {
                print_json(&rows)?;
            } else {
                let width = rows.iter().map(|r| r.id.len()).max().unwrap_or(0);
                let mut out = io::stdout().lock();
                for r in rows {
                    writeln!(out, "{:width$}  {}", r.id, r.dir)?;
                }
                out.flush()?;
            }
            Ok(())
        }
        Command::Config { action: Some(ConfigCommand::Explain), .. } => {
            let (ws, _) = load_quiet(&start)?;
            let explanation = crate::explain::explain(&ws)?;
            if cli.json {
                print_json(&explanation)?;
            } else {
                let mut out = io::stdout().lock();
                out.write_all(crate::explain::render(&explanation).as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
        Command::Config { action: None, targets } => {
            let (ws, graph) = load(&start)?;
            let mut selectors = cli.filter.clone();
            selectors.extend(targets);
            let selected = filter::select(&ws, &graph, &selectors, &invocation_dir(&start)?)?;
            let variants: Vec<_> = ws.variants().filter(|v| selected.contains(&v.id)).collect();
            if cli.json {
                print_json(&variants)?;
            } else {
                let mut out = io::stdout().lock();
                out.write_all(serde_yaml_ng::to_string(&variants).expect("variants serialize").as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
        Command::Install { frozen, verify, systems, all_systems, reset_systems } => {
            let (ws, graph) = load_quiet(&start)?;
            let frozen = frozen || in_ci();
            let toolchain_jdk_warning = check_toolchain_jdk(&ws, frozen)?;
            for s in &systems {
                check_system_name(s)?;
            }
            let restore = if all_systems {
                install::RestoreSystems::All
            } else if systems.is_empty() {
                install::RestoreSystems::Host
            } else {
                install::RestoreSystems::Also(systems)
            };
            let mut summary = install::install(
                &ws,
                &graph,
                InstallOptions { frozen, verify, restore, reset_systems, upgrade_systems: true, resolver: None },
            )?;
            summary.warnings.splice(0..0, ws.warnings.iter().cloned());
            if let Some(warning) = toolchain_jdk_warning {
                summary.warnings.push(warning);
            }
            if cli.json {
                print_json(&summary)?;
            } else {
                print_install_summary(&summary)?;
            }
            if !frozen && let Some(lock) = Lockfile::read(&ws.root).map_err(|e| Failure::Command(e.to_string()))? {
                let (lock, _) = install::host_projection(&lock)?;
                report_refresh(&ide::refresh(&ws, &lock));
            }
            Ok(())
        }
        Command::Ide { target: IdeTarget::Metals { output, write_importer, force, sources, frozen } } => {
            let (ws, graph) = load_quiet(&start)?;
            let lock = install_quietly(&ws, &graph, frozen)?;
            let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
            let opts = ide::metals::Options {
                output: output.map(|o| start.join(o)),
                sources: sources.options(),
                write_importer,
                force,
            };
            let mut s = ide::metals::generate(&tc, &opts).map_err(|e| Failure::Command(e.to_string()))?;
            s.warnings.splice(0..0, ws.warnings);
            if cli.json {
                print_json(&s)?;
            } else {
                for w in &s.warnings {
                    eprintln!("warning: {w}");
                }
                println!(
                    "{} {} ({} namespaces, {} dependency modules; sources jars: {} cached, {} fetched, {} unavailable)",
                    if s.written { "Wrote" } else { "Up to date:" },
                    s.path,
                    s.namespaces,
                    s.dependency_modules,
                    s.sources.cached,
                    s.sources.fetched,
                    s.sources.missing
                );
                if let Some(imp) = &s.importer {
                    println!("Importer script: {imp}");
                }
            }
            Ok(())
        }
        Command::Ide {
            target:
                IdeTarget::Launch { namespace, main, suites, tests, timeout, jvm_opts, debug, print_command, frozen, args },
        } => run_ide_launch(
            &start,
            &cli.filter,
            cli.json,
            IdeLaunchArgs { namespace, main, suites, tests, timeout, jvm_opts, debug, print_command, frozen, args },
        ),
        Command::Ide { target: IdeTarget::Idea(args) } | Command::Idea(args) => {
            let (ws, graph) = load_quiet(&start)?;
            let lock = install_quietly(&ws, &graph, args.frozen)?;
            let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
            let mut s =
                ide::idea::generate(&tc, &ide::idea::Options { sources: args.sources.options(), force: args.force })
                    .map_err(|e| Failure::Command(e.to_string()))?;
            if let Some(w) = s.skipped_warning() {
                s.warnings.insert(0, w);
            }
            s.warnings.splice(0..0, ws.warnings);
            if cli.json {
                print_json(&s)?;
            } else {
                for w in &s.warnings {
                    eprintln!("warning: {w}");
                }
                for (module, variant) in &s.modules {
                    println!("{module}: {variant}");
                }
                println!(
                    "{} IntelliJ module{}, {} libraries; {} file{} written, {} removed, {} skipped (open the workspace directory in IntelliJ)",
                    s.modules.len(),
                    if s.modules.len() == 1 { "" } else { "s" },
                    s.libraries,
                    s.written.len(),
                    if s.written.len() == 1 { "" } else { "s" },
                    s.removed.len(),
                    s.skipped.len()
                );
            }
            Ok(())
        }
        Command::Compile { targets, tests, frozen } => {
            let (ws, graph) = load(&start)?;
            if let Some(warning) = check_toolchain_jdk(&ws, frozen || in_ci())? {
                eprintln!("warning: {warning}");
            }
            let mut selectors = cli.filter.clone();
            selectors.extend(targets);
            let selected = filter::select(&ws, &graph, &selectors, &invocation_dir(&start)?)?;
            let (lock, _) = ensure_installed(&ws, &graph, frozen)?;
            let _guard = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
            let started = std::time::Instant::now();
            let reporter = std::sync::Arc::new(Reporter::new(Mode::detect(cli.json), &ws.root, &run_id()));
            reporter.emit(Event::RunStart { run: run_id(), command: "compile".into() });
            let result = compile::Toolchain::new(&ws, &lock).and_then(|tc| {
                let handle = compile::WorkerHandle::new(&tc, reporter.clone());
                let result =
                    compile::compile(&tc, &graph, &selected, compile::Scope { tests, runtime: false }, &handle);
                handle.shutdown();
                result
            });
            let elapsed = started.elapsed().as_millis() as u64;
            match result {
                Ok(ok) => {
                    reporter.finish("compile", ok, elapsed, None);
                    if ok { Ok(()) } else { Err(Failure::Silent) }
                }
                // The reporter includes the error, so JSON output stays one document.
                Err(e) => {
                    let err = run_error_from_compile(&e);
                    reporter.finish("compile", false, elapsed, Some(&err));
                    Err(Failure::Silent)
                }
            }
        }
        Command::Test { targets, suites, tests, timeout, jvm_opts, debug, frozen } => {
            let (ws, graph) = load(&start)?;
            if let Some(warning) = check_toolchain_jdk(&ws, frozen || in_ci())? {
                eprintln!("warning: {warning}");
            }
            let mut selectors = cli.filter.clone();
            selectors.extend(targets);
            let selected = filter::select(&ws, &graph, &selectors, &invocation_dir(&start)?)?;
            let (lock, _) = ensure_installed(&ws, &graph, frozen)?;
            let ws_lock = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
            let started = std::time::Instant::now();
            let reporter = std::sync::Arc::new(Reporter::new(Mode::detect(cli.json), &ws.root, &run_id()));
            reporter.emit(Event::RunStart { run: run_id(), command: "test".into() });
            let mut extra_jvm_options = jvm_opts;
            if let Some(port) = debug {
                extra_jvm_options.push(testing::jdwp_option(port));
            }
            let opts = testing::TestOptions {
                filters: suites,
                test_names: tests,
                timeout: test_timeout(timeout, debug.is_some()),
                report_name: None,
                extra_jvm_options,
                debug: debug.is_some(),
            };
            let (ok, error) = compile_and_test(&ws, &graph, &lock, &selected, &opts, &reporter, Some(ws_lock));
            reporter.finish("test", ok, started.elapsed().as_millis() as u64, error.as_ref());
            if ok { Ok(()) } else { Err(Failure::Silent) }
        }
        Command::Ci { timeout } => {
            // A foreground worker, as design §3.2 has it for CI, whether or not the CI system
            // sets `CI=true` (Jenkins, TeamCity and Azure Pipelines don't): a shared daemon would
            // idle on after the build.
            crate::daemon::disable();
            let (ws, graph) = load(&start)?;
            let selected = filter::select(&ws, &graph, &cli.filter, &invocation_dir(&start)?)?;
            let started = std::time::Instant::now();
            // Always frozen, in CI or not: CI builds what was committed. With an up-to-date lock
            // this only restores from the lock, so it never runs `cs` or the resolver. Frozen
            // also leaves IDE files alone.
            let installed = if let Some(msg) =
                crate::system::check_toolchain_jdk(ws.config.toolchain.jdk.as_deref()).message(ws.settings_file())
            {
                Err(RunError::new(msg).in_file(ws.settings_file()))
            } else {
                match install::ensure(&ws, &graph, true) {
                    Ok((lock, summary)) => {
                        report_ensure(&summary);
                        Ok(lock)
                    }
                    Err(install::InstallError::MachineConfig(diags)) | Err(install::InstallError::Workspace(diags)) => {
                        return Err(Failure::Config(diags));
                    }
                    Err(install::InstallError::Repo(crate::repo::RepoError::CredentialClash(d))) => {
                        return Err(Failure::Config(d.into()));
                    }
                    // A stale lock, a failed download, …: part of the run's one summary.
                    Err(e) => Err(run_error_from_install(&e)),
                }
            };
            // Held until the run's log is written, as for `compile` and `test`, so another
            // command in this checkout never builds or writes `.scpm/runs` at the same time; a
            // failed install's summary is written under it too.
            let _guard = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
            let reporter = std::sync::Arc::new(Reporter::new(Mode::detect(cli.json), &ws.root, &run_id()));
            reporter.emit(Event::RunStart { run: run_id(), command: "ci".into() });
            let opts = testing::TestOptions {
                timeout: (timeout > 0).then(|| std::time::Duration::from_secs(timeout)),
                ..Default::default()
            };
            let (ok, error) = match installed {
                Ok(lock) => compile_and_test(&ws, &graph, &lock, &selected, &opts, &reporter, None),
                Err(err) => {
                    // As a run that gets as far as testing does: no report is left from before.
                    testing::clear_reports_of(&ws.root, selected.iter().map(String::as_str));
                    (false, Some(err))
                }
            };
            reporter.finish("ci", ok, started.elapsed().as_millis() as u64, error.as_ref());
            if ok { Ok(()) } else { Err(Failure::Silent) }
        }
        Command::Run { target, main, jvm_opts, debug, frozen, args } => {
            let (ws, graph) = load(&start)?;
            if let Some(warning) = check_toolchain_jdk(&ws, frozen || in_ci())? {
                eprintln!("warning: {warning}");
            }
            let target = match (target, &ws.modules[..]) {
                (Some(t), _) => t,
                (None, [only]) => only.name.clone(),
                (None, []) => return Err(Failure::Usage("the workspace has no modules to run".into())),
                (None, modules) => {
                    let names: Vec<&str> = modules.iter().map(|m| m.name.as_str()).collect();
                    return Err(Failure::Usage(format!(
                        "the workspace has {} modules; name the one to run: {}",
                        names.len(),
                        names.join(", ")
                    )));
                }
            };
            // The target must also pass the global --filter (an intersection, as for `classpath`).
            let cwd = invocation_dir(&start)?;
            let mut selected = filter::select(&ws, &graph, std::slice::from_ref(&target), &cwd)?;
            if !cli.filter.is_empty() {
                let allowed = filter::select(&ws, &graph, &cli.filter, &cwd)?;
                selected.retain(|id| allowed.contains(id));
                if selected.is_empty() {
                    return Err(Failure::Usage(format!("`{target}` is excluded by --filter")));
                }
            }
            let [id] = selected.iter().collect::<Vec<_>>()[..] else {
                return Err(Failure::Usage(format!(
                    "`{target}` matches {} variants; name one: {}",
                    selected.len(),
                    selected.iter().cloned().collect::<Vec<_>>().join(", ")
                )));
            };
            let (lock, _) = ensure_installed(&ws, &graph, frozen)?;
            let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
            let v = ws.variant(id).expect("selected ids exist");
            {
                let _guard = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
                // Build output goes to stderr only; stdout belongs to the program.
                let reporter = std::sync::Arc::new(Reporter::new(Mode::Text, &ws.root, &run_id()));
                let handle = compile::WorkerHandle::new(&tc, reporter.clone());
                let target: std::collections::BTreeSet<String> = [v.id.clone()].into();
                let compiled =
                    compile::compile(&tc, &graph, &target, compile::Scope { tests: false, runtime: true }, &handle);
                // Stop the compile worker before the program starts.
                handle.shutdown();
                if !compiled.map_err(|e| Failure::Command(e.to_string()))? {
                    return Err(Failure::Silent);
                }
            }
            let mut extra_jvm_options = jvm_opts;
            if let Some(port) = debug {
                extra_jvm_options.push(testing::jdwp_option(port));
            }
            match testing::exec_main_with(&tc, v, main.as_deref(), &extra_jvm_options, &args) {
                Ok(0) => Ok(()),
                Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
                Err(e) => Err(Failure::Command(e.to_string())),
            }
        }
        Command::Daemon { action } => match action {
            DaemonAction::Ls => {
                let daemons = crate::daemon::list();
                if cli.json {
                    print_json(&daemons)?;
                } else if daemons.is_empty() {
                    println!("no daemons running");
                } else {
                    for d in daemons {
                        let pid = d.pid.map_or_else(|| "?".to_string(), |p| p.to_string());
                        if d.state != "running" {
                            println!("{}  pid {pid}  {}", d.key, d.state);
                            continue;
                        }
                        let rss = d.worker_rss_kb.map_or_else(|| "?".to_string(), |kb| format!("{}M", kb / 1024));
                        let worker_pid = d.worker_pid.map_or_else(|| "?".to_string(), |p| p.to_string());
                        println!(
                            "{}  pid {pid}  worker {worker_pid} ({rss} of {} heap)  up {}s  idle {}s  {} active  {} requests  {} client(s)  {} workspace(s)",
                            d.key,
                            d.heap.as_deref().unwrap_or("?"),
                            d.uptime_seconds.unwrap_or(0),
                            d.idle_seconds.unwrap_or(0),
                            d.active_requests.unwrap_or(0),
                            d.requests.unwrap_or(0),
                            d.clients.unwrap_or(0),
                            d.workspaces.as_ref().map_or(0, Vec::len)
                        );
                    }
                }
                Ok(())
            }
            DaemonAction::Stop { force } => {
                let (n, failed) = crate::daemon::stop_all(force, |msg| eprintln!("{msg}"));
                if cli.json {
                    print_json(&serde_json::json!({"stopped": n, "failed": failed}))?;
                } else {
                    println!("stopped {n} daemon{}", if n == 1 { "" } else { "s" });
                }
                if failed.is_empty() { Ok(()) } else { Err(Failure::Silent) }
            }
            DaemonAction::Logs { tail } => {
                let Some(log) = crate::daemon::logs().into_iter().next() else {
                    return Err(Failure::Command("no daemon logs".into()));
                };
                let text =
                    std::fs::read_to_string(&log).map_err(|e| Failure::Command(format!("{}: {e}", log.display())))?;
                let lines: Vec<&str> = text.lines().collect();
                let from = tail.map_or(0, |n| lines.len().saturating_sub(n));
                if cli.json {
                    print_json(&serde_json::json!({"log": log, "lines": &lines[from..]}))?;
                    return Ok(());
                }
                eprintln!("==> {} <==", log.display());
                let mut out = std::io::stdout().lock();
                for line in &lines[from..] {
                    writeln!(out, "{line}")?;
                }
                out.flush()?;
                Ok(())
            }
            DaemonAction::Top { interval, once } => {
                if !interval.is_finite() || interval <= 0.0 {
                    return Err(Failure::Usage("--interval must be a positive finite number".into()));
                }
                if cli.json {
                    print_json(&crate::daemon::top::collect_snapshot())?;
                    Ok(())
                } else {
                    crate::daemon::top::run(interval, once).map_err(Failure::Output)
                }
            }
            DaemonAction::Serve { key, classpath, jvm_options } => {
                crate::daemon::serve(crate::daemon::ServeArgs { key, classpath, jvm_options })
                    .map_err(|e| Failure::Command(e.to_string()))
            }
        },
        Command::Bsp { setup: true, force } => {
            let (root, _) = workspace::find_root(&start)?;
            let exe = ide::bsp::invoked_exe().map_err(|e| Failure::Command(e.to_string()))?;
            let s = ide::bsp::setup(&root, &exe, force).map_err(|e| Failure::Command(e.to_string()))?;
            if ide::idea::generated_before(&root) {
                eprintln!(
                    "warning: this workspace also has IntelliJ project files from `scpm idea`; importing it over BSP replaces that setup (open one or the other, and delete `.idea/` before a BSP import)"
                );
            }
            if cli.json {
                print_json(&s)?;
            } else {
                println!("{} {} (runs {} bsp)", if s.written { "Wrote" } else { "Up to date:" }, s.path, exe.display());
            }
            Ok(())
        }
        Command::Bsp { setup: false, .. } => match crate::bsp::serve(start) {
            Ok(0) => Ok(()),
            Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
            Err(e) => Err(Failure::Command(e.to_string())),
        },
        Command::Mcp => {
            crate::mcp::serve(start).map_err(|e| Failure::Command(e.to_string()))?;
            Ok(())
        }
        Command::Why { artifact, system } => {
            let (ws, graph) = load(&start)?;
            let host = crate::system::host().system.clone();
            if let Some(s) = &system {
                check_system_name(s)?;
            }
            let target = system.unwrap_or_else(|| host.clone());
            // Query-only install: re-locks if stale, restores no JARs (graph needs POMs only,
            // so `why --system S` works offline without cached JARs).
            let (lock, summary, outside_note) = install::ensure_without_restore(&ws, &graph, false, Some(&target))?;
            report_ensure(&summary);
            let install_notices = summary.notices;
            let selected: Vec<String> =
                filter::select(&ws, &graph, &cli.filter, &invocation_dir(&start)?)?.into_iter().collect();
            let mut report = crate::why::why(&ws, &graph, &lock, &artifact, &selected, &target)?;
            report.notices.extend(outside_note);
            if cli.json {
                // The install before `why` may have taken the notice (printed on stderr); keep it here too.
                report.notices.splice(0..0, install_notices);
                report.warnings.splice(0..0, ws.warnings);
                print_json(&report)?;
            } else {
                // `report.warnings` were printed by `ensure_installed` already.
                for n in &report.notices {
                    eprintln!("note: {n}");
                }
                let mut out = io::stdout().lock();
                if report.paths.is_empty() && report.unexplained.is_empty() && report.truncated.is_empty() {
                    writeln!(out, "`{artifact}` is not on any selected classpath")?;
                }
                for p in &report.paths {
                    writeln!(out, "{}", crate::why::format_path(p))?;
                }
                for t in &report.truncated {
                    writeln!(out, "{}", crate::why::format_truncated(t))?;
                }
                for u in &report.unexplained {
                    writeln!(
                        out,
                        "{}: {} is on the classpath, but coursier reported no dependency chain to it",
                        u.variant,
                        u.artifacts.join(", ")
                    )?;
                }
                out.flush()?;
            }
            Ok(())
        }
        Command::Classpath { target, kind, frozen, system } => {
            if let Some(s) = &system {
                check_system_name(s)?;
            }
            let (ws, graph) = load(&start)?;
            let cwd = invocation_dir(&start)?;
            let mut selected = filter::select(&ws, &graph, std::slice::from_ref(&target), &cwd)?;
            // The global `-F` selectors narrow what the target may name.
            if !cli.filter.is_empty() {
                let allowed = filter::select(&ws, &graph, &cli.filter, &cwd)?;
                selected.retain(|id| allowed.contains(id));
                if selected.is_empty() {
                    return Err(Failure::Usage(format!("`{target}` is excluded by --filter")));
                }
            }
            let [id] = selected.iter().collect::<Vec<_>>()[..] else {
                return Err(Failure::Usage(format!(
                    "`{target}` matches {} variants; name one: {}",
                    selected.len(),
                    selected.iter().cloned().collect::<Vec<_>>().join(", ")
                )));
            };
            let lock = match &system {
                Some(s) => {
                    let (lock, summary) = install::ensure_for(&ws, &graph, frozen, Some(s))?;
                    report_ensure(&summary);
                    lock
                }
                None => ensure_installed(&ws, &graph, frozen)?.0,
            };
            let files = install::classpath_files(&ws, &lock, id, kind)?;
            if cli.json {
                print_json(&files)?;
            } else {
                let sep = if cfg!(windows) { ";" } else { ":" };
                let mut out = io::stdout().lock();
                writeln!(out, "{}", files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(sep))?;
                out.flush()?;
            }
            Ok(())
        }
        Command::Graph { format } => {
            let (ws, graph) = load(&start)?;
            let selected = filter::select(&ws, &graph, &cli.filter, &invocation_dir(&start)?)?;
            let order: Vec<&String> = graph.order.iter().filter(|id| selected.contains(*id)).collect();
            let edges: Vec<_> =
                graph.edges.iter().filter(|e| selected.contains(&e.from) && selected.contains(&e.to)).collect();
            let format = if cli.json { GraphFormat::Json } else { format };
            let mut out = io::stdout().lock();
            match format {
                GraphFormat::Json => print_json(&serde_json::json!({"order": order, "edges": edges}))?,
                GraphFormat::Text => {
                    for id in order {
                        let deps: Vec<String> = graph
                            .dependencies_of(id)
                            .filter(|e| selected.contains(&e.to))
                            .map(|e| match e.scope {
                                workspace::Scope::Compile => e.to.clone(),
                                scope => format!(
                                    "{} ({})",
                                    e.to,
                                    serde_json::to_value(scope).expect("scope").as_str().unwrap_or("")
                                ),
                            })
                            .collect();
                        if deps.is_empty() {
                            writeln!(out, "{id}")?;
                        } else {
                            writeln!(out, "{id} → {}", deps.join(", "))?;
                        }
                    }
                }
                GraphFormat::Dot => {
                    writeln!(out, "digraph scpm {{")?;
                    for id in order {
                        writeln!(out, "  \"{id}\";")?;
                    }
                    for e in edges {
                        let style = if e.scope == workspace::Scope::Test { " [style=dashed]" } else { "" };
                        writeln!(out, "  \"{}\" -> \"{}\"{style};", e.from, e.to)?;
                    }
                    writeln!(out, "}}")?;
                }
            }
            out.flush()?;
            Ok(())
        }
        Command::Doctor => {
            let report = crate::doctor::run(&start);
            if cli.json {
                print_json(&report)?;
            } else {
                let mut out = io::stdout().lock();
                out.write_all(crate::doctor::render(&report).as_bytes())?;
                out.flush()?;
            }
            if report.ok { Ok(()) } else { Err(Failure::Silent) }
        }
    }
}

/// How long a variant's test JVM may run by default (`scpm test --timeout`, `scpm ci`).
const TEST_TIMEOUT_SECS: u64 = 1800;

fn test_timeout(explicit: Option<u64>, debug: bool) -> Option<std::time::Duration> {
    match explicit {
        Some(0) => None,
        Some(secs) => Some(std::time::Duration::from_secs(secs)),
        None if debug => None,
        None => Some(std::time::Duration::from_secs(TEST_TIMEOUT_SECS)),
    }
}

struct IdeLaunchArgs {
    namespace: String,
    main: Option<String>,
    suites: Vec<String>,
    tests: Vec<String>,
    timeout: Option<u64>,
    jvm_opts: Vec<String>,
    debug: Option<u16>,
    print_command: bool,
    frozen: bool,
    args: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaunchCommandJson {
    ok: bool,
    namespace: String,
    kind: &'static str,
    cwd: PathBuf,
    program: PathBuf,
    args: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_stdin_open: Option<bool>,
}

fn run_ide_launch(start: &std::path::Path, filter: &[String], json: bool, args: IdeLaunchArgs) -> Result<(), Failure> {
    let (variant_id, is_test) = match args.namespace.strip_suffix(":test") {
        Some(v) => (v, true),
        None => (args.namespace.as_str(), false),
    };
    if !is_test && (!args.suites.is_empty() || !args.tests.is_empty() || args.timeout.is_some()) {
        return Err(Failure::Usage("--suite, --test, and --timeout apply only to `:test` namespaces".into()));
    }
    if is_test && (args.main.is_some() || !args.args.is_empty()) {
        return Err(Failure::Usage("--main and program arguments apply only to main namespaces".into()));
    }
    if !is_test && json && !args.print_command {
        return Err(Failure::Usage(
            "`scpm ide launch` with `--json` on a main namespace requires `--print-command`".into(),
        ));
    }
    let (ws, graph) = load(start)?;
    if let Some(warning) = check_toolchain_jdk(&ws, args.frozen || in_ci())? {
        eprintln!("warning: {warning}");
    }
    let cwd = invocation_dir(start)?;
    let mut selected = filter::select(&ws, &graph, &[variant_id.to_string()], &cwd)?;
    if !filter.is_empty() {
        let allowed = filter::select(&ws, &graph, filter, &cwd)?;
        selected.retain(|id| allowed.contains(id));
        if selected.is_empty() {
            return Err(Failure::Usage(format!("`{}` is excluded by --filter", args.namespace)));
        }
    }
    let [id] = selected.iter().collect::<Vec<_>>()[..] else {
        return Err(Failure::Usage(format!(
            "`{}` matches {} variants; name a single variant id",
            args.namespace,
            selected.len()
        )));
    };
    let (lock, _) = ensure_installed(&ws, &graph, args.frozen)?;
    let mut extra_jvm_options = args.jvm_opts;
    if let Some(port) = args.debug {
        extra_jvm_options.push(testing::jdwp_option(port));
    }

    if !is_test {
        let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
        let v = ws.variant(id).expect("selected ids exist");
        {
            let _guard = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
            let reporter = std::sync::Arc::new(Reporter::new(Mode::Text, &ws.root, &run_id()));
            let handle = compile::WorkerHandle::new(&tc, reporter);
            let target: std::collections::BTreeSet<String> = [v.id.clone()].into();
            let compiled =
                compile::compile(&tc, &graph, &target, compile::Scope { tests: false, runtime: true }, &handle);
            handle.shutdown();
            if !compiled.map_err(|e| Failure::Command(e.to_string()))? {
                return Err(Failure::Silent);
            }
        }
        if args.print_command {
            let main = args.main.as_deref().or(v.main_class.as_deref()).ok_or_else(|| {
                Failure::Command(format!("{} has no `mainClass`; set it in scpm.yaml or pass --main", v.module))
            })?;
            let cmd = testing::main_command(&tc, v, main, &extra_jvm_options, &args.args)
                .map_err(|e| Failure::Command(e.to_string()))?;
            let launch_cwd = std::env::current_dir().map_err(|e| Failure::Command(e.to_string()))?;
            let program = PathBuf::from(cmd.get_program());
            let cmd_args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            return print_launch_command(json, &args.namespace, "main", &launch_cwd, &program, &cmd_args, &v.env, None);
        }
        return match testing::exec_main_with(&tc, v, args.main.as_deref(), &extra_jvm_options, &args.args) {
            Ok(0) => Ok(()),
            Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
            Err(e) => Err(Failure::Command(e.to_string())),
        };
    }

    if args.print_command {
        let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
        let v = ws.variant(id).expect("selected ids exist");
        let target: std::collections::BTreeSet<String> = [v.id.clone()].into();
        let variants = testing::with_tests(&tc, &target).map_err(|e| Failure::Command(e.to_string()))?;
        let runner_cp = if variants.is_empty() {
            Vec::new()
        } else {
            testing::runner_classpath(&tc).map_err(|e| Failure::Command(e.to_string()))?
        };
        {
            let _guard = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
            let reporter = std::sync::Arc::new(Reporter::new(Mode::Text, &ws.root, &run_id()));
            let handle = compile::WorkerHandle::new(&tc, reporter);
            let compiled =
                compile::compile(&tc, &graph, &target, compile::Scope { tests: true, runtime: true }, &handle);
            handle.shutdown();
            if !compiled.map_err(|e| Failure::Command(e.to_string()))? {
                return Err(Failure::Silent);
            }
        }
        if variants.is_empty() {
            return Err(Failure::Command(format!("{} has no test sources", args.namespace)));
        }
        let mut classpath = runner_cp;
        classpath.extend(testing::runtime_classpath(&tc, v, true).map_err(|e| Failure::Command(e.to_string()))?);
        let java = crate::worker::java().map_err(|e| Failure::Command(e.to_string()))?;
        let joined = std::env::join_paths(&classpath).map_err(|e| Failure::Command(e.to_string()))?;
        let mut cmd_args = v.jvm_options.clone();
        cmd_args.extend(extra_jvm_options);
        cmd_args.push("-cp".into());
        cmd_args.push(joined.to_string_lossy().into_owned());
        cmd_args.push("scpm.testrunner.Main".into());
        let module_dir = ws.module(&v.module).map(|m| ws.root.join(&m.dir)).unwrap_or_else(|| ws.root.clone());
        let params = crate::rpc::test_runner::RunParams {
            target: v.id.clone(),
            test_classes_dirs: vec![testing::test_classes_dir(&ws.root, &v.id)],
            frameworks: Vec::new(),
            filters: args.suites,
            test_names: args.tests,
        };
        let req_line = serde_json::to_string(&serde_json::json!({
            "id": 1,
            "method": "run",
            "params": params,
        }))
        .map_err(|e| Failure::Command(e.to_string()))?;
        return print_launch_command(
            json,
            &args.namespace,
            "test",
            &module_dir,
            &java.path,
            &cmd_args,
            &v.env,
            Some(&req_line),
        );
    }

    let ws_lock = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
    let started = std::time::Instant::now();
    let reporter = std::sync::Arc::new(Reporter::new(Mode::detect(json), &ws.root, &run_id()));
    reporter.emit(Event::RunStart { run: run_id(), command: "ide launch".into() });
    let opts = testing::TestOptions {
        filters: args.suites,
        test_names: args.tests,
        timeout: test_timeout(args.timeout, args.debug.is_some()),
        report_name: None,
        extra_jvm_options,
        debug: args.debug.is_some(),
    };
    let (ok, error) = compile_and_test(&ws, &graph, &lock, &selected, &opts, &reporter, Some(ws_lock));
    reporter.finish("ide launch", ok, started.elapsed().as_millis() as u64, error.as_ref());
    if ok { Ok(()) } else { Err(Failure::Silent) }
}

#[allow(clippy::too_many_arguments)]
fn print_launch_command(
    json: bool,
    namespace: &str,
    kind: &'static str,
    cwd: &std::path::Path,
    program: &std::path::Path,
    cmd_args: &[String],
    env: &indexmap::IndexMap<String, String>,
    stdin: Option<&str>,
) -> Result<(), Failure> {
    let env: std::collections::BTreeMap<String, String> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    if json {
        print_json(&LaunchCommandJson {
            ok: true,
            namespace: namespace.to_string(),
            kind,
            cwd: cwd.to_path_buf(),
            program: program.to_path_buf(),
            args: cmd_args.to_vec(),
            env,
            stdin: stdin.map(|line| format!("{line}\n")),
            keep_stdin_open: stdin.map(|_| true),
        })?;
        return Ok(());
    }
    let mut parts: Vec<String> = Vec::new();
    if !env.is_empty() {
        parts.push("env".into());
        for (k, v) in &env {
            parts.push(shell_word(&format!("{k}={v}")));
        }
    }
    parts.push(shell_word(&program.display().to_string()));
    parts.extend(cmd_args.iter().map(|a| shell_word(a)));
    let cmd_str = parts.join(" ");
    let cwd_word = shell_word(&cwd.display().to_string());
    let rendered = match stdin {
        None => format!("(cd {cwd_word} && {cmd_str})"),
        Some(req_line) => {
            let req_word = shell_word(req_line);
            let inner = format!(
                "cd {cwd_word} || exit $?; d=$(mktemp -d) || exit $?; f=\"$d/in\"; mkfifo \"$f\" || exit $?; \
                 p=; trap '[ -n \"${{p:-}}\" ] && kill \"$p\" 2>/dev/null; rm -rf \"$d\"' EXIT INT TERM; \
                 {{ printf '%s\\n' {req_word}; exec sleep 86400; }} >\"$f\" & p=$!; \
                 {cmd_str} <\"$f\"; s=$?; [ -n \"${{p:-}}\" ] && kill \"$p\" 2>/dev/null; wait \"$p\" 2>/dev/null; rm -rf \"$d\"; exit \"$s\""
            );
            format!("sh -c {}", shell_word(&inner))
        }
    };
    let mut out = io::stdout().lock();
    writeln!(out, "{rendered}")?;
    out.flush()?;
    Ok(())
}

/// `scpm test` and `scpm ci` after the install: compiles `selected` with test sources (and the
/// runtime classpath), then runs the tests of those that have any (JUnit reports included).
/// Returns whether everything passed, and an error for the summary that isn't a task result.
fn compile_and_test(
    ws: &Workspace,
    graph: &Graph,
    lock: &Lockfile,
    selected: &std::collections::BTreeSet<String>,
    opts: &testing::TestOptions,
    reporter: &std::sync::Arc<Reporter>,
    ws_lock: Option<std::fs::File>,
) -> (bool, Option<RunError>) {
    let filtered = !opts.filters.is_empty() || !opts.test_names.is_empty();
    // Clear every selected variant's report first, including ones that no longer have tests,
    // so no failure after this point (a missing JDK included) leaves the last run's reports.
    testing::clear_reports_of(&ws.root, selected.iter().map(String::as_str));
    let result = compile::Toolchain::new(ws, lock).and_then(|tc| {
        let variants = testing::with_tests(&tc, selected)?;
        // Check the runner before compiling anything.
        let runner_cp = if variants.is_empty() { Vec::new() } else { testing::runner_classpath(&tc)? };
        let handle = compile::WorkerHandle::new(&tc, reporter.clone());
        let compiled = compile::compile(&tc, graph, selected, compile::Scope { tests: true, runtime: true }, &handle);
        // The compile worker isn't needed while tests run.
        handle.shutdown();
        if !compiled? {
            return Ok(Ok(false));
        }
        // Release the workspace build lock before spawning suspended debug test JVMs so other
        // commands in this workspace are not blocked while waiting for a debugger.
        if opts.debug {
            drop(ws_lock);
        }
        if variants.is_empty() {
            if filtered {
                return Ok(Err("no tests matched --suite / --test".to_string()));
            }
            eprintln!("no test sources in the selected modules");
            return Ok(Ok(true));
        }
        let ok = testing::run_tests(&tc, &variants, &runner_cp, opts, reporter, &testing::CancelToken::new());
        if filtered && reporter.tests_run() == 0 {
            return Ok(Err("no tests matched --suite / --test".to_string()));
        }
        Ok(Ok(ok))
    });
    match result {
        Ok(Ok(ok)) => (ok, None),
        Ok(Err(message)) => (false, Some(RunError::new(message))),
        Err(e) => (false, Some(run_error_from_compile(&e))),
    }
}

fn ci_repo_prefix(dir: Option<&std::path::Path>) -> String {
    let Ok(cwd) = std::env::current_dir() else { return String::new() };
    let start = match dir {
        Some(d) => cwd.join(d),
        None => cwd,
    };
    let root = workspace::find_root(&start).map(|(r, _)| r).unwrap_or_else(|_| start.canonicalize().unwrap_or(start));
    crate::report::repo_prefix(&root)
}

fn install_error_is_lockfile(e: &install::InstallError) -> bool {
    match e {
        install::InstallError::Stale(_) | install::InstallError::CorruptLock(_) | install::InstallError::Lock(_) => {
            true
        }
        install::InstallError::Systems(msg) | install::InstallError::Resolve(msg) => {
            msg.starts_with(crate::lockfile::LOCK_FILE)
        }
        install::InstallError::WithNotice { error, .. } => install_error_is_lockfile(error),
        _ => false,
    }
}

fn run_error_from_install(e: &install::InstallError) -> RunError {
    let err = RunError::new(e.to_string());
    if install_error_is_lockfile(e) { err.in_file(crate::lockfile::LOCK_FILE) } else { err }
}

fn run_error_from_compile(e: &compile::CompileError) -> RunError {
    match e {
        compile::CompileError::Install(ie) => run_error_from_install(ie),
        other => RunError::new(other.to_string()),
    }
}

#[derive(Serialize)]
struct LsRow {
    id: String,
    module: String,
    dir: String,
}

/// The canonical directory scpm runs in; path selectors are relative to it.
fn invocation_dir(start: &std::path::Path) -> Result<PathBuf, Failure> {
    start.canonicalize().map_err(|e| Failure::Usage(format!("cannot access {}: {e}", start.display())))
}

fn load(start: &std::path::Path) -> Result<(Workspace, Graph), Failure> {
    let (ws, graph) = load_quiet(start)?;
    for w in &ws.warnings {
        eprintln!("warning: {w}");
    }
    Ok((ws, graph))
}

fn load_quiet(start: &std::path::Path) -> Result<(Workspace, Graph), Failure> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    Ok((ws, graph))
}

/// Install-before-run (design §5.4): re-lock and fetch as needed (frozen in CI), then read the
/// lock. Outside frozen mode, IDE files scpm maintains are refreshed too: config edits that
/// don't re-lock (scalacOptions, sources, `ide.primary`, …) reach them as well. The refresh
/// uses cached sources jars only (no `cs`), and returns at once when there are no IDE files.
/// Warnings and notices are printed on stderr; the notices are returned too, for `--json` reports.
fn ensure_installed(ws: &Workspace, graph: &Graph, frozen: bool) -> Result<(Lockfile, Vec<String>), Failure> {
    let (lock, summary) = install::ensure(ws, graph, frozen)?;
    report_ensure(&summary);
    if !frozen && !in_ci() {
        report_refresh(&ide::refresh(ws, &lock));
    }
    Ok((lock, summary.notices))
}

/// Install-before-run without the IDE refresh (for the commands that generate IDE files).
fn install_quietly(ws: &Workspace, graph: &Graph, frozen: bool) -> Result<Lockfile, Failure> {
    let (lock, summary) = install::ensure(ws, graph, frozen)?;
    report_ensure(&summary);
    Ok(lock)
}

/// A `--system` value must name a system scpm knows.
fn check_system_name(system: &str) -> Result<(), Failure> {
    match crate::system::known(system) {
        Some(_) => Ok(()),
        None => {
            Err(Failure::Usage(format!("unknown system `{system}`; known systems: {}", crate::system::known_names())))
        }
    }
}

fn check_toolchain_jdk(ws: &Workspace, strict: bool) -> Result<Option<String>, Failure> {
    let check = crate::system::check_toolchain_jdk(ws.config.toolchain.jdk.as_deref());
    match check.message(ws.settings_file()) {
        Some(msg) if strict => Err(Failure::Command(msg)),
        other => Ok(other),
    }
}

fn report_ensure(summary: &InstallSummary) {
    for w in &summary.warnings {
        eprintln!("warning: {w}");
    }
    for n in &summary.notices {
        eprintln!("note: {n}");
    }
    if !summary.relocked.is_empty() || summary.fetch.downloaded > 0 {
        eprintln!("installed: {} re-locked, {} downloaded", summary.relocked.len(), summary.fetch.downloaded);
    }
}

/// IDE files regenerated after an install go to stderr, so stdout keeps its own format.
fn report_refresh(r: &ide::Refreshed) {
    for w in &r.warnings {
        eprintln!("warning: {w}");
    }
    if !r.written.is_empty() {
        eprintln!("updated {}", r.written.join(", "));
    }
}

/// A sortable, unique id for a run: `<unix millis>-<pid>`.
fn run_id() -> String {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        format!("{millis}-{}", std::process::id())
    })
    .clone()
}

/// CI mode (implied `--frozen`) is `CI=true` (any case: AppVeyor sets `True`).
fn in_ci() -> bool {
    install::in_ci()
}

fn print_install_summary(s: &InstallSummary) -> io::Result<()> {
    for w in &s.warnings {
        eprintln!("warning: {w}");
    }
    for n in s.notes.iter().chain(&s.notices) {
        eprintln!("note: {n}");
    }
    let mut out = io::stdout().lock();
    let removed = if s.removed.is_empty() { String::new() } else { format!("removed {}", s.removed.join(", ")) };
    if !s.relocked.is_empty() || !s.boot_relocked.is_empty() {
        let mut what = Vec::new();
        if !s.relocked.is_empty() {
            what.push(format!("{} variant{}", s.relocked.len(), if s.relocked.len() == 1 { "" } else { "s" }));
        }
        if !s.boot_relocked.is_empty() {
            what.push(format!(
                "{} boot entr{}",
                s.boot_relocked.len(),
                if s.boot_relocked.len() == 1 { "y" } else { "ies" }
            ));
        }
        writeln!(
            out,
            "Resolved {} in {:.1}s{}{}",
            what.join(" and "),
            s.resolve_ms as f64 / 1000.0,
            if removed.is_empty() { String::new() } else { format!("; {removed}") },
            if s.lockfile_written { "; wrote scpm-lock.yaml" } else { "" }
        )?;
    } else if s.lockfile_written {
        if removed.is_empty() {
            writeln!(out, "Lockfile updated")?;
        } else {
            writeln!(out, "Lockfile updated ({removed})")?;
        }
    } else {
        writeln!(out, "Lockfile up to date ({} variants)", s.up_to_date)?;
    }
    if s.fetch.verified > 0 {
        writeln!(out, "Verified {} cached artifacts; {} re-downloaded", s.fetch.verified, s.fetch.repaired)?;
    }
    if s.fetch.downloaded > 0 {
        writeln!(
            out,
            "Downloaded {} artifact{} ({:.1} MB) in {:.1}s; {} already cached",
            s.fetch.downloaded,
            if s.fetch.downloaded == 1 { "" } else { "s" },
            s.fetch.bytes as f64 / 1_000_000.0,
            s.fetch_ms as f64 / 1000.0,
            s.fetch.present
        )?;
    } else {
        writeln!(out, "All {} artifacts cached", s.fetch.present)?;
    }
    out.flush()
}

/// What `scpm init` wrote, and what to run next (with `-C` when the root isn't the current
/// directory).
fn print_init(report: &crate::init::InitReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    let what = match report.kind {
        "single-module" => format!("Created project `{}`", report.module),
        "workspace" => format!("Created a workspace with module `{}`", report.module),
        _ => format!("Added module `{}` ({})", report.module, report.variants.join(", ")),
    };
    writeln!(out, "{what} in {}", report.root.display())?;
    for f in &report.created {
        writeln!(out, "  + {f}")?;
    }
    for f in &report.updated {
        writeln!(out, "  ~ {f}")?;
    }
    let c = dir_flag(&report.root);
    if report.kind == "single-module" {
        writeln!(out, "\nNext:\n  scpm {c}run      compile and run it\n  scpm {c}test")?;
    } else if report.kind == "workspace" {
        writeln!(out, "\nNext:\n  scpm {c}run {}      compile and run it\n  scpm {c}test", report.module)?;
    } else {
        writeln!(out, "\nNext: depend on it with `{}: workspace:*`, then `scpm {c}compile`", report.module)?;
    }
    Ok(())
}

/// `-C <root> ` for a suggested command, or nothing when the user is in `root` already. The
/// process's own directory, not `-C`'s: the suggested commands run from where the user is.
fn dir_flag(root: &std::path::Path) -> String {
    let here = std::env::current_dir().and_then(|d| d.canonicalize()).is_ok_and(|d| d == root);
    if here { String::new() } else { format!("-C {} ", shell_word(&root.display().to_string())) }
}

/// `s` as one shell word: as it is when plain, else single-quoted.
fn shell_word(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if s.chars().all(plain) && !s.is_empty() { s.to_string() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

fn print_convert(report: &crate::convert::ConvertReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Converted {} into a workspace; module `{}` is now in {}",
        report.root.display(),
        report.module,
        report.module_dir
    )?;
    for m in &report.moved {
        writeln!(out, "  > {} -> {}", m.from, m.to)?;
    }
    for f in &report.created {
        writeln!(out, "  + {f}")?;
    }
    for f in &report.removed {
        writeln!(out, "  - {f}")?;
    }
    if !report.workspace_keys.is_empty() {
        writeln!(out, "Moved to {}: {}", crate::config::WORKSPACE_FILE, report.workspace_keys.join(", "))?;
    }
    let c = dir_flag(&report.root);
    let scala = report.new_module_scala.as_ref().map(|v| format!(" --scala {v}")).unwrap_or_default();
    writeln!(out, "\nIts tests now run with {} as the working directory.", report.module_dir)?;
    match report.modules_pattern.strip_suffix("/*") {
        Some(parent) => writeln!(out, "Next: add a module with `scpm {c}init {}/<name>{scala}`", shell_word(parent))?,
        None => writeln!(
            out,
            "Next: to add modules, widen `modules:` in {} (it lists only {}), then run `scpm {c}init <dir>{scala}`",
            crate::config::WORKSPACE_FILE,
            report.module_dir
        )?,
    }
    Ok(())
}

fn reject_filter(filter: &[String], command: &str) -> Result<(), Failure> {
    if filter.is_empty() {
        Ok(())
    } else {
        Err(Failure::Usage(format!("`--filter` (`-F`) is not supported by `scpm {command}`")))
    }
}

fn print_import(report: &crate::import::ImportReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning [{}]: {}", w.scope, w.message);
        if let Some(help) = &w.help {
            eprintln!("  help: {help}");
        }
    }
    let mut out = io::stdout().lock();
    let sbt_note = if report.sbt_version.is_empty() { String::new() } else { format!(" (sbt {})", report.sbt_version) };
    let prefix = if report.dry_run { "Dry run: would import" } else { "Imported" };
    writeln!(
        out,
        "{prefix} {} sbt build with {} module{}{} in {}",
        report.kind,
        report.modules.len(),
        if report.modules.len() == 1 { "" } else { "s" },
        sbt_note,
        report.root.display()
    )?;
    for m in &report.modules {
        writeln!(out, "  * {} ({}) [{}]", m.name, m.dir, m.variants.join(", "))?;
    }
    if !report.skipped_aggregates.is_empty() {
        writeln!(out, "Skipped empty aggregate projects: {}", report.skipped_aggregates.join(", "))?;
    }
    for f in &report.created {
        writeln!(out, "  + {f}")?;
    }
    for f in &report.updated {
        writeln!(out, "  ~ {f}")?;
    }
    let non_builtin_plugins: Vec<_> =
        report.plugin_mappings.iter().filter(|p| !crate::import::plugins::is_builtin_sbt_plugin(&p.plugin)).collect();
    if !non_builtin_plugins.is_empty() {
        writeln!(out, "\nPlugin mappings:")?;
        for p in non_builtin_plugins {
            writeln!(out, "  - {} ({:?}): {}", p.display_name, p.kind, p.summary)?;
        }
    }
    if !report.dry_run {
        let c = dir_flag(&report.root);
        writeln!(out, "\nNext:\n  scpm {c}install\n  scpm {c}compile\n  scpm {c}test")?;
    }
    out.flush()
}

fn print_json<T: Serialize + ?Sized>(value: &T) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    out.flush()
}
