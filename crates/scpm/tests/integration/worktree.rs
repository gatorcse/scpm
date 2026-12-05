//! Integration tests for `scpm worktree add|prune` and cross-worktree Zinc analysis portability
//! (issue #45, design §7).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use assert_cmd::Command;
use serde_json::Value;

use crate::{fixture_lock, shared_daemon, support, test_cache};

fn prerequisites() -> bool {
    use scpm::helpers::Helper;
    let has_worker = scpm::worker::helper_jar(Helper::CompileWorker).is_ok();
    let has_resolver = scpm::helpers::jars(Helper::Resolver, None).is_ok();
    let has_java = scpm::worker::java().is_ok();
    let has_git = StdCommand::new("git").arg("--version").output().is_ok_and(|o| o.status.success());
    if !(has_worker && has_resolver && has_java && has_git) {
        support::skip(
            "needs git, a JDK, the worker jar and the resolver (run `sbt \"package; resolver/stage\"` in worker/)",
        );
        return false;
    }
    true
}

fn has_git() -> bool {
    if !StdCommand::new("git").arg("--version").output().is_ok_and(|o| o.status.success()) {
        support::skip("needs git on PATH");
        return false;
    }
    true
}

fn worker_jar() -> PathBuf {
    scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).expect("checked by prerequisites()")
}

/// Private daemon directory that stops any daemon started in it on drop.
struct PrivateDaemon {
    dir: tempfile::TempDir,
}

impl PrivateDaemon {
    fn new() -> Self {
        #[cfg(unix)]
        let dir = tempfile::Builder::new().prefix("scpm-wt-").tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let dir = tempfile::Builder::new().prefix("scpm-wt-").tempdir().unwrap();
        PrivateDaemon { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for PrivateDaemon {
    fn drop(&mut self) {
        let _ = Command::cargo_bin("scpm")
            .unwrap()
            .args(["daemon", "stop", "--force"])
            .env("SCPM_DAEMON_DIR", self.dir.path())
            .env("SCPM_DAEMON_FALLBACK_DIR", self.dir.path())
            .output();
    }
}

fn scpm_shared(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", test_cache::coursier_cache())
        .env("SCPM_CONFIG", test_cache::empty_user_config())
        .env("SCPM_WORKER_JAR", worker_jar())
        .envs(shared_daemon::env())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .timeout(std::time::Duration::from_secs(300));
    cmd
}

fn scpm_with_daemon(dir: &Path, daemon_dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", test_cache::coursier_cache())
        .env("SCPM_CONFIG", test_cache::empty_user_config())
        .env("SCPM_WORKER_JAR", worker_jar())
        .env("SCPM_DAEMON_DIR", daemon_dir)
        .env("SCPM_DAEMON_FALLBACK_DIR", daemon_dir)
        .env("SCPM_DAEMON_IDLE_SECS", "120")
        .env_remove("SCPM_NO_DAEMON")
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .timeout(std::time::Duration::from_secs(300));
    cmd
}

fn scpm_plain(dir: &Path, daemon_dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("SCPM_CONFIG", test_cache::empty_user_config())
        .env("SCPM_DAEMON_DIR", daemon_dir)
        .env("SCPM_DAEMON_FALLBACK_DIR", daemon_dir)
        .env("SCPM_NO_DAEMON", "1")
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .timeout(std::time::Duration::from_secs(120));
    cmd
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "initial commit"]);
}

fn compile_json(mut cmd: Command, args: &[&str]) -> (bool, Value) {
    let out = cmd.args(["--json", "compile"]).args(args).output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "invalid json\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.success(), doc)
}

fn task_entry<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["task"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("task `{name}` not found in {doc:#}"))
}

/// Phase 0 verification: compile a multi-module workspace in worktree A, CoW-seed into worktree B
/// via `scpm worktree add`, verify:
/// 1. Compiling in worktree B without changes is a fast no-op (0 files compiled).
/// 2. Even bypassing the Rust fingerprint (forcing Zinc to read the cloned `analysis.zip` with
///    upstream modules), Zinc itself performs a 0-file no-op!
/// 3. Modifying a single leaf source file in worktree B triggers a true **incremental** compile
///    (recompiling only that 1 file, NOT all 3 source files in `app`).
#[test]
fn worktree_add_cow_seeds_and_preserves_zinc_incremental_portability() {
    if !prerequisites() {
        return;
    }
    let base = tempfile::tempdir().unwrap();
    let wt_a = base.path().join("wt-a");
    let wt_b = base.path().join("wt-b");
    fs::create_dir_all(&wt_a).unwrap();

    // Set up a multi-module workspace with 3 source files in `app` so we can distinguish an
    // incremental 1-file compile from a full 3-file recompile.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app");
    copy_dir(&fixture, &wt_a);
    let cache = test_cache::coursier_cache();
    fixture_lock::seed_lock("app", &fixture, &wt_a, &cache);

    fs::write(
        wt_a.join("modules/app/src/main/scala/app/LeafA.scala"),
        "package app\n\nobject LeafA:\n  def tag: String = \"v1\"\n",
    )
    .unwrap();
    fs::write(
        wt_a.join("modules/app/src/main/scala/app/LeafB.scala"),
        "package app\n\nobject LeafB:\n  def extra: String = \"stable\"\n",
    )
    .unwrap();
    fs::write(
        wt_a.join("modules/app/src/main/scala/app/Main.scala"),
        "package app\n\n@main def Main(args: String*): Unit =\n  println(javalib.Shout.shout(util.Greeting.hello(args.toList)) + \"|\" + LeafA.tag + \"|\" + LeafB.extra)\n",
    )
    .unwrap();
    fs::write(wt_a.join(".gitignore"), ".scpm/\n").unwrap();
    init_git_repo(&wt_a);

    // 1. Cold compile in worktree A.
    let (ok, doc_a) = compile_json(scpm_shared(&wt_a), &["app"]);
    assert!(ok, "worktree A compile failed: {doc_a:#}");
    assert_eq!(task_entry(&doc_a, "app@jvm-3#compile")["compiledSources"].as_u64(), Some(3), "{doc_a:#}");

    // 2. Create worktree B with `scpm worktree add`.
    let out = scpm_shared(&wt_a).args(["--json", "worktree", "add"]).arg(&wt_b).args(["-b", "feat"]).output().unwrap();
    assert!(
        out.status.success(),
        "worktree add failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let add_doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(add_doc["branch"].as_str(), Some("feat"), "{add_doc:#}");
    let seed_mode = add_doc["seed"]["mode"].as_str().unwrap();
    assert!(matches!(seed_mode, "cow" | "copy"), "unexpected seed mode: {add_doc:#}");
    assert!(add_doc["seed"]["files"].as_u64().unwrap() > 0, "{add_doc:#}");
    assert_eq!(PathBuf::from(add_doc["seed"]["source"].as_str().unwrap()), wt_a.canonicalize().unwrap(), "{add_doc:#}");
    assert!(!wt_b.join(".scpm/out/.lock").exists(), ".lock must not be copied");

    // 3. Compile in worktree B WITHOUT changes: fast no-op (0 files compiled).
    let (ok, doc_b_noop) = compile_json(scpm_shared(&wt_b), &["app"]);
    assert!(ok, "worktree B no-op compile failed: {doc_b_noop:#}");
    for t in doc_b_noop["tasks"].as_array().unwrap() {
        assert_eq!(t["status"].as_str(), Some("upToDate"), "expected fast upToDate in worktree B: {doc_b_noop:#}");
        assert_eq!(t["compiledSources"].as_u64(), Some(0), "{doc_b_noop:#}");
    }

    // 4. Bypass Rust's fingerprint file for `app@jvm-3` so Zinc itself must load the CoW-seeded
    //    `analysis.zip` in worktree B (including upstream modules `util@jvm-3` and `javalib@jvm`):
    //    Zinc must STILL report 0 compiled sources!
    fs::remove_file(wt_b.join(".scpm/out/app@jvm-3/fingerprint")).unwrap();
    let (ok, doc_b_zinc_noop) = compile_json(scpm_shared(&wt_b), &["app"]);
    assert!(ok, "worktree B Zinc no-op compile failed: {doc_b_zinc_noop:#}");
    assert_eq!(
        task_entry(&doc_b_zinc_noop, "app@jvm-3#compile")["compiledSources"].as_u64(),
        Some(0),
        "Zinc analysis must be portable with zero files recompiled on unchanged worktree B: {doc_b_zinc_noop:#}"
    );

    // 5. Modify a single leaf source file (`Main.scala`, which depends on `LeafA` and `LeafB`
    //    while nothing depends on `Main.scala`) in worktree B and compile:
    //    Zinc must perform an INCREMENTAL compile of ONLY that 1 file (not all 3!).
    fs::write(
        wt_b.join("modules/app/src/main/scala/app/Main.scala"),
        "package app\n\n@main def Main(args: String*): Unit =\n  println(javalib.Shout.shout(util.Greeting.hello(args.toList)) + \"|\" + LeafA.tag + \"|\" + LeafB.extra + \"|inc\")\n",
    )
    .unwrap();
    let (ok, doc_b_inc) = compile_json(scpm_shared(&wt_b), &["app"]);
    assert!(ok, "worktree B incremental compile failed: {doc_b_inc:#}");
    assert_eq!(task_entry(&doc_b_inc, "util@jvm-3#compile")["status"].as_str(), Some("upToDate"), "{doc_b_inc:#}");
    assert_eq!(task_entry(&doc_b_inc, "javalib@jvm#compile")["status"].as_str(), Some("upToDate"), "{doc_b_inc:#}");
    assert_eq!(task_entry(&doc_b_inc, "app@jvm-3#compile")["status"].as_str(), Some("ok"), "{doc_b_inc:#}");
    assert_eq!(
        task_entry(&doc_b_inc, "app@jvm-3#compile")["compiledSources"].as_u64(),
        Some(1),
        "expected incremental compile of ONLY 1 modified leaf file (not full 3-file compile): {doc_b_inc:#}"
    );

    // 6. Run the compiled app in worktree B to confirm the updated bytecode actually executes.
    let run_out = scpm_shared(&wt_b).args(["run", "app", "--", "Ada"]).output().unwrap();
    assert!(run_out.status.success(), "{}", String::from_utf8_lossy(&run_out.stderr));
    assert_eq!(String::from_utf8_lossy(&run_out.stdout), "HELLO, ADA!|v1|stable|inc\n");
}

#[test]
fn worktree_add_selects_nearest_by_commit_distance_and_supports_flags() {
    if !has_git() {
        return;
    }
    let daemon = PrivateDaemon::new();
    let base = tempfile::tempdir().unwrap();
    let wt_main = base.path().join("main");
    fs::create_dir_all(&wt_main).unwrap();
    fs::write(wt_main.join(".gitignore"), ".scpm/\n").unwrap();
    fs::write(wt_main.join("README.md"), "v1\n").unwrap();
    init_git_repo(&wt_main);

    // Create an older worktree at commit 1 and give it `.scpm/out`.
    let wt_old = base.path().join("old");
    git(&wt_main, &["worktree", "add", "-b", "old-branch", wt_old.to_str().unwrap()]);
    fs::create_dir_all(wt_old.join(".scpm/out/mod@jvm-3")).unwrap();
    fs::write(wt_old.join(".scpm/out/mod@jvm-3/origin.txt"), "from-old").unwrap();

    // Advance `main` by 2 commits and populate its `.scpm/out`.
    fs::write(wt_main.join("README.md"), "v2\n").unwrap();
    git(&wt_main, &["commit", "-am", "commit 2"]);
    fs::write(wt_main.join("README.md"), "v3\n").unwrap();
    git(&wt_main, &["commit", "-am", "commit 3"]);
    fs::create_dir_all(wt_main.join(".scpm/out/mod@jvm-3")).unwrap();
    fs::write(wt_main.join(".scpm/out/mod@jvm-3/origin.txt"), "from-main").unwrap();

    // Creating a new worktree from `old-branch` (while invoked from `wt_main`!) must prefer
    // `wt_old` (commit distance 0) over `wt_main` (commit distance 2).
    let wt_near_old = base.path().join("near-old");
    let out = scpm_plain(&wt_main, daemon.path())
        .args(["--json", "worktree", "add"])
        .arg(&wt_near_old)
        .args(["-b", "from-old-tip", "old-branch"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        PathBuf::from(doc["seed"]["source"].as_str().unwrap()),
        wt_old.canonicalize().unwrap(),
        "must pick nearest worktree by commit distance: {doc:#}"
    );
    assert_eq!(fs::read_to_string(wt_near_old.join(".scpm/out/mod@jvm-3/origin.txt")).unwrap(), "from-old");

    // `--from` overrides automatic selection.
    let wt_explicit = base.path().join("explicit");
    let out = scpm_plain(&wt_main, daemon.path())
        .args(["--json", "worktree", "add"])
        .arg(&wt_explicit)
        .args(["-b", "explicit-from", "--from"])
        .arg(&wt_old)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(PathBuf::from(doc["seed"]["source"].as_str().unwrap()), wt_old.canonicalize().unwrap());
    assert_eq!(fs::read_to_string(wt_explicit.join(".scpm/out/mod@jvm-3/origin.txt")).unwrap(), "from-old");

    // `--no-seed` skips cloning `.scpm/out`.
    let wt_noseed = base.path().join("no-seed");
    let out = scpm_plain(&wt_main, daemon.path())
        .args(["--json", "worktree", "add"])
        .arg(&wt_noseed)
        .args(["--detach", "--no-seed"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["seed"]["mode"].as_str(), Some("none"), "{doc:#}");
    assert_eq!(doc["seed"]["files"].as_u64(), Some(0));
    assert!(doc.get("branch").is_none(), "detached worktree has no branch: {doc:#}");
    assert!(!wt_noseed.join(".scpm/out").exists());
}

#[test]
fn worktree_prune_supports_dry_run_and_cleans_stale_metadata_and_daemon() {
    if !prerequisites() {
        return;
    }
    let daemon = PrivateDaemon::new();
    let base = tempfile::tempdir().unwrap();
    let wt_a = base.path().join("wt-a");
    let wt_b = base.path().join("wt-b");
    fs::create_dir_all(&wt_a).unwrap();

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app");
    copy_dir(&fixture, &wt_a);
    let cache = test_cache::coursier_cache();
    fixture_lock::seed_lock("app", &fixture, &wt_a, &cache);
    fs::write(wt_a.join(".gitignore"), ".scpm/\n").unwrap();
    init_git_repo(&wt_a);

    // Create worktree B via `scpm worktree add` (writes metadata) and compile inside it (registers
    // wt_b in the private daemon).
    let out = scpm_with_daemon(&wt_a, daemon.path())
        .args(["--json", "worktree", "add"])
        .arg(&wt_b)
        .args(["-b", "ephemeral"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let (ok, _) = compile_json(scpm_with_daemon(&wt_b, daemon.path()), &["javalib"]);
    assert!(ok);
    let wt_b_canon = wt_b.canonicalize().unwrap();

    // Remove worktree B directory directly, leaving stale git worktree admin data, scpm metadata,
    // and daemon workspace registration.
    fs::remove_dir_all(&wt_b).unwrap();

    // Dry run reports everything that would be pruned without removing it.
    let dry_out =
        scpm_with_daemon(&wt_a, daemon.path()).args(["--json", "worktree", "prune", "--dry-run"]).output().unwrap();
    assert!(dry_out.status.success(), "{}", String::from_utf8_lossy(&dry_out.stderr));
    let dry_doc: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_doc["dryRun"].as_bool(), Some(true), "{dry_doc:#}");
    assert!(!dry_doc["gitPruned"].as_array().unwrap().is_empty(), "{dry_doc:#}");
    assert!(
        dry_doc["metadataRemoved"].as_array().unwrap().iter().any(|v| v.as_str() == Some(wt_b_canon.to_str().unwrap())),
        "expected wt_b in metadataRemoved: {dry_doc:#}"
    );
    if scpm::daemon::SUPPORTED {
        assert!(
            dry_doc["daemonWorkspacesRemoved"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some(wt_b_canon.to_str().unwrap())),
            "expected wt_b in daemonWorkspacesRemoved: {dry_doc:#}"
        );
    }

    // Real prune actually removes them.
    let prune_out = scpm_with_daemon(&wt_a, daemon.path()).args(["--json", "worktree", "prune"]).output().unwrap();
    assert!(prune_out.status.success(), "{}", String::from_utf8_lossy(&prune_out.stderr));
    let prune_doc: Value = serde_json::from_slice(&prune_out.stdout).unwrap();
    assert_eq!(prune_doc["dryRun"].as_bool(), Some(false), "{prune_doc:#}");
    assert!(!prune_doc["gitPruned"].as_array().unwrap().is_empty(), "{prune_doc:#}");
    assert!(
        prune_doc["metadataRemoved"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(wt_b_canon.to_str().unwrap())),
        "{prune_doc:#}"
    );
    if scpm::daemon::SUPPORTED {
        assert!(
            prune_doc["daemonWorkspacesRemoved"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some(wt_b_canon.to_str().unwrap())),
            "expected wt_b in daemonWorkspacesRemoved: {prune_doc:#}"
        );
    }

    // Second prune is a clean no-op.
    let again_out = scpm_with_daemon(&wt_a, daemon.path()).args(["--json", "worktree", "prune"]).output().unwrap();
    assert!(again_out.status.success(), "{}", String::from_utf8_lossy(&again_out.stderr));
    let again_doc: Value = serde_json::from_slice(&again_out.stdout).unwrap();
    assert!(again_doc["gitPruned"].as_array().unwrap().is_empty(), "{again_doc:#}");
    assert!(again_doc["metadataRemoved"].as_array().unwrap().is_empty(), "{again_doc:#}");
    assert!(again_doc["daemonWorkspacesRemoved"].as_array().unwrap().is_empty(), "{again_doc:#}");
}

#[test]
fn worktree_add_waits_for_source_workspace_lock_before_seeding() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    if !has_git() {
        return;
    }
    let daemon = PrivateDaemon::new();
    let base = tempfile::tempdir().unwrap();
    let wt_main = base.path().join("main");
    let wt_next = base.path().join("next");
    fs::create_dir_all(&wt_main).unwrap();
    fs::write(wt_main.join(".gitignore"), ".scpm/\n").unwrap();
    fs::write(wt_main.join("README.md"), "v1\n").unwrap();
    init_git_repo(&wt_main);

    let mod_out = wt_main.join(".scpm").join("out").join("mod@jvm-3");
    fs::create_dir_all(&mod_out).unwrap();
    fs::write(mod_out.join("before.class"), b"before").unwrap();

    // Hold the source workspace lock to simulate an in-flight build in `wt_main`.
    let lock_guard = scpm::compile::workspace_lock(&wt_main).unwrap();

    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("scpm"))
        .arg("-C")
        .arg(&wt_main)
        .args(["--json", "worktree", "add"])
        .arg(&wt_next)
        .args(["-b", "locked-seed"])
        .env("SCPM_CONFIG", test_cache::empty_user_config())
        .env("SCPM_DAEMON_DIR", daemon.path())
        .env("SCPM_DAEMON_FALLBACK_DIR", daemon.path())
        .env("SCPM_NO_DAEMON", "1")
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdout = child.stdout.take().unwrap();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stderr_thread = std::thread::spawn(move || {
        let mut all = String::new();
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if line.contains("waiting for another scpm command in this workspace to finish") {
                let _ = tx.send(());
            }
            all.push_str(&line);
            all.push('\n');
        }
        all
    });

    // Synchronize directly on the child's lock-wait message before checking `.scpm/out` is absent.
    if rx.recv_timeout(Duration::from_secs(15)).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("scpm worktree add did not emit workspace lock-wait message in time");
    }
    assert!(
        !wt_next.join(".scpm").join("out").exists(),
        "worktree add must not publish .scpm/out while the source workspace lock is held"
    );

    // Finish the simulated build and release the lock; seeding should now include `after.class`.
    fs::write(mod_out.join("after.class"), b"after").unwrap();
    drop(lock_guard);

    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("scpm worktree add timed out after 120s");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stdout_bytes = stdout_thread.join().unwrap();
    let stderr_text = stderr_thread.join().unwrap();
    assert!(
        status.success(),
        "worktree add failed:\nstdout: {}\nstderr: {stderr_text}",
        String::from_utf8_lossy(&stdout_bytes),
    );
    assert_eq!(fs::read(wt_next.join(".scpm").join("out").join("mod@jvm-3").join("before.class")).unwrap(), b"before");
    assert_eq!(fs::read(wt_next.join(".scpm").join("out").join("mod@jvm-3").join("after.class")).unwrap(), b"after");
}

#[test]
fn worktree_add_rolls_back_worktree_when_seeding_fails() {
    if !has_git() {
        return;
    }
    let daemon = PrivateDaemon::new();
    let base = tempfile::tempdir().unwrap();
    let wt_main = base.path().join("main");
    let wt_bad = base.path().join("bad-seed");
    fs::create_dir_all(wt_main.join(".scpm/out")).unwrap();
    // Track `.scpm/out/occupied.txt` in git so `git worktree add` materializes a non-empty
    // `.scpm/out` in `wt_bad`, causing `seed_out_dir`'s directory rename to fail portably on
    // every OS and user privilege level.
    fs::write(wt_main.join(".scpm/out/occupied.txt"), b"tracked").unwrap();
    fs::write(wt_main.join("README.md"), "v1\n").unwrap();
    init_git_repo(&wt_main);

    let out = scpm_plain(&wt_main, daemon.path())
        .args(["worktree", "add"])
        .arg(&wt_bad)
        .args(["-b", "rollback-branch"])
        .output()
        .unwrap();

    assert!(!out.status.success(), "seeding failure must fail worktree add");
    assert!(!wt_bad.exists(), "failed worktree add must roll back {}", wt_bad.display());
    let wt_list = git(&wt_main, &["worktree", "list", "--porcelain"]);
    assert!(!wt_list.contains("rollback-branch"), "git worktree list should not keep rolled-back branch: {wt_list}");
    let branches = git(&wt_main, &["branch", "--list", "rollback-branch"]);
    assert!(branches.trim().is_empty(), "created branch should be cleaned up on rollback: {branches}");
}
