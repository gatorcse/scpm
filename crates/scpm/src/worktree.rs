//! `scpm worktree add` and `scpm worktree prune` (design §7).
//!
//! Creates git worktrees with copy-on-write seeding of `.scpm/out/` (portable Zinc analyses,
//! compiled classes, and fingerprints) from the nearest sibling worktree, and prunes stale
//! worktree metadata and daemon workspace registrations.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fetch;

#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Command(String),
}

#[derive(Debug, Clone)]
pub struct AddOptions {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub new_branch: Option<String>,
    pub force_branch: Option<String>,
    pub detach: bool,
    pub no_seed: bool,
    pub from: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeedMode {
    Cow,
    Copy,
    None,
}

impl std::fmt::Display for SeedMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SeedMode::Cow => f.write_str("cow"),
            SeedMode::Copy => f.write_str("copy"),
            SeedMode::None => f.write_str("none"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeedReport {
    pub mode: SeedMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    pub files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddReport {
    pub worktree: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub commit: String,
    pub seed: SeedReport,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PruneOptions {
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub dry_run: bool,
    pub git_pruned: Vec<String>,
    pub metadata_removed: Vec<String>,
    pub daemon_workspaces_removed: Vec<String>,
    pub live_worktrees: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitWorktree {
    path: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    bare: bool,
    prunable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorktreeMetadata {
    worktree: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seeded_from: Option<PathBuf>,
    mode: SeedMode,
    created_at: u64,
}

/// Runs `git worktree add` and copy-on-write seeds `.scpm/out/` from the nearest existing
/// worktree (unless `--no-seed`).
pub fn add(start: &Path, opts: &AddOptions) -> Result<AddReport, WorktreeError> {
    let start_canon =
        canonical_clean(start).map_err(|e| WorktreeError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let current_wt = git_toplevel(&start_canon)?;
    let common_dir = git_common_dir(&start_canon)?;
    let existing = git_worktrees(&start_canon)?;

    // Validate `--from` before creating the new worktree so errors leave the repo untouched.
    let explicit_from = match &opts.from {
        Some(from) => {
            let resolved = if from.is_absolute() { from.clone() } else { start_canon.join(from) };
            if !resolved.is_dir() {
                return Err(WorktreeError::Usage(format!("--from `{}` is not an existing directory", from.display())));
            }
            Some(canonical_clean(&resolved).unwrap_or(resolved))
        }
        None => None,
    };

    // Determine workspace subpath relative to the git worktree root (usually empty).
    let rel_ws = workspace_subpath(&start_canon, &current_wt);

    // Resolve target path relative to `start`.
    let target_path = if opts.path.is_absolute() { opts.path.clone() } else { start_canon.join(&opts.path) };

    // Invoke `git worktree add`.
    let mut git_args: Vec<std::ffi::OsString> = vec!["worktree".into(), "add".into()];
    if let Some(b) = &opts.new_branch {
        git_args.push("-b".into());
        git_args.push(b.into());
    }
    if let Some(b) = &opts.force_branch {
        git_args.push("-B".into());
        git_args.push(b.into());
    }
    if opts.detach {
        git_args.push("--detach".into());
    }
    git_args.push("--".into());
    git_args.push(target_path.as_os_str().to_os_string());
    if let Some(branch) = &opts.branch {
        git_args.push(branch.into());
    }
    run_git(&start_canon, &git_args)?;

    let new_wt = canonical_clean(&target_path).unwrap_or(target_path);
    let commit = git_output(&new_wt, &["rev-parse", "HEAD"])?.trim().to_string();
    let branch = git_current_branch(&new_wt);

    let seed = if opts.no_seed {
        SeedReport { mode: SeedMode::None, source: None, files: 0 }
    } else {
        match seed_from_best_source(&new_wt, &commit, &current_wt, &rel_ws, &existing, explicit_from.as_deref()) {
            Ok(seed) => seed,
            Err(err) => {
                if let Some(rollback_err) =
                    rollback_worktree(&start_canon, &new_wt, &commit, opts.new_branch.as_deref())
                {
                    return Err(WorktreeError::Command(format!(
                        "{err} (also failed to roll back worktree {}: {rollback_err})",
                        new_wt.display()
                    )));
                }
                return Err(err);
            }
        }
    };

    record_metadata(&common_dir, &new_wt, &seed);

    Ok(AddReport { worktree: new_wt, branch, commit, seed })
}

fn seed_from_best_source(
    new_wt: &Path,
    commit: &str,
    current_wt: &Path,
    rel_ws: &Path,
    existing: &[GitWorktree],
    explicit_from: Option<&Path>,
) -> Result<SeedReport, WorktreeError> {
    let source = choose_seed_source(new_wt, commit, current_wt, rel_ws, existing, explicit_from);
    match source {
        Some((source_wt, src_out)) => {
            let source_ws_root = src_out.parent().and_then(Path::parent).unwrap_or(&source_wt);
            let _source_lock = crate::compile::workspace_lock(source_ws_root)
                .map_err(|e| WorktreeError::Command(format!("locking source workspace: {e}")))?;
            let dst_out = out_dir_for(new_wt, rel_ws);
            let (mode, files) = seed_out_dir(&src_out, &dst_out)?;
            Ok(SeedReport { mode, source: (files > 0).then_some(source_wt), files })
        }
        None => Ok(SeedReport { mode: SeedMode::None, source: None, files: 0 }),
    }
}

fn rollback_worktree(
    repo_dir: &Path,
    new_wt: &Path,
    initial_commit: &str,
    created_branch: Option<&str>,
) -> Option<String> {
    let head = match git_output(new_wt, &["rev-parse", "HEAD"]) {
        Ok(h) => h.trim().to_string(),
        Err(e) => return Some(format!("could not verify worktree HEAD before rollback: {e}")),
    };
    let status = match git_output(new_wt, &["status", "--porcelain", "--untracked-files=all"]) {
        Ok(s) => s,
        Err(e) => return Some(format!("could not verify worktree status before rollback: {e}")),
    };
    if head != initial_commit || !status.trim().is_empty() {
        return Some("worktree was modified concurrently and was left in place".into());
    }
    let args: Vec<std::ffi::OsString> =
        vec!["worktree".into(), "remove".into(), "--".into(), new_wt.as_os_str().to_os_string()];
    if let Err(e) = run_git(repo_dir, &args) {
        return Some(e.to_string());
    }
    if let Some(branch) = created_branch {
        let ref_name = format!("refs/heads/{branch}");
        let branch_args: Vec<std::ffi::OsString> =
            vec!["update-ref".into(), "-d".into(), ref_name.into(), initial_commit.into()];
        let _ = run_git(repo_dir, &branch_args);
    }
    None
}

/// Runs `git worktree prune` and cleans stale scpm worktree metadata and daemon workspace
/// registrations no longer referenced by any live git worktree.
pub fn prune(start: &Path, opts: PruneOptions) -> Result<PruneReport, WorktreeError> {
    let start_canon =
        canonical_clean(start).map_err(|e| WorktreeError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let common_dir = git_common_dir(&start_canon)?;

    let mut args: Vec<std::ffi::OsString> = vec!["worktree".into(), "prune".into(), "--verbose".into()];
    if opts.dry_run {
        args.push("--dry-run".into());
    }
    let git_out = run_git_capture(&start_canon, &args)?;
    let git_pruned: Vec<String> = git_out
        .stderr
        .lines()
        .chain(git_out.stdout.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();

    let worktrees = git_worktrees(&start_canon)?;
    let live_worktrees: Vec<PathBuf> = worktrees
        .into_iter()
        .filter(|w| !w.prunable && matches!(w.path.try_exists(), Ok(true)))
        .map(|w| canonical_clean(&w.path).unwrap_or(w.path))
        .collect();
    let live_set: BTreeSet<PathBuf> = live_worktrees.iter().cloned().collect();

    let metadata_removed = prune_metadata(&common_dir, &live_set, opts.dry_run);
    let daemon_prune = crate::daemon::prune_workspaces(opts.dry_run);

    Ok(PruneReport {
        dry_run: opts.dry_run,
        git_pruned,
        metadata_removed,
        daemon_workspaces_removed: daemon_prune.removed,
        live_worktrees,
        warnings: daemon_prune.warnings,
    })
}

/// Renders a human-readable summary of `scpm worktree add`.
pub fn render_add(report: &AddReport) -> String {
    let short_commit = &report.commit[..report.commit.len().min(10)];
    let head_desc = match &report.branch {
        Some(b) => format!("branch {b}, commit {short_commit}"),
        None => format!("detached at {short_commit}"),
    };
    let mut out = format!("Created worktree {} ({head_desc})\n", report.worktree.display());
    match (&report.seed.mode, &report.seed.source) {
        (SeedMode::None, _) => {
            out.push_str("Seeding: none (no build outputs seeded)\n");
        }
        (mode, Some(src)) => {
            out.push_str(&format!(
                "Seeded .scpm/out from {} ({mode}, {} file{})\n",
                src.display(),
                report.seed.files,
                if report.seed.files == 1 { "" } else { "s" }
            ));
        }
        (mode, None) => {
            out.push_str(&format!("Seeding: {mode} ({} files)\n", report.seed.files));
        }
    }
    out
}

/// Renders a human-readable summary of `scpm worktree prune`.
pub fn render_prune(report: &PruneReport) -> String {
    let mut out = String::new();
    let verb = if report.dry_run { "Would prune" } else { "Pruned" };
    if report.git_pruned.is_empty() && report.metadata_removed.is_empty() && report.daemon_workspaces_removed.is_empty()
    {
        out.push_str(if report.dry_run { "Nothing to prune (dry run)\n" } else { "Nothing to prune\n" });
        return out;
    }
    for line in &report.git_pruned {
        out.push_str(&format!("git: {line}\n"));
    }
    if !report.metadata_removed.is_empty() {
        out.push_str(&format!(
            "{verb} {} stale worktree metadata entr{}\n",
            report.metadata_removed.len(),
            if report.metadata_removed.len() == 1 { "y" } else { "ies" }
        ));
        for m in &report.metadata_removed {
            out.push_str(&format!("  - {m}\n"));
        }
    }
    if !report.daemon_workspaces_removed.is_empty() {
        out.push_str(&format!(
            "{verb} {} stale daemon workspace registration{}\n",
            report.daemon_workspaces_removed.len(),
            if report.daemon_workspaces_removed.len() == 1 { "" } else { "s" }
        ));
        for ws in &report.daemon_workspaces_removed {
            out.push_str(&format!("  - {ws}\n"));
        }
    }
    out
}

// -----------------------------------------------------------------------------------------------
// Git helpers

struct CapturedGit {
    stdout: String,
    stderr: String,
}

fn run_git_capture(dir: &Path, args: &[std::ffi::OsString]) -> Result<CapturedGit, WorktreeError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| WorktreeError::Command(format!("failed to run `git`: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let msg = stderr.trim();
        let fallback = stdout.trim();
        let detail = if !msg.is_empty() { msg } else { fallback };
        return Err(WorktreeError::Command(format!("git failed: {detail}")));
    }
    Ok(CapturedGit { stdout, stderr })
}

fn run_git(dir: &Path, args: &[std::ffi::OsString]) -> Result<String, WorktreeError> {
    Ok(run_git_capture(dir, args)?.stdout)
}

fn git_output(dir: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    let os_args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
    run_git(dir, &os_args)
}

fn git_toplevel(dir: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = git_output(dir, &["rev-parse", "--show-toplevel"])?;
    let path = PathBuf::from(raw.trim());
    Ok(canonical_clean(&path).unwrap_or(path))
}

fn git_common_dir(dir: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = git_output(dir, &["rev-parse", "--git-common-dir"])?;
    let p = PathBuf::from(raw.trim());
    let resolved = if p.is_absolute() { p } else { dir.join(p) };
    Ok(canonical_clean(&resolved).unwrap_or(resolved))
}

fn git_current_branch(dir: &Path) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(["symbolic-ref", "--short", "HEAD"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn git_worktrees(dir: &Path) -> Result<Vec<GitWorktree>, WorktreeError> {
    let raw = git_output(dir, &["worktree", "list", "--porcelain"])?;
    Ok(parse_worktree_porcelain(&raw))
}

/// Parses `git worktree list --porcelain` output into structured entries.
fn parse_worktree_porcelain(text: &str) -> Vec<GitWorktree> {
    let mut out = Vec::new();
    let mut current: Option<GitWorktree> = None;
    for line in text.lines() {
        if line.is_empty() {
            if let Some(wt) = current.take() {
                out.push(wt);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(wt) = current.take() {
                out.push(wt);
            }
            current =
                Some(GitWorktree { path: PathBuf::from(path), head: None, branch: None, bare: false, prunable: false });
        } else if let Some(wt) = current.as_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                wt.head = Some(head.trim().to_string());
            } else if let Some(branch) = line.strip_prefix("branch ") {
                let short = branch.trim().strip_prefix("refs/heads/").unwrap_or(branch.trim());
                wt.branch = Some(short.to_string());
            } else if line == "bare" {
                wt.bare = true;
            } else if line == "prunable" || line.starts_with("prunable ") {
                wt.prunable = true;
            }
        }
    }
    if let Some(wt) = current {
        out.push(wt);
    }
    out
}

/// Symmetric commit distance between `a` and `b` via their merge-base.
fn git_commit_distance(repo_dir: &Path, a: &str, b: &str) -> Option<u64> {
    if a == b {
        return Some(0);
    }
    let base = git_output(repo_dir, &["merge-base", a, b]).ok()?;
    let base = base.trim();
    if base.is_empty() {
        return None;
    }
    let left: u64 =
        git_output(repo_dir, &["rev-list", "--count", &format!("{base}..{a}")]).ok()?.trim().parse().ok()?;
    let right: u64 =
        git_output(repo_dir, &["rev-list", "--count", &format!("{base}..{b}")]).ok()?.trim().parse().ok()?;
    Some(left.saturating_add(right))
}

// -----------------------------------------------------------------------------------------------
// Seed source selection

fn workspace_subpath(start: &Path, git_root: &Path) -> PathBuf {
    if let Ok((ws_root, _)) = crate::workspace::find_root(start) {
        let ws_clean = without_verbatim_prefix(ws_root);
        if let Ok(rel) = ws_clean.strip_prefix(git_root) {
            return rel.to_path_buf();
        }
    }
    PathBuf::new()
}

fn out_dir_for(wt_root: &Path, rel_ws: &Path) -> PathBuf {
    let base = if rel_ws.as_os_str().is_empty() { wt_root.to_path_buf() } else { wt_root.join(rel_ws) };
    base.join(".scpm").join("out")
}

/// Picks `(source_worktree_root, source_out_dir)` to seed from.
fn choose_seed_source(
    new_wt: &Path,
    new_commit: &str,
    current_wt: &Path,
    rel_ws: &Path,
    existing: &[GitWorktree],
    explicit_from: Option<&Path>,
) -> Option<(PathBuf, PathBuf)> {
    if let Some(from) = explicit_from {
        let out_with_rel = out_dir_for(from, rel_ws);
        if has_seedable_outputs(&out_with_rel) {
            return Some((from.to_path_buf(), out_with_rel));
        }
        let direct_out = from.join(".scpm").join("out");
        if has_seedable_outputs(&direct_out) {
            return Some((from.to_path_buf(), direct_out));
        }
        return None;
    }

    let mut candidates: Vec<(u64, bool, PathBuf, PathBuf)> = Vec::new();
    for wt in existing {
        if wt.bare || wt.prunable {
            continue;
        }
        let wt_path = canonical_clean(&wt.path).unwrap_or_else(|_| wt.path.clone());
        if wt_path == new_wt {
            continue;
        }
        let out_dir = out_dir_for(&wt_path, rel_ws);
        if !has_seedable_outputs(&out_dir) {
            continue;
        }
        let distance =
            wt.head.as_deref().and_then(|head| git_commit_distance(new_wt, new_commit, head)).unwrap_or(u64::MAX);
        let not_current = wt_path != current_wt;
        candidates.push((distance, not_current, wt_path, out_dir));
    }
    candidates.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    candidates.into_iter().next().map(|(_, _, wt, out)| (wt, out))
}

fn should_skip_entry(name: &std::ffi::OsStr) -> bool {
    let Some(s) = name.to_str() else { return false };
    s == ".lock"
        || s == ".scpm-invalid"
        || s.starts_with(".scpm-backup-")
        || s.starts_with(".scpm-clean-")
        || (s.starts_with(".test-classes.") && s.ends_with(".tmp"))
}

/// Returns true if `dir` exists and contains at least one seedable file.
fn has_seedable_outputs(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    for entry in entries.flatten() {
        if should_skip_entry(&entry.file_name()) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_file() {
            return true;
        }
        if ft.is_dir() && has_seedable_outputs(&entry.path()) {
            return true;
        }
    }
    false
}

// -----------------------------------------------------------------------------------------------
// Copy-on-write cloning with clean fallback and mtime preservation

/// Clones `.scpm/out/` from `src_out` into `dst_out`, using copy-on-write where supported and
/// falling back to a metadata-preserving copy otherwise.
///
/// Clones into a sibling staging directory under `dst_out`'s parent first and atomically renames
/// it into `dst_out` only after the entire tree copy succeeds, removing the staged directory on
/// any failure so incomplete outputs are never left at `.scpm/out`.
pub fn seed_out_dir(src_out: &Path, dst_out: &Path) -> Result<(SeedMode, usize), WorktreeError> {
    let parent = match dst_out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => {
            return Err(WorktreeError::Command(format!("invalid destination path {}", dst_out.display())));
        }
    };
    fs::create_dir_all(parent)
        .map_err(|e| WorktreeError::Command(format!("cannot create {}: {e}", parent.display())))?;
    let staging = tempfile::Builder::new()
        .prefix(".out-seed-")
        .tempdir_in(parent)
        .map_err(|e| WorktreeError::Command(format!("cannot create staging directory in {}: {e}", parent.display())))?;

    let mut stats = CloneStats::default();
    if let Err(e) = clone_tree(src_out, staging.path(), &mut stats) {
        drop(staging);
        let _ = fs::remove_dir(parent);
        return Err(e);
    }
    if stats.files == 0 {
        drop(staging);
        let _ = fs::remove_dir(parent);
        return Ok((SeedMode::None, 0));
    }

    let staging_path = staging.keep();
    if let Err(e) = fs::rename(&staging_path, dst_out) {
        let _ = fs::remove_dir_all(&staging_path);
        let _ = fs::remove_dir(parent);
        return Err(WorktreeError::Command(format!("cannot publish seeded outputs to {}: {e}", dst_out.display())));
    }

    let mode = if stats.used_copy { SeedMode::Copy } else { SeedMode::Cow };
    Ok((mode, stats.files))
}

#[derive(Default)]
struct CloneStats {
    files: usize,
    used_copy: bool,
}

fn clone_tree(src: &Path, dst: &Path, stats: &mut CloneStats) -> Result<(), WorktreeError> {
    let entries = fs::read_dir(src).map_err(|e| WorktreeError::Command(format!("reading {}: {e}", src.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| WorktreeError::Command(format!("reading {}: {e}", src.display())))?;
        let name = entry.file_name();
        if should_skip_entry(&name) {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let ft = entry.file_type().map_err(|e| WorktreeError::Command(format!("stat {}: {e}", src_path.display())))?;
        if ft.is_dir() {
            fs::create_dir_all(&dst_path)
                .map_err(|e| WorktreeError::Command(format!("creating {}: {e}", dst_path.display())))?;
            clone_tree(&src_path, &dst_path, stats)?;
        } else if ft.is_file() {
            let cow = clone_or_copy_file(&src_path, &dst_path).map_err(|e| {
                WorktreeError::Command(format!("cloning {} to {}: {e}", src_path.display(), dst_path.display()))
            })?;
            if !cow {
                stats.used_copy = true;
            }
            stats.files += 1;
        } else if ft.is_symlink() {
            let target = fs::read_link(&src_path)
                .map_err(|e| WorktreeError::Command(format!("reading symlink {}: {e}", src_path.display())))?;
            create_symlink(&target, src, &dst_path)
                .map_err(|e| WorktreeError::Command(format!("creating symlink {}: {e}", dst_path.display())))?;
            stats.files += 1;
        }
    }
    Ok(())
}

/// Clones a single regular file using OS CoW primitives where available, falling back cleanly
/// to a regular copy that preserves file modification time (required for Zinc product stamps).
/// Returns `Ok(true)` if CoW succeeded, `Ok(false)` if copied.
#[cfg(target_os = "macos")]
fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
    }

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains NUL"))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "destination path contains NUL"))?;

    // SAFETY: `src_c` and `dst_c` are valid NUL-terminated C strings; flags = 0 uses defaults
    // (preserving mtime and permissions atomically on APFS).
    let rc = unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if is_cow_unsupported(&err) {
        copy_preserving_metadata(src, dst)?;
        return Ok(false);
    }
    Err(err)
}

#[cfg(target_os = "linux")]
fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    // `_IOW(0x94, 9, int)` from `<linux/fs.h>`.
    const FICLONE: libc::Ioctl = 0x4004_9409 as libc::Ioctl;

    let mut src_file = fs::File::open(src)?;
    let meta = src_file.metadata()?;
    let mut dst_file = fs::OpenOptions::new().write(true).create_new(true).open(dst)?;

    // SAFETY: both descriptors are valid open files for the duration of the ioctl call.
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
    if rc == 0 {
        if let Ok(mtime) = meta.modified() {
            let _ = dst_file.set_modified(mtime);
        }
        let _ = dst_file.set_permissions(meta.permissions());
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if is_cow_unsupported(&err) {
        if let Err(copy_err) = io::copy(&mut src_file, &mut dst_file) {
            drop(dst_file);
            let _ = fs::remove_file(dst);
            return Err(copy_err);
        }
        if let Ok(mtime) = meta.modified() {
            let _ = dst_file.set_modified(mtime);
        }
        let _ = dst_file.set_permissions(meta.permissions());
        return Ok(false);
    }
    drop(dst_file);
    let _ = fs::remove_file(dst);
    Err(err)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<bool> {
    copy_preserving_metadata(src, dst)?;
    Ok(false)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(unreachable_patterns)] // On Linux, ENOTSUP == EOPNOTSUPP; on macOS they are distinct.
fn is_cow_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOSYS | libc::ENOTTY)
    )
}

#[cfg(not(target_os = "linux"))]
fn copy_preserving_metadata(src: &Path, dst: &Path) -> io::Result<()> {
    let mut src_file = fs::File::open(src)?;
    let meta = src_file.metadata()?;
    let mut dst_file = fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
    if let Err(copy_err) = io::copy(&mut src_file, &mut dst_file) {
        drop(dst_file);
        let _ = fs::remove_file(dst);
        return Err(copy_err);
    }
    // Apply mtime before permissions so read-only files don't block timestamp updates.
    if let Ok(mtime) = meta.modified() {
        let _ = dst_file.set_modified(mtime);
    }
    let _ = dst_file.set_permissions(meta.permissions());
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &Path, _src_parent: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dst)
}

#[cfg(not(unix))]
fn create_symlink(target: &Path, src_parent: &Path, dst: &Path) -> io::Result<()> {
    // Resolve relative targets against the source symlink's parent rather than process cwd.
    let resolved = if target.is_absolute() { target.to_path_buf() } else { src_parent.join(target) };
    if resolved.is_dir() {
        std::os::windows::fs::symlink_dir(target, dst)
    } else {
        std::os::windows::fs::symlink_file(target, dst)
    }
}

// -----------------------------------------------------------------------------------------------
// Worktree metadata & pruning

fn metadata_dir(common_dir: &Path) -> PathBuf {
    common_dir.join("scpm").join("worktrees")
}

fn metadata_file_name(wt_path: &Path) -> String {
    let digest = Sha256::digest(wt_path.to_string_lossy().as_bytes());
    format!("{}.json", &fetch::hex(&digest)[..16])
}

fn record_metadata(common_dir: &Path, wt_path: &Path, seed: &SeedReport) {
    let dir = metadata_dir(common_dir);
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let created_at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let meta = WorktreeMetadata {
        worktree: wt_path.to_path_buf(),
        seeded_from: seed.source.clone(),
        mode: seed.mode,
        created_at,
    };
    let path = dir.join(metadata_file_name(wt_path));
    if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
        let _ = fs::write(path, bytes);
    }
}

fn prune_metadata(common_dir: &Path, live_set: &BTreeSet<PathBuf>, dry_run: bool) -> Vec<String> {
    let dir = metadata_dir(common_dir);
    let Ok(entries) = fs::read_dir(&dir) else { return Vec::new() };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let stale_label = match fs::read(&path).ok().and_then(|b| serde_json::from_slice::<WorktreeMetadata>(&b).ok()) {
            Some(meta) => match meta.worktree.try_exists() {
                Ok(false) => Some(meta.worktree.display().to_string()),
                Ok(true) => {
                    let canon = canonical_clean(&meta.worktree).unwrap_or_else(|_| meta.worktree.clone());
                    (!live_set.contains(&canon)).then(|| meta.worktree.display().to_string())
                }
                // Conservatively keep entries whose path existence cannot be checked right now.
                Err(_) => None,
            },
            // Corrupt/unreadable metadata entry is stale too.
            None => Some(path.display().to_string()),
        };
        if let Some(label) = stale_label {
            if !dry_run {
                let _ = fs::remove_file(&path);
            }
            removed.push(label);
        }
    }
    removed.sort();
    removed
}

/// Canonicalizes `path` while stripping Windows `\\?\` verbatim prefixes so paths stay clean
/// for both git and the JVM.
fn canonical_clean(path: &Path) -> io::Result<PathBuf> {
    let p = path.canonicalize()?;
    Ok(without_verbatim_prefix(p))
}

fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    if cfg!(windows)
        && let Some(plain) = path.to_str().and_then(strip_verbatim_drive)
    {
        return PathBuf::from(plain);
    }
    path
}

fn strip_verbatim_drive(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(r"\\?\")?;
    let b = rest.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\').then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_worktree_porcelain() {
        let sample = "\
worktree /repo/main
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /repo/with space
HEAD 2222222222222222222222222222222222222222
detached

worktree /repo/gone
HEAD 3333333333333333333333333333333333333333
branch refs/heads/old
prunable gitdir file points to non-existent location

worktree /repo/bare.git
bare
";
        let list = parse_worktree_porcelain(sample);
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].path, PathBuf::from("/repo/main"));
        assert_eq!(list[0].branch.as_deref(), Some("main"));
        assert!(!list[0].bare && !list[0].prunable);
        assert_eq!(list[1].path, PathBuf::from("/repo/with space"));
        assert_eq!(list[1].branch, None);
        assert!(list[2].prunable);
        assert!(list[3].bare);
    }

    #[test]
    fn seed_out_dir_clones_files_skips_lock_and_preserves_mtime() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let src_out = src.path().join(".scpm").join("out");
        let dst_out = dst.path().join(".scpm").join("out");
        fs::create_dir_all(src_out.join("app@jvm-3").join("classes").join("app")).unwrap();
        fs::create_dir_all(src_out.join(".scpm-backup-123")).unwrap();
        fs::write(src_out.join(".lock"), "").unwrap();
        fs::write(src_out.join(".test-classes.123.tmp"), "").unwrap();
        fs::write(src_out.join(".scpm-backup-123").join("stale.class"), "x").unwrap();

        let class_file = src_out.join("app@jvm-3").join("classes").join("app").join("Main.class");
        let analysis_file = src_out.join("app@jvm-3").join("analysis.zip");
        fs::write(&class_file, b"bytecode").unwrap();
        fs::write(&analysis_file, b"analysis").unwrap();

        // Set a distinct older mtime and read-only permissions so preservation is observable.
        let older = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::OpenOptions::new().write(true).open(&class_file).unwrap().set_modified(older).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&class_file, fs::Permissions::from_mode(0o444)).unwrap();
        }

        let (mode, count) = seed_out_dir(&src_out, &dst_out).unwrap();
        assert_eq!(count, 2);
        assert!(matches!(mode, SeedMode::Cow | SeedMode::Copy));
        assert!(!dst_out.join(".lock").exists(), ".lock must not be cloned");
        assert!(!dst_out.join(".test-classes.123.tmp").exists(), "temp test-classes files must not be cloned");
        assert!(!dst_out.join(".scpm-backup-123").exists(), "temp backups must not be cloned");

        let dst_class = dst_out.join("app@jvm-3").join("classes").join("app").join("Main.class");
        assert_eq!(fs::read(&dst_class).unwrap(), b"bytecode");
        let dst_meta = fs::metadata(&dst_class).unwrap();
        let dst_mtime = dst_meta.modified().unwrap();
        assert_eq!(
            dst_mtime.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_700_000_000,
            "product mtime must be preserved for Zinc stamps"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(dst_meta.permissions().mode() & 0o777, 0o444);
            let _ = fs::set_permissions(&class_file, fs::Permissions::from_mode(0o644));
            let _ = fs::set_permissions(&dst_class, fs::Permissions::from_mode(0o644));
        }
        let leftover: Vec<_> = fs::read_dir(dst.path().join(".scpm"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".out-seed-"))
            .collect();
        assert!(leftover.is_empty(), "staging directories must not remain: {leftover:?}");
    }

    #[test]
    fn seed_out_dir_cleans_staging_dir_and_leaves_no_partial_out_on_failure() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let src_out = src.path().join(".scpm").join("out");
        let dst_parent = dst.path().join(".scpm");
        let dst_out = dst_parent.join("out");

        // 1. Failing clone (missing source) creates neither `dst_out` nor leftover staging dirs.
        assert!(seed_out_dir(&src_out, &dst_out).is_err());
        assert!(!dst_out.exists(), "failed seed must not create .scpm/out");
        let leftover = |parent: &Path| -> Vec<PathBuf> {
            let Ok(rd) = fs::read_dir(parent) else { return Vec::new() };
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(".out-seed-")))
                .collect()
        };
        assert!(leftover(&dst_parent).is_empty(), "staging dir must be removed on clone failure");

        // 2. Mid-clone failure (unreadable subdirectory on non-root Unix) leaves no partial `.scpm/out`
        //    and removes the staging directory.
        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;

            fs::create_dir_all(src_out.join("aaa")).unwrap();
            fs::write(src_out.join("aaa").join("ok.class"), b"partial").unwrap();
            let blocked = src_out.join("zzz-blocked");
            fs::create_dir_all(&blocked).unwrap();
            fs::write(blocked.join("secret.class"), b"secret").unwrap();
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();

            let res = seed_out_dir(&src_out, &dst_out);
            let _ = fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700));
            assert!(res.is_err(), "unreadable subdirectory must fail seeding");
            assert!(!dst_out.exists(), "mid-clone failure must not leave partial .scpm/out");
            assert!(leftover(&dst_parent).is_empty(), "staging dir must be removed after mid-clone failure");
        }

        // 3. Publish failure (non-empty `dst_out` already exists) preserves existing `dst_out`
        //    and cleans up the staging directory.
        let src2 = tempfile::tempdir().unwrap();
        let src2_out = src2.path().join(".scpm").join("out");
        fs::create_dir_all(src2_out.join("mod")).unwrap();
        fs::write(src2_out.join("mod").join("A.class"), b"new").unwrap();
        fs::create_dir_all(&dst_out).unwrap();
        fs::write(dst_out.join("existing.txt"), b"keep").unwrap();

        assert!(seed_out_dir(&src2_out, &dst_out).is_err(), "rename onto non-empty dst_out must fail");
        assert_eq!(fs::read(dst_out.join("existing.txt")).unwrap(), b"keep");
        assert!(leftover(&dst_parent).is_empty(), "staging dir must be removed on rename failure");
    }

    #[test]
    fn prune_metadata_removes_only_stale_entries_and_respects_dry_run() {
        let tmp = tempfile::tempdir().unwrap();
        let common = tmp.path().join("git-common");
        let live_wt = tmp.path().join("live-wt");
        let gone_wt = tmp.path().join("gone-wt");
        fs::create_dir_all(&live_wt).unwrap();
        let live_canon = canonical_clean(&live_wt).unwrap();

        let seed = SeedReport { mode: SeedMode::Cow, source: None, files: 1 };
        record_metadata(&common, &live_canon, &seed);
        record_metadata(&common, &gone_wt, &seed);

        let live_set = BTreeSet::from([live_canon.clone()]);
        let dry = prune_metadata(&common, &live_set, true);
        assert_eq!(dry, vec![gone_wt.display().to_string()]);
        assert_eq!(fs::read_dir(metadata_dir(&common)).unwrap().count(), 2, "dry-run must not delete");

        let real = prune_metadata(&common, &live_set, false);
        assert_eq!(real, vec![gone_wt.display().to_string()]);
        assert_eq!(fs::read_dir(metadata_dir(&common)).unwrap().count(), 1);
    }

    #[test]
    fn strips_windows_verbatim_drive_prefix() {
        assert_eq!(strip_verbatim_drive(r"\\?\C:\repo\wt"), Some(r"C:\repo\wt"));
        assert_eq!(strip_verbatim_drive(r"\\?\UNC\server\share"), None);
        assert_eq!(strip_verbatim_drive("/unix/path"), None);
    }
}
