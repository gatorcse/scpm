//! `scpm compile`: schedule `#compile` and `#test-compile` tasks in dependency order, skip
//! unchanged ones without a JVM, and compile the rest on the worker (design §3.2, §6).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cache;
use crate::fetch;
use crate::graph::Graph;
use crate::helpers::Helper;
use crate::install::{self, ClasspathKind, InstallError};
use crate::lockfile::{ClasspathEntry, Lockfile};
use crate::report::{Diagnostic, Event, Position, Range, Reporter, Severity, TaskStatus};
use crate::rpc::compile::{
    Action, CompileEvent, CompileParams, CompileResult, CompileStatus, Pos, Range as RpcRange, UpstreamAnalysis,
};
use crate::worker::{self, Worker, WorkerError};
use crate::workspace::Workspace;

#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
    #[error("{0}")]
    Setup(String),
}

/// Paths for a variant's main outputs.
pub fn classes_dir(root: &Path, id: &str) -> PathBuf {
    root.join(".scpm/out").join(id).join("classes")
}

/// Holds `.scpm/out/.lock` for the duration of a build so two scpm commands in one workspace
/// don't compile into the same directories at once.
pub fn workspace_lock(root: &Path) -> Result<File, CompileError> {
    let never = AtomicBool::new(false);
    Ok(workspace_lock_unless(root, &never)?.expect("never cancelled"))
}

/// [`workspace_lock`] that gives up (returning `None`) once `cancelled` is set.
pub fn workspace_lock_unless(root: &Path, cancelled: &AtomicBool) -> Result<Option<File>, CompileError> {
    let dir = root.join(".scpm/out");
    fs::create_dir_all(&dir).map_err(|e| CompileError::Setup(format!("{}: {e}", dir.display())))?;
    let path = dir.join(".lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
    let mut warned = false;
    loop {
        match fetch::try_lock(&file) {
            Ok(true) => return Ok(Some(file)),
            Ok(false) if cancelled.load(Ordering::SeqCst) => return Ok(None),
            Ok(false) => {
                if !warned {
                    eprintln!("waiting for another scpm command in this workspace to finish…");
                    warned = true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(CompileError::Setup(format!("{}: {e}", path.display()))),
        }
    }
}

pub struct Toolchain<'a> {
    pub ws: &'a Workspace,
    pub lock: &'a Lockfile,
    files: HashMap<String, PathBuf>,
}

impl<'a> Toolchain<'a> {
    pub fn new(ws: &'a Workspace, lock: &'a Lockfile) -> Result<Toolchain<'a>, CompileError> {
        Self::with_cache(ws, lock, &cache::cache_dir())
    }

    pub fn with_cache(ws: &'a Workspace, lock: &'a Lockfile, cache: &Path) -> Result<Toolchain<'a>, CompileError> {
        // The same repositories, mirrors and credentials as the install that just ran (design
        // §5.9); its warnings were printed there, so they aren't repeated here.
        let (repos, _) = install::repositories(ws)?;
        let creds = crate::credentials::CoursierCredentials::load();
        let files = install::fetch_items(lock, &repos, &creds, cache, &mut Vec::new())?
            .into_iter()
            .map(|i| (i.key, i.dest))
            .collect();
        Ok(Toolchain { ws, lock, files })
    }

    pub fn file(&self, key: &str) -> PathBuf {
        self.files[key].clone()
    }

    pub fn boot(&self, name: &str) -> Result<Vec<PathBuf>, CompileError> {
        let keys = self.lock.boot.get(name).ok_or_else(|| {
            CompileError::Setup(format!("the lockfile has no `{name}` boot entry; run `scpm install`"))
        })?;
        Ok(keys
            .common()
            .into_iter()
            .filter_map(|e| match e {
                ClasspathEntry::Artifact(k) => Some(self.file(k)),
                ClasspathEntry::Module { .. } => None,
            })
            .collect())
    }

    /// Classpath files of a variant, with upstream modules as their classes directories.
    pub fn classpath(&self, id: &str, kind: ClasspathKind) -> Result<Vec<(Option<String>, PathBuf)>, CompileError> {
        let vlock = self.lock.variants.get(id).ok_or_else(|| InstallError::Stale(vec![id.to_string()]))?;
        Ok(kind
            .entries(vlock)
            .into_iter()
            .map(|e| match e {
                ClasspathEntry::Module { module } => (None, classes_dir(&self.ws.root, module)),
                ClasspathEntry::Artifact(key) => (Some(key.clone()), self.file(key)),
            })
            .collect())
    }

    /// Classpath for the compile worker process itself.
    pub fn worker_classpath(&self) -> Result<Vec<PathBuf>, CompileError> {
        let mut cp = vec![worker::helper_jar(Helper::CompileWorker)?];
        cp.extend(self.boot(&install::worker_boot())?);
        Ok(cp)
    }
}

/// The compiler options scpm passes for a variant (shared with the IDE generators).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompilerOptions {
    /// The variant's `scalacOptions`, its release target and `-Xplugin:<jar>` per plugin.
    pub scalac: Vec<String>,
    pub javac: Vec<String>,
    /// The Java release target: `release`, else the project JDK's major version (design §6.3).
    pub release: Option<String>,
    /// Compiler plugin jars (also in `scalac` as `-Xplugin:`), not counting SemanticDB's.
    pub plugins: Vec<PathBuf>,
    /// The SemanticDB options at the end of `scalac` (`ide.semanticdb`), so IDE generators
    /// whose own compiler shouldn't write SemanticDB can leave them out.
    pub semanticdb: Vec<String>,
}

/// The scalac and javac options a variant's main (or, with `test`, test) sources compile with:
/// its own, the release target, its locked compiler plugins, and SemanticDB output into the
/// classes directory when the workspace sets `ide.semanticdb`.
pub fn compiler_options(
    tc: &Toolchain,
    v: &crate::workspace::Variant,
    test: bool,
) -> Result<CompilerOptions, CompileError> {
    let ws = tc.ws;
    let vlock = tc.lock.variants.get(&v.id).ok_or_else(|| InstallError::Stale(vec![v.id.clone()]))?;
    // Relative `-Xplugin:` paths resolve against the workspace root (daemon and foreground alike).
    let mut scalac = absolute_plugins(&ws.root, &v.scalac_options);
    let plugins: Vec<PathBuf> = vlock
        .compiler_plugins
        .common()
        .into_iter()
        .filter_map(|e| match e {
            ClasspathEntry::Artifact(k) => Some(tc.file(k)),
            ClasspathEntry::Module { .. } => None,
        })
        .collect();
    for jar in &plugins {
        scalac.push(format!("-Xplugin:{}", jar.display()));
    }
    let mut javac = v.javac_options.clone();
    let release = v.release.clone().or_else(|| ws.config.toolchain.jdk.as_deref().and_then(install::jdk_major));
    if let Some(release) = &release {
        javac.extend(["--release".to_string(), release.clone()]);
        if let Some(s) = &v.scala {
            if s.binary == "3" {
                scalac.extend(["-java-output-version".to_string(), release.clone()]);
            } else {
                scalac.push(format!("-release:{release}"));
            }
        }
    }
    let semanticdb = match &v.scala {
        Some(s) if install::semanticdb_enabled(ws) => {
            let out =
                if test { crate::testing::test_classes_dir(&ws.root, &v.id) } else { classes_dir(&ws.root, &v.id) };
            semanticdb_options(tc, &s.full, &ws.root, &out)?
        }
        _ => Vec::new(),
    };
    scalac.extend(semanticdb.iter().cloned());
    Ok(CompilerOptions { scalac, javac, release, plugins, semanticdb })
}

/// SemanticDB output for one Scala version: files go to `<out>/META-INF/semanticdb/`, named by
/// their path relative to the workspace root (the layout Metals reads; the target root is set
/// explicitly because the compiler runs in the daemon's directory).
fn semanticdb_options(tc: &Toolchain, scala: &str, root: &Path, out: &Path) -> Result<Vec<String>, CompileError> {
    let (root, out) = (root.display().to_string(), out.display().to_string());
    if crate::coord::scala_binary_version(scala) == "3" {
        return Ok(vec!["-Xsemanticdb".into(), "-sourceroot".into(), root, "-semanticdb-target".into(), out]);
    }
    let boot = install::semanticdb_boot(scala)
        .ok_or_else(|| CompileError::Setup(format!("no SemanticDB plugin is published for Scala {scala}")))?;
    let plugin = tc.boot(&boot)?;
    let jar = plugin.first().ok_or_else(|| CompileError::Setup(format!("no SemanticDB plugin for Scala {scala}")))?;
    Ok(vec![
        format!("-Xplugin:{}", jar.display()),
        "-Yrangepos".into(),
        format!("-P:semanticdb:sourceroot:{root}"),
        format!("-P:semanticdb:targetroot:{out}"),
        "-P:semanticdb:failures:warning".into(),
    ])
}

fn is_scala_library(key: &str) -> bool {
    key.starts_with("org.scala-lang:scala-library:") || key.starts_with("org.scala-lang:scala3-library_3:")
}

/// Source files under the variant's source directories, sorted. A source directory that
/// doesn't exist contributes nothing; any other error reading one fails the scan, so an
/// unreadable directory is never mistaken for an empty one.
pub fn source_files(root: &Path, dirs: &[PathBuf]) -> Result<Vec<PathBuf>, CompileError> {
    let mut files = Vec::new();
    for dir in dirs {
        let dir = root.join(dir);
        match fs::metadata(&dir) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(CompileError::Setup(format!("{}: {e}", dir.display()))),
        }
        let walker = ignore::WalkBuilder::new(&dir).standard_filters(false).hidden(true).build();
        for entry in walker {
            let entry = entry.map_err(|e| CompileError::Setup(format!("{}: {e}", dir.display())))?;
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "scala" || e == "java") {
                files.push(p.to_path_buf());
            }
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// Removes stale build output (`dir`: a directory tree, else a file). Output that is already
/// gone is fine; any other failure is an error, so a later run can retry the cleanup.
fn remove_stale(path: &Path, dir: bool) -> Result<(), CompileError> {
    let result = if dir { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    match result {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(CompileError::Setup(format!("removing stale output {}: {e}", path.display())))
        }
        _ => Ok(()),
    }
}

/// A schedulable unit: a variant's main or test sources.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Node {
    variant: String,
    test: bool,
}

impl Node {
    fn main(variant: &str) -> Node {
        Node { variant: variant.to_string(), test: false }
    }

    fn task(&self) -> String {
        format!("{}#{}", self.variant, if self.test { "test-compile" } else { "compile" })
    }
}

/// Everything needed to compile one node, in the worker's terms.
struct Plan {
    node: Node,
    params: CompileParams,
    sources_empty: bool,
    fingerprint: String,
    classes: PathBuf,
    analysis: PathBuf,
    fingerprint_file: PathBuf,
}

/// Identity of the tools that produce the output (JDK, worker build), so switching either
/// recompiles. Found without starting a JVM, so a no-op build stays JVM-free (design §3.2).
/// A pinned worker jar is its sha256, so downloading the same jar again (a fresh CI runner, a
/// cleared cache) changes nothing; a local jar is its path, size and modification time.
fn tool_identity() -> Result<String, CompileError> {
    let java = worker::java_identity()?;
    let jars = worker::helper_jars(Helper::CompileWorker)?;
    let worker = match (&jars.pinned, jars.paths.first()) {
        (Some(pins), _) => format!("sha256 {}", pins.join(" ")),
        (None, Some(jar)) => {
            let meta = fs::metadata(jar).map_err(|e| CompileError::Setup(format!("{}: {e}", jar.display())))?;
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            format!("{} {} {mtime}", jar.display(), meta.len())
        }
        (None, None) => return Err(CompileError::Setup("no jar for the compile worker".into())),
    };
    Ok(format!("java {java}\nworker {worker} {}\n", install::worker_boot()))
}

/// `upstream`: fingerprints of the main nodes this node depends on.
fn plan(tc: &Toolchain, node: &Node, upstream: &[String], tools: &str) -> Result<Plan, CompileError> {
    let ws = tc.ws;
    let v = ws.variant(&node.variant).expect("scheduled nodes are variants");
    let scala = install::compiler_scala(ws, v);
    let (src_dirs, kind, classes_name, analysis_name, fp_name) = if node.test {
        (&v.test_sources, ClasspathKind::TestCompile, "test-classes", "test-analysis.zip", "test-fingerprint")
    } else {
        (&v.sources, ClasspathKind::Compile, "classes", "analysis.zip", "fingerprint")
    };
    let out_dir = ws.root.join(".scpm/out").join(&v.id);
    let classes = out_dir.join(classes_name);
    let sources = source_files(&ws.root, src_dirs)?;
    let mut classpath: Vec<(Option<String>, PathBuf)> = tc.classpath(&v.id, kind)?;
    if node.test {
        classpath.insert(0, (None, classes_dir(&ws.root, &v.id)));
    }

    let CompilerOptions { scalac: scalac_options, javac: javac_options, .. } = compiler_options(tc, v, node.test)?;

    // The fingerprint covers everything that can change the output; equal fingerprints let us
    // skip the worker entirely. Paths inside the workspace are normalized relative to `ws.root`
    // and sources are hashed by content sha256 so a CoW-seeded worktree at a different path with
    // fresh git checkout mtimes gets a fast no-op hit without starting a JVM.
    let mut h = Sha256::new();
    // The variant's own compiler bridge (its boot name carries the Zinc version for Scala 2).
    h.update(format!("v3\n{}\n{scala}\n{}\n{tools}", node.task(), install::bridge_boot(&scala)));
    for f in &sources {
        let len = fs::metadata(f).map_err(|e| CompileError::Setup(format!("{}: {e}", f.display())))?.len();
        let digest = fetch::sha256_file(f).map_err(|e| CompileError::Setup(format!("{}: {e}", f.display())))?;
        let rel = portable_path(&ws.root, f);
        h.update(format!("src {rel} {len} {digest}\n"));
    }
    for (key, path) in &classpath {
        h.update(format!("cp {}\n", key.clone().unwrap_or_else(|| portable_path(&ws.root, path))));
    }
    for up in upstream {
        h.update(format!("up {up}\n"));
    }
    let hashed_scalac = portable_scalac_options(&ws.root, &scalac_options);
    let hashed_javac = portable_javac_options(&ws.root, &javac_options);
    h.update(format!("scalac {hashed_scalac:?}\njavac {hashed_javac:?}\n"));
    hash_workspace_option_paths(&mut h, &ws.root, &scalac_options, &javac_options)?;
    let fingerprint = fetch::hex(&h.finalize());

    // The Scala library goes to the worker separately (after hashing, so a library change
    // still changes the fingerprint).
    let library: Vec<PathBuf> = if v.scala.is_some() {
        classpath.iter().filter(|(k, _)| k.as_deref().is_some_and(is_scala_library)).map(|(_, p)| p.clone()).collect()
    } else {
        Vec::new()
    };
    classpath.retain(|(k, _)| !k.as_deref().is_some_and(is_scala_library));
    let analysis = out_dir.join(analysis_name);
    let cache = cache::cache_dir();
    // Upstream modules' analyses let Zinc see their API changes (like sbt's inter-project
    // lookup) instead of treating their classes directories as opaque libraries.
    let upstream_analyses: Vec<UpstreamAnalysis> = classpath
        .iter()
        .filter(|(key, _)| key.is_none())
        .filter_map(|(_, dir)| {
            let out = dir.parent()?;
            Some(UpstreamAnalysis { classes_dir: dir.clone(), analysis_file: out.join("analysis.zip") })
        })
        .collect();
    let params = CompileParams {
        target: node.task(),
        scala_version: scala.clone(),
        scala_compiler_classpath: tc.boot(&format!("scala-compiler@{scala}"))?,
        scala_library_classpath: library,
        compiler_bridge: tc.boot(&install::bridge_boot(&scala))?.first().cloned().unwrap_or_default(),
        sources: sources.clone(),
        classpath: classpath.into_iter().map(|(_, p)| p).collect(),
        classes_dir: classes.clone(),
        analysis_file: analysis.clone(),
        scalac_options,
        javac_options,
        java_home: None,
        root_paths: BTreeMap::from([("WS".into(), ws.root.clone()), ("CACHE".into(), cache)]),
        upstream_analyses,
    };
    Ok(Plan {
        node: node.clone(),
        params,
        sources_empty: sources.is_empty(),
        fingerprint,
        classes,
        analysis,
        fingerprint_file: out_dir.join(fp_name),
    })
}

/// Normalizes paths inside `root` to `${WS}`-prefixed `/` form for portable fingerprints.
fn portable_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => "${WS}".to_string(),
        Ok(rel) => format!("${{WS}}/{}", rel.to_string_lossy().replace('\\', "/")),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

/// Normalizes workspace paths in scalac options (`-Xplugin:`, Scala 3 `-sourceroot` /
/// `-semanticdb-target`, and Scala 2 `-P:semanticdb:sourceroot:` / `targetroot:`) for portable
/// compile fingerprinting.
fn portable_scalac_options(root: &Path, options: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(options.len());
    let mut normalize_next = false;
    for opt in options {
        if normalize_next {
            out.push(portable_path(root, Path::new(opt)));
            normalize_next = false;
            continue;
        }
        if opt == "-sourceroot" || opt == "-semanticdb-target" {
            out.push(opt.clone());
            normalize_next = true;
            continue;
        }
        if let Some(plugins) = opt.strip_prefix("-Xplugin:") {
            let sep = if cfg!(windows) { ";" } else { ":" };
            let normalized: Vec<String> = plugins
                .split(',')
                .map(|cp| {
                    if cp.is_empty() {
                        return String::new();
                    }
                    let entries: Vec<String> = std::env::split_paths(cp).map(|e| portable_path(root, &e)).collect();
                    entries.join(sep)
                })
                .collect();
            out.push(format!("-Xplugin:{}", normalized.join(",")));
        } else if let Some(p) = opt.strip_prefix("-P:semanticdb:sourceroot:") {
            out.push(format!("-P:semanticdb:sourceroot:{}", portable_path(root, Path::new(p))));
        } else if let Some(p) = opt.strip_prefix("-P:semanticdb:targetroot:") {
            out.push(format!("-P:semanticdb:targetroot:{}", portable_path(root, Path::new(p))));
        } else {
            out.push(opt.clone());
        }
    }
    out
}

/// Normalizes workspace paths in javac options (`-cp`/`-classpath`/`--class-path`,
/// `-sourcepath`/`--source-path`, `-processorpath`/`--processor-path`, `-p`/`--module-path`,
/// `--processor-module-path`, `--upgrade-module-path`, `-endorseddirs`, `-extdirs`, `-d`, `-s`,
/// `-h`, `--system`, including `--flag=value` forms) for portable compile fingerprinting.
fn portable_javac_options(root: &Path, options: &[String]) -> Vec<String> {
    enum NextKind {
        PathList,
        SinglePath,
    }
    let sep = if cfg!(windows) { ";" } else { ":" };
    let normalize_list = |cp: &str| -> String {
        if cp.is_empty() {
            return String::new();
        }
        let entries: Vec<String> = std::env::split_paths(cp).map(|e| portable_path(root, &e)).collect();
        entries.join(sep)
    };
    let mut out = Vec::with_capacity(options.len());
    let mut next: Option<NextKind> = None;
    for opt in options {
        if let Some(kind) = next.take() {
            out.push(match kind {
                NextKind::PathList => normalize_list(opt),
                NextKind::SinglePath => portable_path(root, Path::new(opt)),
            });
            continue;
        }
        if matches!(
            opt.as_str(),
            "-cp"
                | "-classpath"
                | "--class-path"
                | "-sourcepath"
                | "--source-path"
                | "-processorpath"
                | "--processor-path"
                | "-p"
                | "--module-path"
                | "--processor-module-path"
                | "--upgrade-module-path"
                | "-endorseddirs"
                | "-extdirs"
        ) {
            out.push(opt.clone());
            next = Some(NextKind::PathList);
            continue;
        }
        if matches!(opt.as_str(), "-d" | "-s" | "-h" | "--system") {
            out.push(opt.clone());
            next = Some(NextKind::SinglePath);
            continue;
        }
        let mut handled_eq = false;
        for flag in [
            "--class-path=",
            "--source-path=",
            "--processor-path=",
            "--module-path=",
            "--processor-module-path=",
            "--upgrade-module-path=",
        ] {
            if let Some(val) = opt.strip_prefix(flag) {
                out.push(format!("{flag}{}", normalize_list(val)));
                handled_eq = true;
                break;
            }
        }
        if handled_eq {
            continue;
        }
        if let Some(val) = opt.strip_prefix("--system=") {
            out.push(format!("--system={}", portable_path(root, Path::new(val))));
            continue;
        }
        out.push(opt.clone());
    }
    out
}

/// Hashes workspace-local plugin (`-Xplugin:`) and javac classpath/processor/source-path entries
/// by file or directory contents so modifying a workspace-local plugin or annotation processor
/// invalidates seeded fingerprints even when its workspace-relative path stays identical.
fn hash_workspace_option_paths(
    h: &mut Sha256,
    root: &Path,
    scalac_options: &[String],
    javac_options: &[String],
) -> Result<(), CompileError> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for opt in scalac_options {
        if let Some(plugins) = opt.strip_prefix("-Xplugin:") {
            for cp in plugins.split(',').filter(|s| !s.is_empty()) {
                entries.extend(std::env::split_paths(cp));
            }
        }
    }
    enum TakeNext {
        List,
        System,
    }
    let mut take_next: Option<TakeNext> = None;
    for opt in javac_options {
        match take_next.take() {
            Some(TakeNext::List) => {
                if !opt.is_empty() {
                    entries.extend(std::env::split_paths(opt));
                }
                continue;
            }
            Some(TakeNext::System) => {
                if !opt.is_empty() && opt != "none" {
                    entries.push(PathBuf::from(opt));
                }
                continue;
            }
            None => {}
        }
        if matches!(
            opt.as_str(),
            "-cp"
                | "-classpath"
                | "--class-path"
                | "-sourcepath"
                | "--source-path"
                | "-processorpath"
                | "--processor-path"
                | "-p"
                | "--module-path"
                | "--processor-module-path"
                | "--upgrade-module-path"
                | "-endorseddirs"
                | "-extdirs"
        ) {
            take_next = Some(TakeNext::List);
            continue;
        }
        if opt == "--system" {
            take_next = Some(TakeNext::System);
            continue;
        }
        if let Some(val) = opt.strip_prefix("--system=") {
            if !val.is_empty() && val != "none" {
                entries.push(PathBuf::from(val));
            }
            continue;
        }
        for flag in [
            "--class-path=",
            "--source-path=",
            "--processor-path=",
            "--module-path=",
            "--processor-module-path=",
            "--upgrade-module-path=",
        ] {
            if let Some(val) = opt.strip_prefix(flag)
                && !val.is_empty()
            {
                entries.extend(std::env::split_paths(val));
                break;
            }
        }
    }
    for entry in entries {
        let resolved = if entry.is_absolute() { entry } else { root.join(entry) };
        if resolved.file_name() == Some(std::ffi::OsStr::new("*"))
            && let Some(dir) = resolved.parent()
        {
            if !dir.starts_with(root) {
                continue;
            }
            let rel = portable_path(root, &resolved);
            match fs::read_dir(dir) {
                Ok(rd) => {
                    let mut jars = Vec::new();
                    for item in rd {
                        let item = item.map_err(|e| CompileError::Setup(format!("{}: {e}", dir.display())))?;
                        let path = item.path();
                        if path.is_file()
                            && path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("jar"))
                        {
                            jars.push(path);
                        }
                    }
                    jars.sort();
                    h.update(format!("optglob {rel} {}\n", jars.len()));
                    for jar in jars {
                        let len = fs::metadata(&jar)
                            .map_err(|e| CompileError::Setup(format!("{}: {e}", jar.display())))?
                            .len();
                        let digest = fetch::sha256_file(&jar)
                            .map_err(|e| CompileError::Setup(format!("{}: {e}", jar.display())))?;
                        h.update(format!("optglobfile {} {len} {digest}\n", portable_path(root, &jar)));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    h.update(format!("optglobmissing {rel}\n"));
                }
                Err(e) => return Err(CompileError::Setup(format!("{}: {e}", dir.display()))),
            }
            continue;
        }
        if !resolved.starts_with(root) {
            continue;
        }
        let rel = portable_path(root, &resolved);
        match fs::metadata(&resolved) {
            Ok(meta) if meta.is_file() => {
                let digest = fetch::sha256_file(&resolved)
                    .map_err(|e| CompileError::Setup(format!("{}: {e}", resolved.display())))?;
                h.update(format!("optfile {rel} {} {digest}\n", meta.len()));
            }
            Ok(meta) if meta.is_dir() => {
                let mut files = Vec::new();
                for walk in ignore::WalkBuilder::new(&resolved).standard_filters(false).hidden(false).build() {
                    let walk = walk.map_err(|e| CompileError::Setup(format!("{}: {e}", resolved.display())))?;
                    if walk.path().is_file() {
                        files.push(walk.into_path());
                    }
                }
                files.sort();
                h.update(format!("optdir {rel} {}\n", files.len()));
                for file in files {
                    let len =
                        fs::metadata(&file).map_err(|e| CompileError::Setup(format!("{}: {e}", file.display())))?.len();
                    let digest = fetch::sha256_file(&file)
                        .map_err(|e| CompileError::Setup(format!("{}: {e}", file.display())))?;
                    h.update(format!("optdirfile {} {len} {digest}\n", portable_path(root, &file)));
                }
            }
            Ok(_) => {
                h.update(format!("optother {rel}\n"));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                h.update(format!("optmissing {rel}\n"));
            }
            Err(e) => return Err(CompileError::Setup(format!("{}: {e}", resolved.display()))),
        }
    }
    Ok(())
}

/// `-Xplugin:` paths relative to the workspace root, made absolute: the compiler would
/// resolve them against its own working directory, which is the daemon's (or wherever scpm
/// was started), not the workspace.
fn absolute_plugins(root: &Path, options: &[String]) -> Vec<String> {
    options
        .iter()
        .map(|o| match o.strip_prefix("-Xplugin:") {
            // Comma-separated plugins, each a classpath (entries joined by the platform's
            // path separator).
            Some(plugins) => {
                let plugins: Vec<String> = plugins
                    .split(',')
                    .map(|cp| {
                        if cp.is_empty() {
                            return String::new();
                        }
                        let entries = std::env::split_paths(cp).map(|e| root.join(e));
                        std::env::join_paths(entries)
                            .map_or_else(|_| cp.to_string(), |j| j.to_string_lossy().into_owned())
                    })
                    .collect();
                format!("-Xplugin:{}", plugins.join(","))
            }
            None => o.clone(),
        })
        .collect()
}

/// Makes the edit paths of a quick-fix action workspace-relative.
fn relative_edits(root: &Path, mut action: Action) -> Value {
    for edit in &mut action.edits {
        if let Some(rel) = edit.file.as_deref().map(Path::new).and_then(|f| f.strip_prefix(root).ok()) {
            edit.file = Some(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    serde_json::to_value(action).unwrap_or(Value::Null)
}

/// Converts a worker diagnostic event to the run schema (workspace-relative paths).
#[allow(clippy::too_many_arguments)]
fn diagnostic(
    root: &Path,
    task: &str,
    severity: &str,
    file: Option<&str>,
    range: Option<RpcRange>,
    code: Option<String>,
    message: String,
    rendered: Option<String>,
    actions: Vec<Action>,
) -> Diagnostic {
    let severity = match severity {
        "error" => Severity::Error,
        "warning" => Severity::Warning,
        _ => Severity::Info,
    };
    let file = file.map(|f| {
        let p = Path::new(f);
        p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
    });
    let pos = |p: Pos| Position { line: p.line, col: p.col };
    let range = range.map(|r| Range { start: pos(r.start), end: pos(r.end) });
    Diagnostic {
        task: task.to_string(),
        severity,
        file,
        range,
        code,
        message,
        rendered,
        actions: actions.into_iter().map(|a| relative_edits(root, a)).collect(),
    }
}

/// Where worker events go for the command currently using the worker.
#[derive(Default)]
struct Route {
    reporter: Option<Arc<Reporter>>,
    root: PathBuf,
    /// Events of workers (connections) with this generation or older are dropped: they
    /// belong to a cancelled command. A worker that was merely replaced (e.g. a retry on a
    /// new daemon connection) keeps routing, so requests still in flight on it lose nothing.
    cancelled_upto: u64,
}

/// How long to wait before trying the daemon again after it failed.
const DAEMON_RETRY: Duration = Duration::from_secs(60);

struct SlotWorker {
    classpath: Vec<PathBuf>,
    worker: Arc<Worker>,
    daemon: bool,
}

/// A compile worker that can outlive one command: a connection to the shared daemon, or a
/// worker JVM this process owns (in CI, with `--no-daemon`, or if the daemon can't start).
/// The MCP server keeps one slot for its lifetime. Commands using one slot must not overlap.
pub struct WorkerSlot {
    worker: Mutex<Option<SlotWorker>>,
    /// The installed worker, for [`WorkerSlot::cancel`] (which must not wait for `worker`,
    /// held while a worker starts).
    live: Mutex<Option<Arc<Worker>>>,
    route: Arc<Mutex<Route>>,
    generations: AtomicU64,
    use_daemon: bool,
    /// After the daemon failed: when to try it again.
    daemon_retry_at: Mutex<Option<Instant>>,
    /// Set at the start of a command when a fallback worker should give way to the daemon.
    retry_daemon: AtomicBool,
    cancelled: AtomicBool,
}

impl Default for WorkerSlot {
    fn default() -> Self {
        WorkerSlot {
            worker: Mutex::new(None),
            live: Mutex::new(None),
            route: Arc::new(Mutex::new(Route::default())),
            generations: AtomicU64::new(0),
            use_daemon: crate::daemon::enabled(),
            daemon_retry_at: Mutex::new(None),
            retry_daemon: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        }
    }
}

impl WorkerSlot {
    fn daemon_due(&self) -> bool {
        self.use_daemon && crate::lock(&self.daemon_retry_at).is_none_or(|t| Instant::now() >= t)
    }

    /// At the start of a command: if we fell back to our own worker a while ago, try the
    /// daemon again (nothing is in flight between commands, so switching is safe).
    fn begin_command(&self) {
        let fallback = crate::lock(&self.worker).as_ref().is_some_and(|w| !w.daemon);
        self.retry_daemon.store(fallback && self.daemon_due(), Ordering::SeqCst);
    }

    /// The running worker for `classpath`, starting (or restarting) it if needed.
    ///
    /// The slot's lock is held while a worker starts, but [`WorkerSlot::cancel`] (run on the MCP
    /// reader thread) never waits for it: it reaches the worker through `live`. A new worker is
    /// published there before its handshake, so a cancel can kill one that hangs starting up.
    fn get(&self, classpath: Vec<PathBuf>, log: &Path) -> Result<Arc<Worker>, CompileError> {
        let cancelled = || Err(CompileError::Setup("cancelled".into()));
        if self.cancelled.load(Ordering::SeqCst) {
            return cancelled();
        }
        let mut slot = crate::lock(&self.worker);
        let retry = self.retry_daemon.swap(false, Ordering::SeqCst);
        if let Some(s) = slot.as_ref()
            && s.classpath == classpath
            && s.worker.is_alive()
            && !retry
        {
            return Ok(s.worker.clone());
        }
        let generation = self.generations.fetch_add(1, Ordering::SeqCst) + 1;
        let route = self.route.clone();
        let on_event = move |event: Value| {
            let Ok(CompileEvent::Diagnostic {
                target, severity, file, range, code, message, rendered, actions, ..
            }) = serde_json::from_value::<CompileEvent>(event)
            else {
                return;
            };
            let route = crate::lock(&route);
            if generation <= route.cancelled_upto {
                return;
            }
            if let Some(reporter) = route.reporter.as_ref() {
                reporter.emit(Event::Diagnostic(diagnostic(
                    &route.root,
                    &target,
                    &severity,
                    file.as_deref(),
                    range,
                    code,
                    message,
                    rendered,
                    actions,
                )));
            }
        };
        let install = |slot: &mut Option<SlotWorker>, w: Worker, daemon: bool| {
            crate::lock(&self.live).take();
            if let Some(old) = slot.take()
                && let Ok(old) = Arc::try_unwrap(old.worker)
            {
                old.shutdown();
            }
            let w = Arc::new(w);
            *crate::lock(&self.live) = Some(w.clone());
            {
                // A cancel that came in while the worker started applies to it too.
                let route = crate::lock(&self.route);
                if self.cancelled.load(Ordering::SeqCst) {
                    drop(route);
                    w.kill("was stopped (request cancelled)");
                    return Err(CompileError::Setup("cancelled".into()));
                }
            }
            *slot = Some(SlotWorker { classpath: classpath.clone(), worker: w.clone(), daemon });
            Ok(w)
        };
        if self.daemon_due() {
            match crate::daemon::connect_or_start(&classpath, on_event.clone()) {
                Ok(w) => {
                    *crate::lock(&self.daemon_retry_at) = None;
                    return install(&mut slot, w, true);
                }
                Err(e) => {
                    eprintln!("warning: compiling without the shared daemon: {e}");
                    *crate::lock(&self.daemon_retry_at) = Some(Instant::now() + DAEMON_RETRY);
                    // Keep using our own worker if it is fine.
                    if let Some(s) = slot.as_ref()
                        && s.classpath == classpath
                        && s.worker.is_alive()
                    {
                        return Ok(s.worker.clone());
                    }
                }
            }
        }
        // A cancel during a slow daemon start: don't start a worker of our own either.
        if self.cancelled.load(Ordering::SeqCst) {
            return cancelled();
        }
        let mut allow_aot = true;
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return cancelled();
            }
            let spec = worker::Spawn {
                name: "the compile worker",
                classpath: &classpath,
                main: "scpm.worker.Main",
                jvm_options: &[],
                env: Vec::new(),
                cwd: None,
                log_file: Some(log),
                // The handshake runs below, once a cancel can reach the worker.
                initialize: false,
                own_process_group: false,
                clear_env: false,
                java: None,
                aot: allow_aot.then_some(Helper::CompileWorker),
                cancel: Some(&self.cancelled),
            };
            let worker = Worker::spawn(spec, on_event.clone())?;
            let aot_cache = worker.aot_cache().cloned();
            let w = install(&mut slot, worker, false)?;
            match w.initialize(None) {
                Ok(_) => return Ok(w),
                Err(WorkerError::Exited(_)) if aot_cache.is_some() && !self.cancelled.load(Ordering::SeqCst) => {
                    slot.take();
                    crate::lock(&self.live).take();
                    if let Some(archive) = &aot_cache {
                        crate::aot::invalidate_cache(archive);
                    }
                    allow_aot = false;
                }
                Err(e) => {
                    // Don't keep a worker that failed its handshake (it may still be running).
                    slot.take();
                    crate::lock(&self.live).take();
                    w.kill("failed to start");
                    return Err(e.into());
                }
            }
        }
    }

    /// Cancels the current command (e.g. a cancelled MCP call): in-flight compiles fail with
    /// `reason` (and are cancelled in the daemon), their late events are dropped, and no
    /// worker is (re)started until [`WorkerSlot::reset_cancel`].
    pub fn cancel(&self, reason: &str) {
        self.cancelled.store(true, Ordering::SeqCst);
        crate::lock(&self.route).cancelled_upto = self.generations.load(Ordering::SeqCst);
        if let Some(w) = crate::lock(&self.live).as_ref() {
            w.kill(reason);
        }
    }

    /// Forgets `w` (if it is still the slot's worker), so the next request gets a new one.
    fn discard(&self, w: &Arc<Worker>) {
        let mut slot = crate::lock(&self.worker);
        if slot.as_ref().is_some_and(|s| Arc::ptr_eq(&s.worker, w)) {
            slot.take();
            crate::lock(&self.live).take();
        }
    }

    /// Allows the next command to use (and start) the worker again.
    pub fn reset_cancel(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }

    /// Stops the worker, if one is running.
    pub fn shutdown(&self) {
        crate::lock(&self.live).take();
        if let Some(s) = crate::lock(&self.worker).take()
            && let Ok(w) = Arc::try_unwrap(s.worker)
        {
            w.shutdown();
        }
    }
}

/// One command's view of a worker slot: routes the worker's events to this command's reporter.
pub struct WorkerHandle<'a> {
    tc: &'a Toolchain<'a>,
    reporter: Arc<Reporter>,
    slot: Arc<WorkerSlot>,
    owned: bool,
    /// Why the worker couldn't start (not retried within one command).
    failed: Mutex<Option<String>>,
}

impl<'a> WorkerHandle<'a> {
    /// A worker that lives only for this command.
    pub fn new(tc: &'a Toolchain<'a>, reporter: Arc<Reporter>) -> Self {
        Self::shared(tc, reporter, Arc::new(WorkerSlot::default()), true)
    }

    /// Uses `slot`'s worker (starting it if needed); leaves it running afterwards unless
    /// `owned`.
    pub fn shared(tc: &'a Toolchain<'a>, reporter: Arc<Reporter>, slot: Arc<WorkerSlot>, owned: bool) -> Self {
        {
            let mut route = crate::lock(&slot.route);
            route.reporter = Some(reporter.clone());
            route.root = tc.ws.root.clone();
        }
        slot.begin_command();
        WorkerHandle { tc, reporter, slot, owned, failed: Mutex::new(None) }
    }

    fn get(&self) -> Result<Arc<Worker>, String> {
        let mut failed = crate::lock(&self.failed);
        if let Some(e) = failed.as_ref() {
            return Err(e.clone());
        }
        let started = self
            .tc
            .worker_classpath()
            .and_then(|cp| self.slot.get(cp, &self.tc.ws.root.join(".scpm/logs/worker.log")))
            .map_err(|e| e.to_string());
        if let Err(e) = &started {
            *failed = Some(e.clone());
        }
        started
    }

    /// Sends a compile request. One that reaches a daemon while it stops (after its idle
    /// timeout, or `scpm daemon stop`) is retried once on a new connection.
    fn compile(&self, params: &CompileParams) -> Result<CompileResult, WorkerError> {
        let w = self.get().map_err(WorkerError::Setup)?;
        match w.request_typed("compile", params) {
            Err(WorkerError::Remote { code, .. }) if code == "unavailable" => {
                self.slot.discard(&w);
                self.get().map_err(WorkerError::Setup)?.request_typed("compile", params)
            }
            reply => reply,
        }
    }

    pub fn shutdown(self) {
        crate::lock(&self.slot.route).reporter = None;
        if self.owned {
            self.slot.shutdown();
        }
    }
}

/// What to build for a set of targets.
#[derive(Debug, Clone, Copy, Default)]
pub struct Scope {
    /// Also compile the targets' test sources.
    pub tests: bool,
    /// Also compile modules that are only on the runtime classpath (for `run` and `test`).
    pub runtime: bool,
}

/// Compiles `targets` (and what they depend on) in dependency order. Returns whether
/// everything compiled.
pub fn compile(
    tc: &Toolchain,
    graph: &Graph,
    targets: &BTreeSet<String>,
    scope: Scope,
    worker: &WorkerHandle,
) -> Result<bool, CompileError> {
    let with_tests = scope.tests;
    // Main nodes depend on their compile-scope upstream; test nodes depend on their own main
    // node and on the main nodes of their test-compile upstream. Test-scope workspace edges
    // only ever point from a test node to main nodes, so this graph has no cycles even when
    // the module graph has test-scope cycles.
    let deps_of = |node: &Node| -> Vec<Node> {
        let main_nodes = |kind| -> Vec<Node> {
            install::upstream_variants(graph, &node.variant, kind).iter().map(|u| Node::main(u)).collect()
        };
        if node.test {
            let mut d = vec![Node::main(&node.variant)];
            d.extend(main_nodes(ClasspathKind::TestCompile));
            d
        } else {
            main_nodes(ClasspathKind::Compile)
        }
    };
    let mut deps: BTreeMap<Node, Vec<Node>> = BTreeMap::new();
    let mut frontier: Vec<Node> = targets.iter().map(|t| Node::main(t)).collect();
    if scope.runtime {
        // Runtime-only workspace dependencies must exist before a JVM is forked, even though
        // nothing compiles against them.
        let kind = if with_tests { ClasspathKind::TestRuntime } else { ClasspathKind::Runtime };
        for t in targets {
            frontier.extend(install::upstream_variants(graph, t, kind).iter().map(|u| Node::main(u)));
        }
    }
    if with_tests {
        for t in targets {
            let Some(v) = tc.ws.variant(t) else { continue };
            if source_files(&tc.ws.root, &v.test_sources)?.is_empty() {
                // No test sources (any more): drop output left by deleted tests rather than
                // scheduling a test node, which would also build test-only upstream modules.
                // The fingerprint goes first so a partial cleanup is never mistaken for a
                // finished build.
                let out_dir = tc.ws.root.join(".scpm/out").join(&v.id);
                remove_stale(&out_dir.join("test-fingerprint"), false)?;
                remove_stale(&out_dir.join("test-analysis.zip"), false)?;
                remove_stale(&out_dir.join("test-classes"), true)?;
            } else {
                frontier.push(Node { variant: t.clone(), test: true });
            }
        }
    }
    while let Some(node) = frontier.pop() {
        if deps.contains_key(&node) {
            continue;
        }
        let d = deps_of(&node);
        frontier.extend(d.iter().cloned());
        deps.insert(node, d);
    }
    // Queue in dependency order: main nodes by the graph's order, then test nodes.
    let position: HashMap<&str, usize> = graph.order.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
    let mut order: Vec<Node> = deps.keys().cloned().collect();
    order.sort_by_key(|n| (n.test, position.get(n.variant.as_str()).copied().unwrap_or(usize::MAX)));
    let tools = tool_identity()?;

    // Scheduler state: finished fingerprints (None = failed or skipped).
    let done: Mutex<BTreeMap<Node, Option<String>>> = Mutex::new(BTreeMap::new());
    let changed = Condvar::new();
    let parallelism = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    let queue: Mutex<Vec<Node>> = Mutex::new(order.into_iter().rev().collect());
    let first_error: Mutex<Option<CompileError>> = Mutex::new(None);

    std::thread::scope(|s| {
        for _ in 0..parallelism {
            s.spawn(|| {
                loop {
                    // Take a queued node whose dependencies have all finished.
                    let node = {
                        let mut q = crate::lock(&queue);
                        loop {
                            if q.is_empty() {
                                return;
                            }
                            let d = crate::lock(&done);
                            if let Some(pos) = q.iter().rposition(|n| deps[n].iter().all(|u| d.contains_key(u))) {
                                break q.remove(pos);
                            }
                            drop(q);
                            drop(changed.wait(d).unwrap_or_else(std::sync::PoisonError::into_inner));
                            q = crate::lock(&queue);
                        }
                    };
                    let upstream: Option<Vec<String>> = {
                        let d = crate::lock(&done);
                        deps[&node].iter().map(|u| d[u].clone()).collect()
                    };
                    // A panic must not leave the other threads waiting forever.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &upstream {
                        None => {
                            worker.reporter.emit(Event::TaskEnd {
                                task: node.task(),
                                status: TaskStatus::Skipped,
                                duration_ms: 0,
                                message: None,
                                compiled_sources: None,
                            });
                            Ok(None)
                        }
                        Some(ups) => plan(tc, &node, ups, &tools).and_then(|p| compile_plan(&p, worker)),
                    }));
                    let result = match outcome {
                        Ok(Ok(fp)) => fp,
                        Ok(Err(e)) => {
                            crate::lock(&first_error).get_or_insert(e);
                            None
                        }
                        Err(_) => {
                            crate::lock(&first_error).get_or_insert(CompileError::Setup(format!(
                                "internal error while building {}",
                                node.task()
                            )));
                            None
                        }
                    };
                    crate::lock(&done).insert(node, result);
                    changed.notify_all();
                }
            });
        }
    });
    if let Some(e) = first_error.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return Err(e);
    }
    Ok(done.into_inner().expect("done").values().all(Option::is_some))
}

/// Compiles one node; returns its fingerprint, or `None` if it didn't compile.
fn compile_plan(plan: &Plan, worker: &WorkerHandle) -> Result<Option<String>, CompileError> {
    let task = plan.node.task();
    let end = |status: TaskStatus, duration_ms: u64, message: Option<String>, compiled_sources: Option<u64>| {
        worker.reporter.emit(Event::TaskEnd { task: task.clone(), status, duration_ms, message, compiled_sources });
    };
    if fs::read_to_string(&plan.fingerprint_file).is_ok_and(|old| old == plan.fingerprint) && plan.classes.is_dir() {
        end(TaskStatus::UpToDate, 0, None, Some(0));
        return Ok(Some(plan.fingerprint.clone()));
    }
    let diagnostics_file = plan.fingerprint_file.with_extension("diagnostics.json");
    let test_classes_cache = plan.node.test.then(|| plan.fingerprint_file.with_file_name("test-classes.json"));
    if plan.sources_empty {
        // Nothing to compile: make sure no output from deleted sources lingers.
        remove_stale(&plan.fingerprint_file, false)?;
        remove_stale(&plan.analysis, false)?;
        remove_stale(&plan.classes, true)?;
        remove_stale(&diagnostics_file, false)?;
        if let Some(tc_cache) = &test_classes_cache {
            remove_stale(tc_cache, false)?;
        }
        fs::create_dir_all(&plan.classes).map_err(|e| CompileError::Setup(e.to_string()))?;
        let _ = fs::write(&plan.fingerprint_file, &plan.fingerprint);
        end(TaskStatus::Ok, 0, Some("no sources".into()), Some(0));
        return Ok(Some(plan.fingerprint.clone()));
    }
    if let Some(tc_cache) = &test_classes_cache {
        let _ = fs::remove_file(tc_cache);
    }
    worker.reporter.emit(Event::TaskStart { task: task.clone() });
    let started = Instant::now();
    let response = worker.compile(&plan.params);
    let elapsed = started.elapsed().as_millis() as u64;
    let result = match response {
        Ok(r) => r,
        Err(e) => {
            let _ = fs::remove_file(&plan.fingerprint_file);
            end(TaskStatus::Crashed, elapsed, Some(e.to_string()), None);
            return Ok(None);
        }
    };
    let status = match result.status {
        CompileStatus::Ok => TaskStatus::Ok,
        CompileStatus::Failed => TaskStatus::Failed,
        CompileStatus::Cancelled => TaskStatus::Cancelled,
        CompileStatus::Crashed => TaskStatus::Crashed,
    };
    if status == TaskStatus::Ok {
        let _ = fs::write(&plan.fingerprint_file, &plan.fingerprint);
    } else {
        let _ = fs::remove_file(&plan.fingerprint_file);
    }
    // The task's current diagnostics (warnings stay valid while it is up to date); the MCP
    // `diagnostics` tool reads these.
    // Without the ANSI rendering (agents read these), written atomically.
    let diagnostics: Vec<Diagnostic> =
        worker.reporter.diagnostics_for(&task).into_iter().map(|d| Diagnostic { rendered: None, ..d }).collect();
    let tmp = diagnostics_file.with_extension(format!("tmp-{}", std::process::id()));
    if fs::write(&tmp, serde_json::to_vec(&diagnostics).unwrap_or_default()).is_ok() {
        let _ = fs::rename(&tmp, &diagnostics_file);
    }
    let compiled_sources = (status == TaskStatus::Ok).then_some(result.compiled_sources);
    end(status, elapsed, result.message, compiled_sources);
    Ok((status == TaskStatus::Ok).then(|| plan.fingerprint.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_slot_starts_no_worker() {
        let slot = WorkerSlot::default();
        slot.cancel("was stopped");
        let started = slot.get(vec![PathBuf::from("/nonexistent.jar")], Path::new("/nonexistent/worker.log"));
        assert!(matches!(started, Err(CompileError::Setup(m)) if m == "cancelled"));
        assert!(slot.worker.lock().unwrap().is_none());
    }

    #[test]
    fn source_files_skips_absent_roots_and_reports_unreadable_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src/a")).unwrap();
        fs::write(root.join("src/a/A.scala"), "object A").unwrap();
        fs::write(root.join("src/a/notes.txt"), "").unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();

        let dirs = [PathBuf::from("src"), PathBuf::from("missing"), PathBuf::from("empty")];
        assert_eq!(source_files(root, &dirs).unwrap(), vec![root.join("src/a/A.scala")]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = root.join("src/a");
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            // Root (and some sandboxes) can read the directory anyway; only check when it's
            // actually unreadable.
            let unreadable = fs::read_dir(&locked).is_err();
            let result = source_files(root, &dirs);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            if unreadable {
                assert!(result.is_err(), "unreadable source directory scanned as {result:?}");
            }
        }
    }

    #[test]
    fn remove_stale_ignores_only_missing_output() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("classes");
        fs::create_dir_all(dir.join("p")).unwrap();
        fs::write(dir.join("p/A.class"), "").unwrap();
        let file = tmp.path().join("fingerprint");
        fs::write(&file, "x").unwrap();

        remove_stale(&dir, true).unwrap();
        remove_stale(&file, false).unwrap();
        assert!(!dir.exists() && !file.exists());
        remove_stale(&dir, true).unwrap();
        remove_stale(&file, false).unwrap();
        // A directory where a file is expected is a real failure, not "already gone".
        fs::create_dir_all(&file).unwrap();
        assert!(remove_stale(&file, false).is_err());
    }

    #[test]
    fn relative_plugin_paths_resolve_against_the_workspace() {
        let root = Path::new("/ws");
        let opts = ["-Xplugin:tools/a.jar,/abs/b.jar".to_string(), "-deprecation".to_string()];
        assert_eq!(absolute_plugins(root, &opts), ["-Xplugin:/ws/tools/a.jar,/abs/b.jar", "-deprecation"]);
        // One plugin whose classpath has two entries.
        let sep = if cfg!(windows) { ";" } else { ":" };
        let opts = [format!("-Xplugin:tools/p.jar{sep}tools/support.jar,c.jar")];
        assert_eq!(
            absolute_plugins(root, &opts),
            [format!("-Xplugin:/ws/tools/p.jar{sep}/ws/tools/support.jar,/ws/c.jar")]
        );
    }

    #[test]
    fn portable_paths_and_scalac_options_normalize_workspace_roots() {
        let root_a = Path::new("/tmp/wt-a");
        let root_b = Path::new("/tmp/wt-b");
        assert_eq!(portable_path(root_a, root_a), "${WS}");
        assert_eq!(portable_path(root_a, &root_a.join("src/Main.scala")), "${WS}/src/Main.scala");
        assert_eq!(portable_path(root_a, Path::new("/cache/lib.jar")), "/cache/lib.jar");

        let opts_a = vec![
            format!("-Xplugin:{}/tools/p.jar,/cache/ext.jar", root_a.display()),
            "-deprecation".to_string(),
            "-Xsemanticdb".to_string(),
            "-sourceroot".to_string(),
            root_a.display().to_string(),
            "-semanticdb-target".to_string(),
            format!("{}/.scpm/out/app@jvm-3/classes", root_a.display()),
            format!("-P:semanticdb:sourceroot:{}", root_a.display()),
            format!("-P:semanticdb:targetroot:{}/.scpm/out/app@jvm-2.13/classes", root_a.display()),
        ];
        let opts_b = vec![
            format!("-Xplugin:{}/tools/p.jar,/cache/ext.jar", root_b.display()),
            "-deprecation".to_string(),
            "-Xsemanticdb".to_string(),
            "-sourceroot".to_string(),
            root_b.display().to_string(),
            "-semanticdb-target".to_string(),
            format!("{}/.scpm/out/app@jvm-3/classes", root_b.display()),
            format!("-P:semanticdb:sourceroot:{}", root_b.display()),
            format!("-P:semanticdb:targetroot:{}/.scpm/out/app@jvm-2.13/classes", root_b.display()),
        ];

        assert_eq!(portable_scalac_options(root_a, &opts_a), portable_scalac_options(root_b, &opts_b));
        assert_eq!(
            portable_scalac_options(root_a, &opts_a),
            vec![
                "-Xplugin:${WS}/tools/p.jar,/cache/ext.jar",
                "-deprecation",
                "-Xsemanticdb",
                "-sourceroot",
                "${WS}",
                "-semanticdb-target",
                "${WS}/.scpm/out/app@jvm-3/classes",
                "-P:semanticdb:sourceroot:${WS}",
                "-P:semanticdb:targetroot:${WS}/.scpm/out/app@jvm-2.13/classes",
            ]
        );
    }

    #[test]
    fn portable_javac_options_and_workspace_plugin_hashes_detect_content_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("wt-a");
        let root_b = tmp.path().join("wt-b");
        fs::create_dir_all(root_a.join("tools")).unwrap();
        fs::create_dir_all(root_b.join("tools")).unwrap();

        let sep = if cfg!(windows) { ";" } else { ":" };
        let j_a = vec![
            "-processorpath".to_string(),
            format!("{}/tools/proc.jar{sep}/cache/ext.jar", root_a.display()),
            format!("--processor-path={}/tools/p2.jar", root_a.display()),
            "-s".to_string(),
            format!("{}/gen", root_a.display()),
            "-parameters".to_string(),
        ];
        let j_b = vec![
            "-processorpath".to_string(),
            format!("{}/tools/proc.jar{sep}/cache/ext.jar", root_b.display()),
            format!("--processor-path={}/tools/p2.jar", root_b.display()),
            "-s".to_string(),
            format!("{}/gen", root_b.display()),
            "-parameters".to_string(),
        ];
        assert_eq!(portable_javac_options(&root_a, &j_a), portable_javac_options(&root_b, &j_b));
        assert_eq!(
            portable_javac_options(&root_a, &j_a),
            vec![
                "-processorpath",
                "${WS}/tools/proc.jar:/cache/ext.jar".replace(':', sep).as_str(),
                "--processor-path=${WS}/tools/p2.jar",
                "-s",
                "${WS}/gen",
                "-parameters",
            ]
        );

        let plugin_a = root_a.join("tools/plugin.jar");
        let plugin_b = root_b.join("tools/plugin.jar");
        let proc_a = root_a.join("tools/proc.jar");
        let proc_b = root_b.join("tools/proc.jar");
        fs::write(&plugin_a, b"plugin-v1").unwrap();
        fs::write(&plugin_b, b"plugin-v1").unwrap();
        fs::write(&proc_a, b"proc-v1").unwrap();
        fs::write(&proc_b, b"proc-v1").unwrap();

        let hash_for = |root: &Path, plugin: &Path, proc_jar: &Path| -> String {
            let mut h = Sha256::new();
            let scalac = vec![format!("-Xplugin:{}", plugin.display())];
            let javac = vec!["-processorpath".to_string(), proc_jar.display().to_string()];
            hash_workspace_option_paths(&mut h, root, &scalac, &javac).unwrap();
            fetch::hex(&h.finalize())
        };

        let h_a1 = hash_for(&root_a, &plugin_a, &proc_a);
        let h_b1 = hash_for(&root_b, &plugin_b, &proc_b);
        assert_eq!(h_a1, h_b1, "identical workspace-local plugin/processor jars must produce identical hashes");

        fs::write(&plugin_b, b"plugin-v2").unwrap();
        let h_b2 = hash_for(&root_b, &plugin_b, &proc_b);
        assert_ne!(h_a1, h_b2, "changing workspace-local plugin content must change the hash");

        fs::write(&plugin_b, b"plugin-v1").unwrap();
        fs::write(&proc_b, b"proc-v2").unwrap();
        let h_b3 = hash_for(&root_b, &plugin_b, &proc_b);
        assert_ne!(h_a1, h_b3, "changing workspace-local processor jar content must change the hash");
    }

    #[test]
    fn workspace_javac_wildcards_and_system_images_invalidate_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::create_dir_all(root.join("jdk/release_dir")).unwrap();
        fs::write(root.join("lib/a.jar"), b"jar-a-v1").unwrap();
        fs::write(root.join("lib/notes.txt"), b"ignored").unwrap();
        fs::write(root.join("jdk/release"), b"JAVA_VERSION=25\n").unwrap();

        let hash_opts = |javac: Vec<String>| -> String {
            let mut h = Sha256::new();
            hash_workspace_option_paths(&mut h, root, &[], &javac).unwrap();
            fetch::hex(&h.finalize())
        };

        let cp_opts = || vec!["-cp".to_string(), format!("{}/lib/*", root.display())];
        let h1 = hash_opts(cp_opts());
        // Non-jar file changes in lib/ do not affect `lib/*`.
        fs::write(root.join("lib/notes.txt"), b"changed").unwrap();
        assert_eq!(hash_opts(cp_opts()), h1);
        // Modifying, adding, or removing a jar changes the hash.
        fs::write(root.join("lib/a.jar"), b"jar-a-v2").unwrap();
        let h2 = hash_opts(cp_opts());
        assert_ne!(h1, h2);
        fs::write(root.join("lib/b.JAR"), b"jar-b").unwrap();
        let h3 = hash_opts(cp_opts());
        assert_ne!(h2, h3);
        fs::remove_file(root.join("lib/b.JAR")).unwrap();
        assert_eq!(hash_opts(cp_opts()), h2);

        // `--system <dir>` and `--system=<dir>` hash the workspace-local JDK image contents.
        let sys_space = vec!["--system".to_string(), root.join("jdk").display().to_string()];
        let sys_eq = vec![format!("--system={}", root.join("jdk").display())];
        let s1 = hash_opts(sys_space.clone());
        assert_eq!(hash_opts(sys_eq.clone()), s1);
        fs::write(root.join("jdk/release"), b"JAVA_VERSION=25.0.1\n").unwrap();
        assert_ne!(hash_opts(sys_space), s1);
    }
}
