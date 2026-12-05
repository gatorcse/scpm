//! The shared compile daemon (design §6.3): one warm worker JVM per (scpm build, JDK, worker
//! classpath, JVM options) per user, serving every workspace and worktree over a Unix socket.
//!
//! `scpm daemon serve` is a small Rust process that owns the worker JVM (on stdio) and
//! multiplexes clients onto it: each client request is forwarded with a fresh id and its
//! events are routed back to that client with the client's id, so the wire format is the
//! worker protocol (internal-docs/worker-protocol.md). It exits after an idle period, when its worker
//! dies, or on `scpm daemon stop`.
//!
//! Files in the daemon directory, per key: `<key>.lock` (held by the daemon for its
//! lifetime), `<key>.sock`, `<key>.json` (informational), `<key>.log` (+ `.log.1`), and
//! `<key>.failed` (a recent start failure, so new commands don't retry it every time).

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fetch;

mod client;
mod lifecycle;
mod server;
pub mod top;

pub use client::{PruneWorkspacesReport, connect_or_start, list, list_read_only, prune_workspaces, stop_all};
pub use server::{ServeArgs, serve};

use crate::worker::{self, WorkerError};

/// Default idle time before a daemon exits; `SCPM_DAEMON_IDLE_SECS` overrides it.
pub(super) const DEFAULT_IDLE: Duration = Duration::from_secs(3600);
/// Default worker heap; `SCPM_DAEMON_HEAP` overrides it.
pub(super) const DEFAULT_HEAP: &str = "4g";
/// Longest socket path we bind (the OS limit is 104 bytes on macOS, 108 on Linux).
pub(super) const MAX_SOCKET_PATH: usize = 100;
/// Length of a daemon key (hex).
const KEY_LEN: usize = 16;
/// How long `initialize`, `daemon/status` and `daemon/stop` may take.
pub(super) const RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a new daemon may take to accept connections.
pub(super) const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a failed start keeps new commands from trying again.
pub(super) const FAILURE_TTL: Duration = Duration::from_secs(300);
/// Messages queued for one client before it counts as stalled.
pub(super) const CLIENT_QUEUE: usize = 4096;
/// How long one write to a client may block before it counts as stalled.
pub(super) const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest request line a client may send.
pub(super) const MAX_LINE: u64 = 64 << 20;
/// How long `daemon/stop` waits for active requests.
pub(super) const STOP_WAIT: Duration = Duration::from_secs(30);
/// Workspaces listed in the status.
pub(super) const MAX_WORKSPACES: usize = 50;
pub(super) const NAME: &str = "the scpm daemon";

static DISABLED: AtomicBool = AtomicBool::new(false);

/// Turns the daemon off for this process (`--no-daemon`).
pub fn disable() {
    DISABLED.store(true, Ordering::Relaxed);
}

/// Whether this platform can run the shared daemon (Unix with peer credential checks).
pub const SUPPORTED: bool = PEER_CHECKED && cfg!(unix);

/// Whether commands should use the shared daemon: on Unix, outside CI, unless disabled with
/// `--no-daemon` or `SCPM_NO_DAEMON`.
pub fn enabled() -> bool {
    // Only where the peer's uid can be checked (`peer_is_us`); elsewhere a client could talk to
    // another user's socket.
    PEER_CHECKED
        && cfg!(unix)
        && !DISABLED.load(Ordering::Relaxed)
        && std::env::var_os("SCPM_NO_DAEMON").is_none_or(|v| v.is_empty() || v == "0")
        && !crate::install::in_ci()
}

pub(super) fn setup(path: &Path, e: impl std::fmt::Display) -> WorkerError {
    WorkerError::Setup(format!("{}: {e}", path.display()))
}

/// `SCPM_DAEMON_DIR`, or `<cache>/scpm/daemons`.
fn configured_dir() -> Result<PathBuf, WorkerError> {
    if let Some(d) = std::env::var_os("SCPM_DAEMON_DIR").filter(|d| !d.is_empty()) {
        // Absolute: the daemon runs in this directory and resolves it again.
        return std::path::absolute(&d).map_err(|e| setup(Path::new(&d), e));
    }
    dirs::cache_dir()
        .map(|c| c.join("scpm/daemons"))
        .ok_or_else(|| WorkerError::Setup("cannot find the user cache directory; set SCPM_DAEMON_DIR".into()))
}

/// The daemon directory (created private to this user): `SCPM_DAEMON_DIR` or
/// `<cache>/scpm/daemons`, or `/tmp/scpm-<uid>` when socket paths there would be too long
/// (`SCPM_DAEMON_FALLBACK_DIR` overrides that, for tests).
pub fn dir() -> Result<PathBuf, WorkerError> {
    let configured = configured_dir()?;
    let probe = configured.join(format!("{}.sock", "0".repeat(KEY_LEN)));
    let fallback = probe.as_os_str().len() > MAX_SOCKET_PATH;
    // Absolute: the daemon runs with its directory as cwd and the client connects from its own,
    // so a relative override would name two different places.
    let dir = if fallback {
        let dir = fallback_dir();
        std::path::absolute(&dir).map_err(|e| setup(&dir, e))?
    } else {
        configured
    };
    // A shared fallback like `/tmp/scpm-<uid>` could be planted as a symlink by another user;
    // a configured or cache directory may be a deliberate one.
    ensure_private_dir(&dir, !fallback)?;
    Ok(dir)
}

/// The daemon directory path if it already exists on disk (read-only lookup without creating it
/// or modifying permissions, while still enforcing ownership and fallback symlink checks).
pub fn existing_dir() -> Option<PathBuf> {
    let configured = configured_dir().ok()?;
    let probe = configured.join(format!("{}.sock", "0".repeat(KEY_LEN)));
    let fallback = probe.as_os_str().len() > MAX_SOCKET_PATH;
    let dir = if fallback {
        let dir = fallback_dir();
        std::path::absolute(&dir).ok()?
    } else {
        configured
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = if !fallback { fs::metadata(&dir) } else { fs::symlink_metadata(&dir) }.ok()?;
        (meta.is_dir() && meta.uid() == uid()).then_some(dir)
    }
    #[cfg(not(unix))]
    {
        dir.is_dir().then_some(dir)
    }
}

/// Non-expired `*.failed` daemon start markers (`(key, reason)`), if any exist.
pub fn recent_failures() -> Vec<(String, String)> {
    let Some(dir) = existing_dir() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            if !meta.is_file() || meta.uid() != uid() {
                continue;
            }
        }
        if path.extension().is_some_and(|e| e == "failed")
            && let Some(key) = path.file_stem().and_then(|s| s.to_str())
            && let Some(reason) = recent_failure(&path)
        {
            out.push((key.to_string(), reason));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(unix)]
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(unix)]
fn fallback_dir() -> PathBuf {
    std::env::var_os("SCPM_DAEMON_FALLBACK_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| PathBuf::from(format!("/tmp/scpm-{}", uid())), PathBuf::from)
}

#[cfg(not(unix))]
fn fallback_dir() -> PathBuf {
    std::env::temp_dir().join("scpm-daemons")
}

/// Creates `dir` with mode 0700 (tightening an existing one) and refuses one owned by
/// another user, or a symlink unless `follow_symlinks` (e.g. a planted `/tmp/scpm-<uid>`).
#[cfg(unix)]
fn ensure_private_dir(dir: &Path, follow_symlinks: bool) -> Result<(), WorkerError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| setup(dir, e))?;
    let meta =
        if follow_symlinks { fs::metadata(dir) } else { fs::symlink_metadata(dir) }.map_err(|e| setup(dir, e))?;
    if !meta.is_dir() || meta.uid() != uid() {
        return Err(setup(dir, "not a directory owned by the current user"));
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| setup(dir, e))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path, _follow_symlinks: bool) -> Result<(), WorkerError> {
    fs::create_dir_all(dir).map_err(|e| setup(dir, e))
}

/// The files of one daemon.
pub(super) struct Paths {
    pub(super) sock: PathBuf,
    pub(super) info: PathBuf,
    pub(super) log: PathBuf,
    pub(super) lock: PathBuf,
    pub(super) failed: PathBuf,
}

impl Paths {
    pub(super) fn new(dir: &Path, key: &str) -> Paths {
        let f = |ext: &str| dir.join(format!("{key}.{ext}"));
        Paths { sock: f("sock"), info: f("json"), log: f("log"), lock: f("lock"), failed: f("failed") }
    }
}

/// What a daemon was started with; written next to its socket for `daemon ls` and `stop`
/// (informational: the daemon gets its classpath on the command line).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    pub key: String,
    pub scpm_version: String,
    pub classpath: Vec<PathBuf>,
    #[serde(default)]
    pub jvm_options: Vec<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub worker_pid: Option<u32>,
    /// The worker is initialized and the daemon accepts clients.
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub started: Option<u64>,
}

pub(super) fn read_info(path: &Path) -> DaemonInfo {
    fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub(super) fn write_info(path: &Path, info: &DaemonInfo) {
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    if write_new(&tmp, &serde_json::to_vec_pretty(info).expect("info serializes")).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

/// Writes a file that must not exist yet (so never through a planted symlink).
pub(super) fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    fs::OpenOptions::new().write(true).create_new(true).open(path)?.write_all(bytes)
}

/// JVM options of the daemon's worker: a heap cap, and ZGC with a soft limit so an idle
/// daemon returns memory.
pub(super) fn jvm_options() -> Result<Vec<String>, WorkerError> {
    let heap = std::env::var("SCPM_DAEMON_HEAP").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| DEFAULT_HEAP.into());
    let bytes = parse_size(&heap)
        .ok_or_else(|| WorkerError::Setup(format!("SCPM_DAEMON_HEAP={heap} is not a heap size such as 4g or 2048m")))?;
    Ok(vec![format!("-Xmx{heap}"), "-XX:+UseZGC".into(), format!("-XX:SoftMaxHeapSize={}k", bytes / 2 / 1024)])
}

/// `4g` → bytes. At least 16 MB.
fn parse_size(s: &str) -> Option<u64> {
    let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n: u64 = s[..digits].parse().ok()?;
    let unit = match s[digits..].to_ascii_lowercase().as_str() {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        "t" => 1 << 40,
        _ => return None,
    };
    n.checked_mul(unit).filter(|b| *b >= 16 << 20)
}

/// `path len mtime`, so a rebuilt file changes the key.
fn stamp(path: &Path) -> String {
    let meta = fs::metadata(path).ok();
    let mtime = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("{} {} {mtime}", path.display(), meta.map_or(0, |m| m.len()))
}

/// The real path of an executable named on `PATH` (executable files only, like spawning)
/// or given as a path.
pub(super) fn resolve_executable(path: &Path) -> PathBuf {
    let found = if path.components().count() > 1 { Some(path.to_path_buf()) } else { worker::find_on_path(path) };
    found.and_then(|p| p.canonicalize().ok()).unwrap_or_else(|| path.to_path_buf())
}

/// The daemon key: one daemon per (scpm version and binary, JDK, worker classpath, JVM
/// options). Binaries and jars count with their size and mtime, so rebuilding one gets a new
/// daemon.
pub(super) fn key(classpath: &[PathBuf], jvm_options: &[String]) -> Result<String, WorkerError> {
    let java = worker::java()?;
    let exe = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok()).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(format!("v2\n{}\nexe {}\n", env!("CARGO_PKG_VERSION"), stamp(&exe)));
    h.update(format!("java {} {}\n", resolve_executable(&java.path).display(), java.version));
    for o in jvm_options {
        h.update(format!("opt {o}\n"));
    }
    for p in classpath {
        h.update(format!("cp {}\n", stamp(p)));
    }
    if !crate::aot::enabled() {
        h.update("no-aot\n");
    }
    Ok(fetch::hex(&h.finalize())[..KEY_LEN].to_string())
}

/// Takes `path`'s exclusive lock without waiting; `None` if another process holds it.
#[cfg(unix)]
pub(super) fn try_lock(path: &Path, create: bool) -> std::io::Result<Option<File>> {
    use std::os::fd::AsRawFd;
    let file = fs::OpenOptions::new().read(true).write(true).create(create).truncate(false).open(path)?;
    // SAFETY: valid fd for the lifetime of `file`.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::WouldBlock { Ok(None) } else { Err(e) }
}

/// Whether a daemon (running or starting) holds the lock at `path`.
#[cfg(unix)]
pub(super) fn lock_held(path: &Path) -> bool {
    matches!(try_lock(path, false), Ok(None))
}

/// Whether a daemon (running or starting) holds the lock at `path`, without opening it for
/// writing or creating it.
#[cfg(unix)]
pub(super) fn lock_held_read_only(path: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = fs::OpenOptions::new().read(true).open(path) else {
        return false;
    };
    // SAFETY: valid fd for the lifetime of `file`.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    rc != 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
}

/// The last lines of a log, for error messages.
pub(super) fn log_tail(log: &Path, lines: usize) -> String {
    let text = fs::read(log).unwrap_or_default();
    let text = String::from_utf8_lossy(&text[text.len().saturating_sub(64 * 1024)..]).into_owned();
    let tail: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
    tail[tail.len().saturating_sub(lines)..]
        .iter()
        .map(|l| l.strip_prefix("error: ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n  ")
}

/// A start failure recorded in the last few minutes, if any.
pub(super) fn recent_failure(marker: &Path) -> Option<String> {
    let age = fs::metadata(marker).ok()?.modified().ok()?.elapsed().unwrap_or_default();
    if age >= FAILURE_TTL {
        return None;
    }
    let reason = fs::read_to_string(marker).unwrap_or_default();
    Some(format!("{}; not retrying for {}s", reason.trim_end(), (FAILURE_TTL - age).as_secs()))
}

/// Environment for the daemon: what the worker and scpm need, without per-shell JVM
/// options (`JAVA_TOOL_OPTIONS`) or other noise from the terminal that started it.
pub(super) fn daemon_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| {
            let Some(k) = k.to_str() else { return false };
            matches!(k, "PATH" | "HOME" | "JAVA_HOME" | "LANG" | "TMPDIR" | "USER" | "LOGNAME")
                || ["SCPM_", "COURSIER_", "LC_"].iter().any(|p| k.starts_with(p))
                || k.to_ascii_lowercase().ends_with("_proxy")
        })
        .collect()
}

/// Output of `ps -o <field>= -p <pid>`.
pub(super) fn ps(pid: u32, field: &str) -> Option<String> {
    let out =
        std::process::Command::new("ps").args(["-o", &format!("{field}="), "-p", &pid.to_string()]).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// Daemon logs, most recently written first.
pub fn logs() -> Vec<PathBuf> {
    let Ok(dir) = dir() else { return Vec::new() };
    let mut logs: Vec<(SystemTime, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    logs.sort_by_key(|a| std::cmp::Reverse(a.0));
    logs.into_iter().map(|(_, p)| p).collect()
}

/// Spawns a thread; false if the system can't create one (it is then not run).
pub(super) fn spawn(f: impl FnOnce() + Send + 'static) -> bool {
    std::thread::Builder::new().spawn(f).is_ok()
}

/// Whether `peer_is_us` can really check the peer on this target.
const PEER_CHECKED: bool = cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "linux",
    target_os = "android"
));

/// Whether the peer of `conn` runs as the current user.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
pub(super) fn peer_is_us(conn: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: valid fd; the out-pointers live for the call.
    unsafe { libc::getpeereid(conn.as_raw_fd(), &mut uid, &mut gid) == 0 && uid == libc::getuid() }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn peer_is_us(conn: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: ucred is plain data; getsockopt writes at most `len` bytes into it.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        libc::getsockopt(
            conn.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
            && cred.uid == libc::getuid()
    }
}

/// Elsewhere the directory's permissions (0700) keep other users out.
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "linux",
        target_os = "android"
    ))
))]
pub(super) fn peer_is_us(_: &std::os::unix::net::UnixStream) -> bool {
    // Can't check: fail closed (management connections such as `daemon ls|stop` too).
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_sizes() {
        assert_eq!(parse_size("4g"), Some(4 << 30));
        assert_eq!(parse_size("2048M"), Some(2048 << 20));
        assert_eq!(parse_size("1k"), None, "too small");
        assert_eq!(parse_size("lots"), None);
        assert_eq!(parse_size("4gb"), None);
    }

    #[cfg(unix)]
    #[test]
    fn decode_object_rejects_positional_arrays() {
        use super::server::decode_object;
        use crate::rpc::compile::CancelParams;
        use crate::rpc::daemon::StopParams;
        assert_eq!(decode_object::<StopParams>(serde_json::json!([true])), None);
        assert_eq!(decode_object::<StopParams>(serde_json::json!(true)), None);
        assert_eq!(decode_object::<StopParams>(serde_json::json!({"force": true})), Some(StopParams { force: true }));
        assert_eq!(decode_object::<CancelParams>(serde_json::json!([1])), None);
        assert_eq!(
            decode_object::<CancelParams>(serde_json::json!({"requestId": 1})),
            Some(CancelParams { request_id: 1 })
        );
    }
}
