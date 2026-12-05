#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use serde::Serialize;
#[cfg(unix)]
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::rpc::daemon::DaemonStatus;
#[cfg(unix)]
use crate::rpc::daemon::{PruneWorkspacesResult, StopParams, StopResult};
#[cfg(unix)]
use crate::rpc::envelope::Empty;
#[cfg(unix)]
use crate::worker;
use crate::worker::{Worker, WorkerError};

#[cfg(unix)]
use super::lifecycle::{hold_unless_running, terminate, wait_gone};
#[cfg(unix)]
use super::{
    NAME, Paths, RPC_TIMEOUT, START_TIMEOUT, STOP_WAIT, daemon_env, dir, existing_dir, jvm_options, key, lock_held,
    lock_held_read_only, log_tail, peer_is_us, ps, read_info, recent_failure, resolve_executable, setup, write_new,
};

#[cfg(unix)]
enum Connect {
    /// Nothing listening (or it went away while we connected): start one.
    NotRunning,
    /// Something is listening but doesn't answer.
    Failed(WorkerError),
}

#[cfg(unix)]
fn try_connect(sock: &Path, timeout: Duration, on_event: impl Fn(Value) + Send + 'static) -> Result<Worker, Connect> {
    let stream = std::os::unix::net::UnixStream::connect(sock).map_err(|_| Connect::NotRunning)?;
    if !peer_is_us(&stream) {
        return Err(Connect::Failed(setup(sock, "served by another user")));
    }
    Worker::over_socket(NAME, stream, timeout, true, on_event).map_err(|e| match e {
        WorkerError::Exited(_) => Connect::NotRunning,
        e => Connect::Failed(e),
    })
}

/// Connects to the daemon for `classpath`, starting it if needed. Events of requests sent on
/// the returned connection go to `on_event`.
#[cfg(unix)]
pub fn connect_or_start(
    classpath: &[PathBuf],
    on_event: impl Fn(Value) + Send + Clone + 'static,
) -> Result<Worker, WorkerError> {
    use std::os::unix::process::CommandExt;

    // The daemon runs in its own directory.
    let classpath: Vec<PathBuf> =
        classpath.iter().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())).collect();
    let jvm_options = jvm_options()?;
    let key = key(&classpath, &jvm_options)?;
    let java = resolve_executable(&worker::java()?.path);
    let java_home = java.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
    let dir = dir()?;
    let p = Paths::new(&dir, &key);
    // A daemon whose worker is still starting answers `initialize` once it is up.
    let info = read_info(&p.info);
    let timeout = if info.pid.is_some() && !info.ready { START_TIMEOUT } else { RPC_TIMEOUT };
    let first = Instant::now();
    let connected = match try_connect(&p.sock, timeout, on_event.clone()) {
        // It may have started after we read its info: if it is still starting, wait for it.
        Err(Connect::Failed(WorkerError::Timeout(_)))
            if timeout < START_TIMEOUT && {
                let info = read_info(&p.info);
                info.pid.is_some() && !info.ready
            } =>
        {
            try_connect(&p.sock, START_TIMEOUT.saturating_sub(first.elapsed()), on_event.clone())
        }
        other => other,
    };
    match connected {
        Ok(w) => return Ok(w),
        Err(Connect::Failed(e)) => return Err(e),
        Err(Connect::NotRunning) => {}
    }
    if let Some(reason) = recent_failure(&p.failed) {
        return Err(WorkerError::Setup(reason));
    }
    let spawn = || -> Result<std::process::Child, WorkerError> {
        let log = worker::open_log(&p.log).map_err(|e| setup(&p.log, e))?;
        let exe = std::env::current_exe().map_err(|e| WorkerError::Setup(e.to_string()))?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["daemon", "serve", "--key", &key]);
        for entry in &classpath {
            cmd.arg("--cp").arg(entry);
        }
        for o in &jvm_options {
            cmd.arg(format!("--jvm-opt={o}"));
        }
        cmd.current_dir(&dir)
            .env_clear()
            .envs(daemon_env())
            .env("SCPM_DAEMON_DIR", &dir)
            // The exact executable the key was computed for: a relative home or a `bin/java`
            // symlinked to a differently named launcher resolve the same way in the daemon.
            .env("SCPM_JAVA", &java)
            .env("SCPM_JAVA_HOME", &java_home)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().map_err(|e| setup(&p.log, e))?)
            .stderr(log);
        // SAFETY: setsid is async-signal-safe. Its own session: no controlling terminal, so a
        // Ctrl-C or a closed terminal doesn't stop it.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().map_err(|e| WorkerError::Setup(format!("cannot start the daemon: {e}")))
    };
    // Reap it when it exits (the MCP server outlives daemons). A slow start is left to
    // finish for the next command.
    let detach = |child: Option<std::process::Child>| {
        if let Some(mut child) = child {
            std::thread::spawn(move || child.wait());
        }
    };
    let mut child = Some(spawn()?);
    let started = Instant::now();
    let mut respawned = false;
    loop {
        let remaining = START_TIMEOUT.saturating_sub(started.elapsed()).max(Duration::from_secs(1));
        match try_connect(&p.sock, remaining, on_event.clone()) {
            Ok(w) => {
                detach(child);
                return Ok(w);
            }
            Err(Connect::Failed(e)) => {
                detach(child);
                return Err(WorkerError::Setup(format!("the daemon started but did not answer: {e}")));
            }
            Err(Connect::NotRunning) => {}
        }
        if let Some(c) = child.as_mut()
            && let Ok(Some(status)) = c.try_wait()
        {
            child = None;
            if !status.success() {
                // A real failure: don't retry it for a while.
                let code = status.code().map_or_else(|| "a signal".to_string(), |c| format!("code {c}"));
                let reason =
                    format!("the daemon exited with {code}: {}\n  log: {}", log_tail(&p.log, 5), p.log.display());
                let _ = fs::remove_file(&p.failed);
                let _ = write_new(&p.failed, reason.as_bytes());
                return Err(WorkerError::Setup(reason));
            }
            // Exit 0: it lost this key's lock to another daemon, starting or stopping. If
            // that one is gone already, start once more.
            if !respawned && !lock_held(&p.lock) && !p.sock.exists() {
                child = Some(spawn()?);
                respawned = true;
            }
        }
        if child.is_none()
            && let Some(reason) = recent_failure(&p.failed)
        {
            return Err(WorkerError::Setup(reason));
        }
        if started.elapsed() >= START_TIMEOUT {
            detach(child);
            return Err(WorkerError::Setup(format!(
                "the daemon did not start within {}s; see `scpm daemon logs`",
                START_TIMEOUT.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(not(unix))]
pub fn connect_or_start(_: &[PathBuf], _: impl Fn(Value) + Send + Clone + 'static) -> Result<Worker, WorkerError> {
    Err(WorkerError::Setup("the shared daemon needs Unix sockets".into()))
}

#[cfg(unix)]
fn request_typed<P: Serialize, R: DeserializeOwned>(sock: &Path, method: &str, params: &P) -> Result<R, WorkerError> {
    // Without `initialize`: a status request doesn't count as activity.
    let stream = std::os::unix::net::UnixStream::connect(sock).map_err(|e| setup(sock, e))?;
    if !peer_is_us(&stream) {
        return Err(setup(sock, "served by another user"));
    }
    let w = Worker::over_socket(NAME, stream, RPC_TIMEOUT, false, |_| {})?;
    let r = w.request_typed_timeout(method, params, Some(RPC_TIMEOUT));
    w.shutdown();
    r
}

/// Status of every known daemon. Leftovers of daemons that are gone are removed; a daemon
/// that holds its lock but doesn't answer (starting, or hung) is listed with its `state`.
#[cfg(unix)]
pub fn list() -> Vec<DaemonStatus> {
    let Ok(dir) = dir() else { return Vec::new() };
    list_in(&dir, true)
}

/// Read-only status of every known daemon in the existing daemon directory, without creating or
/// modifying the directory, tightening permissions, or removing stale files.
#[cfg(unix)]
pub fn list_read_only() -> Vec<DaemonStatus> {
    let Some(dir) = existing_dir() else { return Vec::new() };
    list_in(&dir, false)
}

#[cfg(unix)]
fn list_in(dir: &Path, cleanup: bool) -> Vec<DaemonStatus> {
    let mut out = Vec::new();
    let keys: BTreeSet<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let ext = path.extension()?.to_str()?;
            matches!(ext, "json" | "sock" | "lock").then(|| path.file_stem()?.to_str().map(str::to_string)).flatten()
        })
        .collect();
    for key in keys {
        let p = Paths::new(dir, &key);
        match request_typed::<_, DaemonStatus>(&p.sock, "daemon/status", &Empty {}) {
            Ok(mut status) => {
                if let Some(rss) = status.worker_pid.and_then(|pid| ps(pid as u32, "rss")) {
                    status.worker_rss_kb = rss.parse::<u64>().ok();
                }
                out.push(status);
            }
            Err(e) => {
                let mut push_running = |info: super::DaemonInfo| {
                    let state = match (p.sock.exists(), info.ready) {
                        (true, _) => "unresponsive",
                        (false, true) => "stopping",
                        (false, false) => "starting",
                    };
                    out.push(DaemonStatus {
                        key: key.clone(),
                        state: state.into(),
                        pid: info.pid,
                        scpm_version: None,
                        uptime_seconds: None,
                        idle_seconds: None,
                        active_requests: None,
                        requests: None,
                        clients: None,
                        clients_total: None,
                        workspaces: None,
                        heap: None,
                        jvm_options: None,
                        worker_pid: info.worker_pid.map(u64::from),
                        worker_rss_kb: None,
                        socket: None,
                        log: None,
                        worker: None,
                        error: Some(e.to_string()),
                    });
                };
                if !cleanup {
                    if lock_held_read_only(&p.lock) {
                        push_running(read_info(&p.info));
                    }
                    continue;
                }
                let Some(_lock) = hold_unless_running(&p, push_running) else {
                    continue;
                };
                // No daemon: remove what it left behind (holding its lock, so none starts meanwhile).
                let _ = fs::remove_file(&p.sock);
                let _ = fs::remove_file(&p.info);
                // Logs of daemons gone for a week (lock files stay: a starter may have one open).
                let old = |f: &Path| {
                    fs::metadata(f)
                        .and_then(|m| m.modified())
                        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(7 * 24 * 3600)))
                };
                if old(&p.lock) && (old(&p.log) || !p.log.exists()) {
                    for f in [&p.log, &p.log.with_extension("log.1"), &p.failed] {
                        let _ = fs::remove_file(f);
                    }
                }
            }
        }
    }
    out
}

#[cfg(not(unix))]
pub fn list() -> Vec<DaemonStatus> {
    Vec::new()
}

#[cfg(not(unix))]
pub fn list_read_only() -> Vec<DaemonStatus> {
    Vec::new()
}

/// Stops every daemon; returns how many were stopped and the keys of those that did not
/// stop. A daemon with active requests gets up to 30 s to finish them unless `force`; one
/// that doesn't answer is terminated.
#[cfg(unix)]
pub fn stop_all(force: bool, notify: impl Fn(&str)) -> (usize, Vec<String>) {
    let Ok(dir) = dir() else { return (0, Vec::new()) };
    let (mut stopped, mut failed) = (0, Vec::new());
    for entry in list() {
        let key = &entry.key;
        let p = Paths::new(&dir, key);
        // The instance we are stopping: a replacement that takes the key meanwhile is left alone.
        let pid = entry.pid;
        let done = if entry.state == "running" {
            match request_typed::<_, StopResult>(&p.sock, "daemon/stop", &StopParams { force }) {
                Ok(r) => {
                    let active = r.active_requests;
                    if active > 0 && !force {
                        notify(&format!(
                            "daemon {key}: waiting for {active} active request{} (--force cancels them)",
                            if active == 1 { "" } else { "s" }
                        ));
                    }
                    wait_gone(&p, key, pid, STOP_WAIT + Duration::from_secs(5)) || terminate(&p, key, pid)
                }
                Err(_) => terminate(&p, key, pid),
            }
        } else if entry.state == "stopping" {
            // Already draining: `--force` escalates; otherwise wait for it as above.
            if force {
                terminate(&p, key, pid)
            } else {
                notify(&format!("daemon {key}: waiting for it to finish stopping (--force kills it)"));
                wait_gone(&p, key, pid, STOP_WAIT + Duration::from_secs(5)) || terminate(&p, key, pid)
            }
        } else {
            terminate(&p, key, pid)
        };
        if done {
            stopped += 1;
        } else {
            notify(&format!("daemon {key} did not stop"));
            failed.push(key.to_string());
        }
    }
    (stopped, failed)
}

#[cfg(not(unix))]
pub fn stop_all(_: bool, _: impl Fn(&str)) -> (usize, Vec<String>) {
    (0, Vec::new())
}

/// Outcome of pruning stale workspace registrations across running daemons.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneWorkspacesReport {
    pub removed: Vec<String>,
    pub warnings: Vec<String>,
}

/// Removes missing workspace paths from running daemons' MRU lists (or inspects them without
/// mutating when `dry_run` is true). Never creates a missing daemon directory.
#[cfg(unix)]
pub fn prune_workspaces(dry_run: bool) -> PruneWorkspacesReport {
    let Some(dir) = existing_dir() else { return PruneWorkspacesReport::default() };
    prune_workspaces_in(&dir, dry_run)
}

#[cfg(unix)]
fn prune_workspaces_in(dir: &Path, dry_run: bool) -> PruneWorkspacesReport {
    let mut removed = Vec::new();
    let mut warnings = Vec::new();
    for entry in list_in(dir, false) {
        if dry_run {
            for ws in entry.workspaces.into_iter().flatten() {
                if matches!(Path::new(&ws).try_exists(), Ok(false)) {
                    removed.push(ws);
                }
            }
        } else if entry.state == "running" {
            let p = Paths::new(dir, &entry.key);
            match request_typed::<_, PruneWorkspacesResult>(&p.sock, "daemon/pruneWorkspaces", &Empty {}) {
                Ok(res) => removed.extend(res.removed),
                Err(WorkerError::Remote { code, .. }) if code == "unknown_method" => {
                    warnings.push(format!(
                        "daemon {} does not support workspace pruning; run `scpm daemon stop` to restart it",
                        entry.key
                    ));
                }
                Err(e) => {
                    warnings.push(format!("could not prune workspaces on daemon {}: {e}", entry.key));
                }
            }
        }
    }
    removed.sort();
    PruneWorkspacesReport { removed, warnings }
}

#[cfg(not(unix))]
pub fn prune_workspaces(_: bool) -> PruneWorkspacesReport {
    PruneWorkspacesReport::default()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn prune_workspaces_preserves_duplicates_across_daemons_and_warns_on_unknown_method() {
        let dir = tempfile::Builder::new().prefix("scpm-dc-").tempdir_in("/tmp").unwrap();
        let gone = dir.path().join("missing-ws").to_string_lossy().into_owned();

        let spawn_mock = |key: &'static str, unsupported: bool, gone_path: String| {
            let sock = dir.path().join(format!("{key}.sock"));
            let listener = UnixListener::bind(&sock).unwrap();
            std::thread::spawn(move || {
                for stream in listener.incoming().take(2).flatten() {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut out = stream;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let id = req["id"].as_u64().unwrap();
                        let method = req["method"].as_str().unwrap();
                        let resp = match method {
                            "daemon/status" => serde_json::json!({
                                "id": id,
                                "result": {
                                    "key": key,
                                    "state": "running",
                                    "workspaces": [gone_path]
                                }
                            }),
                            "daemon/pruneWorkspaces" if unsupported => serde_json::json!({
                                "id": id,
                                "error": { "code": "unknown_method", "message": "unknown method" }
                            }),
                            "daemon/pruneWorkspaces" => serde_json::json!({
                                "id": id,
                                "result": { "removed": [gone_path] }
                            }),
                            "shutdown" => {
                                let _ = writeln!(out, "{}", serde_json::json!({"id": id, "result": {}}));
                                break;
                            }
                            _ => unreachable!("unexpected method {method}"),
                        };
                        let _ = writeln!(out, "{resp}");
                    }
                }
            })
        };

        let h1 = spawn_mock("0000000000000001", false, gone.clone());
        let h2 = spawn_mock("0000000000000002", false, gone.clone());
        let h3 = spawn_mock("0000000000000003", true, gone.clone());

        let report = prune_workspaces_in(dir.path(), false);
        h1.join().unwrap();
        h2.join().unwrap();
        h3.join().unwrap();

        assert_eq!(report.removed, vec![gone.clone(), gone]);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("0000000000000003"), "{:?}", report.warnings);
        assert!(report.warnings[0].contains("scpm daemon stop"), "{:?}", report.warnings);
    }
}
