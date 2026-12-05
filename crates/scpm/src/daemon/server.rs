#[cfg(unix)]
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use serde::Serialize;
#[cfg(unix)]
use serde::de::DeserializeOwned;
#[cfg(unix)]
use serde_json::Value;

#[cfg(unix)]
use crate::rpc::compile::{CancelParams, InitializeParams};
#[cfg(unix)]
use crate::rpc::daemon::{DaemonStatus, PruneWorkspacesResult, StopParams, StopResult};
#[cfg(unix)]
use crate::rpc::envelope::{Empty, ErrorBody, ErrorResponse, Notification, ResultResponse};
use crate::worker::WorkerError;
#[cfg(unix)]
use crate::worker::{self, Worker};

#[cfg(unix)]
use super::lifecycle::redirect_output;
#[cfg(unix)]
use super::{
    CLIENT_QUEUE, CLIENT_WRITE_TIMEOUT, DEFAULT_IDLE, DaemonInfo, MAX_LINE, MAX_WORKSPACES, Paths, STOP_WAIT, dir,
    peer_is_us, read_info, setup, spawn, try_lock, write_info,
};

/// Arguments of `scpm daemon serve`.
pub struct ServeArgs {
    pub key: String,
    pub classpath: Vec<PathBuf>,
    pub jvm_options: Vec<String>,
}

/// Requests of one client: client id → worker id (once sent), and cancels that arrived
/// before the worker id was known.
#[cfg(unix)]
#[derive(Default)]
struct Requests {
    ids: HashMap<u64, Option<u64>>,
    early_cancels: HashSet<u64>,
}

/// One connected client. Messages to it go through a bounded queue drained by its own
/// writer thread, so a slow client never holds up the worker's output.
#[cfg(unix)]
struct Client {
    stream: std::os::unix::net::UnixStream,
    queue: std::sync::mpsc::SyncSender<String>,
    dead: AtomicBool,
    requests: Mutex<Requests>,
}

#[cfg(unix)]
impl Client {
    fn send<T: Serialize>(&self, msg: &T) {
        if self.dead.load(Ordering::SeqCst) {
            return;
        }
        let Ok(line) = serde_json::to_string(msg) else { return };
        if self.queue.try_send(line).is_err() {
            self.disconnect("it is not reading its messages");
        }
    }

    /// Closes the connection; the read loop then ends and cancels the client's requests.
    fn disconnect(&self, why: &str) {
        if !self.dead.swap(true, Ordering::SeqCst) && !why.is_empty() {
            eprintln!("disconnecting a client: {why}");
        }
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Shared state of a running daemon.
#[cfg(unix)]
struct State {
    key: String,
    worker: Worker,
    init: Value,
    jvm_options: Vec<String>,
    sock: PathBuf,
    log: PathBuf,
    started: Instant,
    last_activity: Mutex<Instant>,
    active: AtomicU64,
    requests: AtomicU64,
    clients: AtomicU64,
    clients_total: AtomicU64,
    /// Most recent first.
    workspaces: Mutex<VecDeque<String>>,
    stopping: AtomicBool,
    cleanup: Box<dyn Fn(bool) + Send + Sync>,
    /// (dev, inode) of the socket we bound.
    bound: (u64, u64),
}

#[cfg(unix)]
impl State {
    fn touch(&self) {
        *crate::lock(&self.last_activity) = Instant::now();
    }

    fn status(&self) -> DaemonStatus {
        let heap = self.jvm_options.iter().find_map(|o| o.strip_prefix("-Xmx")).unwrap_or_default().to_string();
        let active = self.active.load(Ordering::SeqCst);
        DaemonStatus {
            key: self.key.clone(),
            state: "running".into(),
            pid: Some(std::process::id()),
            scpm_version: Some(env!("CARGO_PKG_VERSION").into()),
            uptime_seconds: Some(self.started.elapsed().as_secs()),
            idle_seconds: Some(if active > 0 { 0 } else { crate::lock(&self.last_activity).elapsed().as_secs() }),
            active_requests: Some(active),
            requests: Some(self.requests.load(Ordering::SeqCst)),
            // Connected clients, not counting the one asking.
            clients: Some(self.clients.load(Ordering::SeqCst).saturating_sub(1)),
            clients_total: Some(self.clients_total.load(Ordering::SeqCst)),
            workspaces: Some(crate::lock(&self.workspaces).iter().cloned().collect()),
            heap: Some(heap),
            jvm_options: Some(self.jvm_options.clone()),
            worker_pid: self.init["pid"].as_u64(),
            worker_rss_kb: None,
            socket: Some(self.sock.clone()),
            log: Some(self.log.clone()),
            worker: Some(self.init.clone()),
            error: None,
        }
    }

    /// Waits up to `limit` for the active requests to finish.
    fn wait_idle(&self, limit: Duration) -> bool {
        let started = Instant::now();
        while self.active.load(Ordering::SeqCst) > 0 {
            if started.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    /// Removes the socket (new clients start a new daemon), stops the worker and exits.
    fn exit(&self, code: i32, why: &str) -> ! {
        eprintln!("{why}; daemon stopping");
        (self.cleanup)(true);
        // Let client writers flush the last responses.
        std::thread::sleep(Duration::from_millis(200));
        self.worker.close(Some(Duration::from_secs(2)));
        std::process::exit(code)
    }

    /// `daemon/stop`: lets active requests finish (up to 30 s) unless `force`.
    fn stop(&self, force: bool) -> ! {
        (self.cleanup)(false);
        if force {
            self.worker.kill("was stopped (scpm daemon stop --force)");
        }
        if !self.wait_idle(STOP_WAIT) {
            eprintln!("requests still active after {}s", STOP_WAIT.as_secs());
            self.worker.kill("was stopped (scpm daemon stop)");
            self.wait_idle(Duration::from_secs(1));
        }
        self.exit(0, "stop requested")
    }
}

/// Runs a daemon (the hidden `scpm daemon serve`).
#[cfg(unix)]
pub fn serve(args: ServeArgs) -> Result<(), WorkerError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = dir()?;
    let p = Paths::new(&dir, &args.key);
    // The lock is held for the daemon's lifetime: whoever holds it is the only daemon for
    // this key. Wait briefly for an exiting one to let go.
    let started = Instant::now();
    let _lock = loop {
        match try_lock(&p.lock, true).map_err(|e| setup(&p.lock, e))? {
            Some(lock) => break lock,
            // A reachable daemon owns this key: don't linger to replace it when it exits
            // later (a stopping daemon removes its socket first, so that case still waits).
            None if UnixStream::connect(&p.sock).is_ok() => return Ok(()),
            // A stopping daemon may take STOP_WAIT to finish its compiles.
            None if started.elapsed() < STOP_WAIT + Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            // Another process is (or is becoming) this key's daemon.
            None => return Ok(()),
        }
    };
    redirect_output(&p.log);
    if UnixStream::connect(&p.sock).is_ok() {
        eprintln!("a daemon is already serving {}", p.sock.display());
        return Ok(());
    }
    let _ = fs::remove_file(&p.sock);
    let mut info = DaemonInfo {
        key: args.key.clone(),
        scpm_version: env!("CARGO_PKG_VERSION").into(),
        classpath: args.classpath.clone(),
        jvm_options: args.jvm_options.clone(),
        pid: Some(std::process::id()),
        worker_pid: None,
        ready: false,
        started: SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs()),
    };
    // Before binding: a client that connects must see a starting daemon (and its longer
    // timeout), never a socket without info.
    write_info(&p.info, &info);
    let ours = |path: &Path| read_info(path).pid == Some(std::process::id());
    let listener = match UnixListener::bind(&p.sock) {
        Ok(l) => l,
        Err(e) => {
            if ours(&p.info) {
                let _ = fs::remove_file(&p.info);
            }
            return Err(setup(&p.sock, e));
        }
    };
    fs::set_permissions(&p.sock, fs::Permissions::from_mode(0o600)).map_err(|e| setup(&p.sock, e))?;
    let bound = fs::metadata(&p.sock).map(|m| (m.dev(), m.ino())).map_err(|e| setup(&p.sock, e))?;
    let _ = fs::remove_file(&p.failed);
    // Removes the socket if it is still the one we bound (new clients then start a new
    // daemon) and, when `exiting`, the info file if it is still ours. A draining daemon keeps
    // its info so `ls` and `stop` see it as stopping.
    let cleanup = {
        let (sock, info) = (p.sock.clone(), p.info.clone());
        move |exiting: bool| {
            if fs::metadata(&sock).is_ok_and(|m| (m.dev(), m.ino()) == bound) {
                let _ = fs::remove_file(&sock);
            }
            if exiting && ours(&info) {
                let _ = fs::remove_file(&info);
            }
        }
    };

    let mut allow_aot = true;
    let (worker, init) = loop {
        let spec = worker::Spawn {
            name: "the compile worker",
            classpath: &args.classpath,
            main: "scpm.worker.Main",
            jvm_options: &args.jvm_options,
            env: Vec::new(),
            cwd: None,
            log_file: Some(&p.log),
            // Initialized below, once its pid is on record (so `stop` can find it meanwhile).
            initialize: false,
            own_process_group: false,
            clear_env: false,
            java: None,
            aot: allow_aot.then_some(crate::helpers::Helper::CompileWorker),
            cancel: None,
        };
        let attempt = Worker::spawn(spec, |_| {}).and_then(|w| {
            let aot_cache = w.aot_cache().cloned();
            info.worker_pid = w.pid();
            write_info(&p.info, &info);
            match w.initialize(None) {
                Ok(init) => Ok(Ok((w, init))),
                Err(WorkerError::Exited(_)) if aot_cache.is_some() => Ok(Err(aot_cache)),
                Err(e) => Err(e),
            }
        });
        match attempt {
            Ok(Ok(ready)) => break ready,
            Ok(Err(aot_cache)) => {
                if let Some(archive) = &aot_cache {
                    crate::aot::invalidate_cache(archive);
                }
                allow_aot = false;
            }
            Err(e) => {
                cleanup(true);
                return Err(e);
            }
        }
    };
    info.ready = true;
    write_info(&p.info, &info);
    let state = Arc::new(State {
        key: args.key.clone(),
        worker,
        init,
        jvm_options: args.jvm_options,
        sock: p.sock.clone(),
        log: p.log.clone(),
        started: Instant::now(),
        last_activity: Mutex::new(Instant::now()),
        active: AtomicU64::new(0),
        requests: AtomicU64::new(0),
        clients: AtomicU64::new(0),
        clients_total: AtomicU64::new(0),
        workspaces: Mutex::new(VecDeque::new()),
        stopping: AtomicBool::new(false),
        cleanup: Box::new(cleanup),
        bound,
    });
    eprintln!("scpm daemon {} serving on {} (pid {})", args.key, p.sock.display(), std::process::id());

    // Exit when idle long enough, or when the worker JVM dies.
    let idle = std::env::var("SCPM_DAEMON_IDLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(DEFAULT_IDLE, Duration::from_secs);
    {
        let state = state.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(200));
                if state.stopping.load(Ordering::SeqCst) {
                    continue;
                }
                // Someone removed or replaced our socket: nobody can reach us any more.
                // Each exit path claims the stop first; a graceful stop that got there first
                // (and removed the socket itself) is left to finish.
                if !fs::metadata(&state.sock).is_ok_and(|m| (m.dev(), m.ino()) == state.bound) {
                    if state.stopping.swap(true, Ordering::SeqCst) {
                        continue;
                    }
                    state.exit(0, "the socket was removed");
                }
                if !state.worker.is_alive() {
                    if state.stopping.swap(true, Ordering::SeqCst) {
                        continue;
                    }
                    // Fail what is still waiting, and give the answers a moment to go out.
                    state.worker.kill("exited unexpectedly");
                    state.wait_idle(Duration::from_secs(1));
                    state.exit(1, "the compile worker exited");
                }
                let last = crate::lock(&state.last_activity);
                if state.active.load(Ordering::SeqCst) == 0
                    && last.elapsed() >= idle
                    && !state.stopping.swap(true, Ordering::SeqCst)
                {
                    let secs = last.elapsed().as_secs();
                    drop(last);
                    state.exit(0, &format!("idle for {secs}s"));
                }
            }
        });
    }

    let mut backoff = Duration::from_millis(10);
    loop {
        let conn = match listener.accept() {
            Ok((conn, _)) => {
                backoff = Duration::from_millis(10);
                conn
            }
            Err(e) => {
                // E.g. out of file descriptors: back off instead of spinning.
                eprintln!("accept failed: {e}");
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(1));
                continue;
            }
        };
        if !peer_is_us(&conn) {
            eprintln!("refused a connection from another user");
            continue;
        }
        if state.stopping.load(Ordering::SeqCst) {
            // Closing it (before `initialize`) tells the client to start a new daemon.
            continue;
        }
        state.clients.fetch_add(1, Ordering::SeqCst);
        state.clients_total.fetch_add(1, Ordering::SeqCst);
        let st = state.clone();
        if !spawn(move || serve_client(st, conn)) {
            state.clients.fetch_sub(1, Ordering::SeqCst);
            std::thread::sleep(backoff);
        }
    }
}

#[cfg(not(unix))]
pub fn serve(_: ServeArgs) -> Result<(), WorkerError> {
    Err(WorkerError::Setup("the shared daemon needs Unix sockets".into()))
}

/// Writes queued messages to a client until it is gone.
#[cfg(unix)]
fn write_loop(client: Arc<Client>, mut stream: std::os::unix::net::UnixStream, rx: std::sync::mpsc::Receiver<String>) {
    use std::io::Write;
    use std::sync::mpsc::RecvTimeoutError;
    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(mut line) => {
                line.push('\n');
                if let Err(e) = stream.write_all(line.as_bytes()) {
                    client.disconnect(&format!("cannot write to it: {e}"));
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) if !client.dead.load(Ordering::SeqCst) => {}
            Err(_) => return,
        }
    }
}

/// Decodes `params` into `T` only when it is a JSON object (rejecting positional arrays).
#[cfg(unix)]
pub(super) fn decode_object<T: DeserializeOwned>(params: Value) -> Option<T> {
    params.is_object().then(|| serde_json::from_value(params).ok()).flatten()
}

/// Serves one client connection until it closes; then cancels what still runs for it.
#[cfg(unix)]
fn serve_client(state: Arc<State>, conn: std::os::unix::net::UnixStream) {
    use std::io::{BufRead, BufReader, Read};

    let (Ok(out), Ok(handle)) = (conn.try_clone(), conn.try_clone()) else {
        state.clients.fetch_sub(1, Ordering::SeqCst);
        return;
    };
    let _ = out.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let (tx, rx) = std::sync::mpsc::sync_channel(CLIENT_QUEUE);
    let client =
        Arc::new(Client { stream: handle, queue: tx, dead: AtomicBool::new(false), requests: Mutex::default() });
    {
        let writer = client.clone();
        if !spawn(move || write_loop(writer, out, rx)) {
            client.disconnect("no thread for it");
        }
    }
    let mut reader = BufReader::new(conn);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match (&mut reader).take(MAX_LINE).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) if n as u64 >= MAX_LINE && !buf.ends_with(b"\n") => {
                client.disconnect("its request is too long");
                break;
            }
            Ok(_) => {}
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else { continue };
        let Some(cid) = msg["id"].as_u64() else { continue };
        let method = msg["method"].as_str().unwrap_or_default().to_string();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        // Only clients that compile keep the daemon alive (not `daemon ls`).
        match method.as_str() {
            "initialize" => {
                // The same check as the worker's own: a client speaking another protocol gets
                // `unsupported_protocol`, not the cached result.
                let valid = decode_object::<InitializeParams>(params)
                    .is_some_and(|p| p.protocol_version == worker::PROTOCOL_VERSION);
                if !valid {
                    client.send(&ErrorResponse {
                        id: Some(cid),
                        error: ErrorBody {
                            code: "unsupported_protocol".into(),
                            message: format!("the scpm daemon speaks protocol {}", worker::PROTOCOL_VERSION),
                            data: None,
                        },
                    });
                    continue;
                }
                state.touch();
                client.send(&ResultResponse { id: cid, result: &state.init });
            }
            "shutdown" => client.send(&ResultResponse { id: cid, result: Empty {} }),
            "daemon/status" => client.send(&ResultResponse { id: cid, result: state.status() }),
            "daemon/pruneWorkspaces" => {
                let mut w = crate::lock(&state.workspaces);
                let removed = prune_missing_workspaces(&mut w);
                client.send(&ResultResponse { id: cid, result: PruneWorkspacesResult { removed } });
            }
            "daemon/stop" => {
                let active = state.active.load(Ordering::SeqCst);
                client.send(&ResultResponse { id: cid, result: StopResult { active_requests: active } });
                if !state.stopping.swap(true, Ordering::SeqCst) {
                    let state = state.clone();
                    let force = decode_object::<StopParams>(params).is_some_and(|p| p.force);
                    std::thread::spawn(move || state.stop(force));
                }
            }
            "cancel" => {
                let wid = decode_object::<CancelParams>(params).and_then(|p| {
                    let c = p.request_id;
                    let mut r = crate::lock(&client.requests);
                    match r.ids.get(&c).copied() {
                        Some(Some(wid)) => Some(wid),
                        // Not sent to the worker yet: cancel it as soon as it is.
                        Some(None) => {
                            r.early_cancels.insert(c);
                            None
                        }
                        None => None,
                    }
                });
                if let Some(wid) = wid {
                    state.worker.send_cancel(wid);
                }
                client.send(&ResultResponse { id: cid, result: Empty {} });
            }
            "compile" => {
                // Counted before the check: either this compile sees `stopping`, or `stop`
                // sees it active and waits for it.
                {
                    // Under the lock the idle monitor holds while it decides to exit.
                    let mut last = crate::lock(&state.last_activity);
                    *last = Instant::now();
                    state.active.fetch_add(1, Ordering::SeqCst);
                }
                if state.stopping.load(Ordering::SeqCst) {
                    state.active.fetch_sub(1, Ordering::SeqCst);
                    client.send(&ErrorResponse {
                        id: Some(cid),
                        error: ErrorBody {
                            code: "unavailable".into(),
                            message: "the daemon is stopping".into(),
                            data: None,
                        },
                    });
                    continue;
                }
                if let Some(ws) = params.pointer("/rootPaths/WS").and_then(Value::as_str) {
                    let mut w = crate::lock(&state.workspaces);
                    w.retain(|x| x != ws);
                    w.push_front(ws.to_string());
                    w.truncate(MAX_WORKSPACES);
                }
                crate::lock(&client.requests).ids.insert(cid, None);
                state.requests.fetch_add(1, Ordering::SeqCst);
                let (st, cl) = (state.clone(), client.clone());
                if !spawn(move || compile(st, cl, cid, params)) {
                    crate::lock(&client.requests).ids.remove(&cid);
                    state.active.fetch_sub(1, Ordering::SeqCst);
                    client.send(&ErrorResponse {
                        id: Some(cid),
                        error: ErrorBody {
                            code: "internal".into(),
                            message: "the daemon is out of threads".into(),
                            data: None,
                        },
                    });
                }
            }
            other => client.send(&ErrorResponse {
                id: Some(cid),
                error: ErrorBody {
                    code: "unknown_method".into(),
                    message: format!("unknown method `{other}`"),
                    data: None,
                },
            }),
        }
    }
    // The client is gone: cancel its requests (one that isn't sent yet is cancelled when it is).
    client.disconnect("");
    state.clients.fetch_sub(1, Ordering::SeqCst);
    let in_flight: Vec<u64> = crate::lock(&client.requests).ids.values().flatten().copied().collect();
    if !in_flight.is_empty() {
        eprintln!("a client went away; cancelling its {} request(s)", in_flight.len());
    }
    for wid in in_flight {
        state.worker.send_cancel(wid);
    }
}

/// Runs one client's compile on the worker, routing its events back to the client.
#[cfg(unix)]
fn compile(state: Arc<State>, client: Arc<Client>, cid: u64, params: Value) {
    let sink: worker::EventSink = {
        let client = client.clone();
        Arc::new(move |mut event: Value| {
            event["requestId"] = cid.into();
            client.send(&Notification { method: "event".into(), params: event });
        })
    };
    let on_id = |wid: u64| {
        let cancel = {
            let mut r = crate::lock(&client.requests);
            r.ids.insert(cid, Some(wid));
            r.early_cancels.remove(&cid) || client.dead.load(Ordering::SeqCst)
        };
        if cancel {
            state.worker.send_cancel(wid);
        }
    };
    let reply = state.worker.request_routed("compile", params, Some(sink), on_id);
    {
        let mut r = crate::lock(&client.requests);
        r.ids.remove(&cid);
        r.early_cancels.remove(&cid);
    }
    match reply {
        Ok(result) => client.send(&ResultResponse { id: cid, result }),
        Err(WorkerError::Remote { code, message }) => {
            client.send(&ErrorResponse { id: Some(cid), error: ErrorBody { code, message, data: None } })
        }
        Err(e) => client.send(&ErrorResponse {
            id: Some(cid),
            error: ErrorBody { code: "internal".into(), message: e.to_string(), data: None },
        }),
    }
    // Touched first: the idle timer must not see the end of a long compile as idle time.
    state.touch();
    state.active.fetch_sub(1, Ordering::SeqCst);
}

/// Retains workspace registrations unless `try_exists()` positively reports `Ok(false)`.
/// Preserves registrations on `Ok(true)` and on transient permission or I/O errors (`Err(_)`).
#[cfg(unix)]
fn prune_missing_workspaces(workspaces: &mut VecDeque<String>) -> Vec<String> {
    let mut removed = Vec::new();
    workspaces.retain(|path| match Path::new(path).try_exists() {
        Ok(false) => {
            removed.push(path.clone());
            false
        }
        Ok(true) | Err(_) => true,
    });
    removed
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn prune_missing_workspaces_removes_only_confirmed_missing_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("live-ws");
        let missing = tmp.path().join("gone-ws");
        fs::create_dir_all(&existing).unwrap();

        let locked_parent = tmp.path().join("inaccessible-parent");
        let inaccessible_ws = locked_parent.join("ws");
        fs::create_dir_all(&inaccessible_ws).unwrap();

        let existing_s = existing.to_string_lossy().into_owned();
        let missing_s = missing.to_string_lossy().into_owned();
        let inaccessible_s = inaccessible_ws.to_string_lossy().into_owned();

        let mut workspaces = VecDeque::from([existing_s.clone(), missing_s.clone(), inaccessible_s.clone()]);

        let non_root = unsafe { libc::geteuid() } != 0;
        if non_root {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000)).unwrap();
        }

        let removed = prune_missing_workspaces(&mut workspaces);

        if non_root {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o700));
        }

        assert_eq!(removed, vec![missing_s]);
        assert_eq!(workspaces, VecDeque::from([existing_s, inaccessible_s]));
    }
}
