use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::compile::{self, Toolchain, WorkerHandle};
use crate::ide::file_uri;
use crate::lock;
use crate::report::{Diagnostic, Event, Mode, Reporter, Severity, TaskStatus};
use crate::testing::{self, CancelToken};
use crate::workspace::Variant;

use super::model::{Model, TargetRef};
use super::protocol::{internal, now_millis, uri_or_path};
use super::{
    INVALID_PARAMS, MSG_ERROR, MSG_INFO, MSG_LOG, MSG_WARNING, OUTPUT_GRACE, Rpc, STATUS_CANCELLED, STATUS_ERROR,
    STATUS_OK, Server, TEST_TIMEOUT_SECS,
};

/// One test-runner request: these suites (all when empty), limited to these cases (all when
/// empty). The runner applies `tests` to every suite of the request.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct TestRun {
    pub(super) suites: Vec<String>,
    pub(super) tests: Vec<String>,
}

/// Adds suites to a variant's runs: whole suites join the one run without case names; a suite
/// with chosen cases gets a run of its own.
pub(super) fn add_suites(runs: &mut Vec<TestRun>, suites: impl IntoIterator<Item = String>, tests: &[String]) {
    for suite in suites {
        if tests.is_empty() {
            match runs.iter_mut().find(|r| r.tests.is_empty()) {
                Some(r) if !r.suites.contains(&suite) => r.suites.push(suite),
                Some(_) => {}
                None => runs.push(TestRun { suites: vec![suite], tests: Vec::new() }),
            }
        } else {
            match runs.iter_mut().find(|r| r.suites == [suite.clone()] && !r.tests.is_empty()) {
                Some(r) => r.tests.extend(tests.iter().filter(|t| !r.tests.contains(t)).cloned().collect::<Vec<_>>()),
                None => runs.push(TestRun { suites: vec![suite], tests: tests.to_vec() }),
            }
        }
    }
}

struct Tasks {
    server: Arc<Server>,
    model: Arc<Model>,
    origin: Value,
    /// The request's own task, parent of the per-target ones.
    parent: String,
    /// The request's cancellation flag: tasks that stop because of it finish as cancelled.
    cancelled: Arc<AtomicBool>,
    state: Mutex<TaskState>,
}

#[derive(Default)]
struct TaskState {
    /// scpm task name → BSP task id, while the task runs.
    ids: HashMap<String, String>,
    /// Compile tasks already finished in this request: a later compile pass (a request compiling
    /// test and main targets makes two) reports them again as up to date; those repeats are
    /// dropped.
    finished: std::collections::HashSet<String>,
    diagnostics: HashMap<String, Vec<Diagnostic>>,
    /// Test counts per test task: passed, failed, ignored, cancelled, skipped.
    tests: HashMap<String, [u64; 5]>,
    done: u64,
}

impl Tasks {
    /// The BSP target of a scpm task (`core@jvm-3#compile`, `…#test-compile`, `…#test`, `…#run`).
    fn target(&self, task: &str) -> Option<(String, &'static str)> {
        let (variant, kind) = task.rsplit_once('#')?;
        let (test, kind) = match kind {
            "compile" => (false, "compile"),
            "test-compile" => (true, "compile"),
            "test" => (true, "test"),
            "run" => (false, "run"),
            _ => return None,
        };
        Some((self.model.uri(variant, test)?.clone(), kind))
    }

    fn start(&self, task: &str) -> String {
        let id = self.server.task_id();
        lock(&self.state).ids.insert(task.to_string(), id.clone());
        let (data_kind, message) = match self.target(task) {
            Some((uri, "compile")) => {
                (Some(("compile-task", json!({"target": {"uri": uri}}))), format!("Compiling {task}"))
            }
            Some((uri, "test")) => (Some(("test-task", json!({"target": {"uri": uri}}))), format!("Testing {task}")),
            _ => (None, format!("Running {task}")),
        };
        let mut params = json!({
            "taskId": {"id": id, "parents": [self.parent]},
            "originId": self.origin, "eventTime": now_millis(), "message": message,
        });
        if let Some((kind, data)) = data_kind {
            params["dataKind"] = kind.into();
            params["data"] = data;
        }
        self.server.notify("build/taskStart", params);
        id
    }

    fn on(&self, event: &Event) {
        match event {
            Event::TaskStart { task } | Event::TaskEnd { task, .. } if lock(&self.state).finished.contains(task) => {}
            Event::TaskStart { task } => {
                self.start(task);
            }
            Event::Diagnostic(d) => lock(&self.state).diagnostics.entry(d.task.clone()).or_default().push(d.clone()),
            Event::Log { task, level, message } => {
                let id = lock(&self.state).ids.get(task).cloned();
                let kind = match level.as_str() {
                    "error" => MSG_ERROR,
                    "warn" | "warning" => MSG_WARNING,
                    _ => MSG_LOG,
                };
                let mut params =
                    json!({"type": kind, "originId": self.origin, "message": crate::report::plain_text(message)});
                if let Some(id) = id {
                    params["task"] = json!({"id": id});
                }
                self.server.notify("build/logMessage", params);
            }
            Event::TestCase(t) => {
                let parent = lock(&self.state).ids.get(&t.task).cloned().unwrap_or_else(|| self.parent.clone());
                let slot = match t.status.as_str() {
                    "passed" | "success" => 0,
                    "failed" | "error" => 1,
                    "ignored" | "pending" => 2,
                    "canceled" => 3,
                    _ => 4,
                };
                lock(&self.state).tests.entry(t.task.clone()).or_default()[slot] += 1;
                let id = self.server.task_id();
                let name = format!("{}.{}", t.suite, t.name);
                let location = t.failure.as_ref().and_then(|f| {
                    let file = f.file.as_ref()?;
                    let line = f.line.unwrap_or(1).saturating_sub(1);
                    let pos = json!({"line": line, "character": 0});
                    Some(json!({"uri": file_uri(&self.model.ws.root.join(file)), "range": {"start": pos, "end": pos}}))
                });
                let task_id = json!({"id": id, "parents": [parent]});
                self.server.notify(
                    "build/taskStart",
                    json!({"taskId": task_id, "originId": self.origin, "eventTime": now_millis(),
                           "message": format!("Running {name}"), "dataKind": "test-start",
                           "data": {"displayName": name, "location": location}}),
                );
                let status = [1, 2, 3, 4, 5][slot];
                let mut data = json!({"displayName": name, "status": status});
                if let Some(f) = &t.failure {
                    data["message"] = f.message.clone().into();
                }
                if let Some(l) = location {
                    data["location"] = l;
                }
                self.server.notify(
                    "build/taskFinish",
                    json!({"taskId": task_id, "originId": self.origin, "eventTime": now_millis(),
                           "message": format!("{name} {}", t.status), "status": if slot == 1 { STATUS_ERROR } else { STATUS_OK },
                           "dataKind": "test-finish", "data": data}),
                );
            }
            Event::TaskEnd { task, status, duration_ms, message, .. } => {
                self.end(task, *status, *duration_ms, message.as_deref())
            }
            _ => {}
        }
    }

    fn end(&self, task: &str, status: TaskStatus, duration_ms: u64, message: Option<&str>) {
        let started = lock(&self.state).ids.get(task).cloned();
        let id = started.unwrap_or_else(|| self.start(task));
        {
            let mut state = lock(&self.state);
            state.ids.remove(task);
            // Only compile tasks repeat across passes; a variant's test task legitimately runs
            // once per runner request (per-suite selections), and each run is reported.
            if task.ends_with("#compile") || task.ends_with("#test-compile") {
                state.finished.insert(task.to_string());
            }
        }
        let target = self.target(task);
        // A task the cancel stopped (killed, or skipped after one was): cancelled, not an error.
        let status = match status {
            TaskStatus::Crashed | TaskStatus::Skipped | TaskStatus::Failed if self.cancelled.load(Ordering::SeqCst) => {
                TaskStatus::Cancelled
            }
            s => s,
        };
        let code = match status {
            TaskStatus::Ok | TaskStatus::UpToDate => STATUS_OK,
            TaskStatus::Cancelled => STATUS_CANCELLED,
            TaskStatus::Failed | TaskStatus::Crashed | TaskStatus::Skipped => STATUS_ERROR,
        };
        let text = match status {
            TaskStatus::Ok => format!("{task} done"),
            TaskStatus::UpToDate => format!("{task} up to date"),
            TaskStatus::Failed => format!("{task} failed"),
            TaskStatus::Skipped => format!("{task} skipped (an upstream target failed)"),
            TaskStatus::Cancelled => format!("{task} cancelled"),
            TaskStatus::Crashed => format!("{task} crashed: {}", message.unwrap_or("")),
        };
        if status == TaskStatus::Crashed
            && let Some(m) = message
        {
            self.server.log_message(MSG_ERROR, format!("{task} crashed: {m}"), Some(&self.origin));
        }
        let mut params = json!({"taskId": {"id": id, "parents": [self.parent]}, "originId": self.origin,
                                "eventTime": now_millis(), "message": text, "status": code});
        match target {
            Some((uri, "compile")) => {
                let diags = lock(&self.state).diagnostics.remove(task).unwrap_or_default();
                let diags = match status {
                    TaskStatus::Ok | TaskStatus::Failed => Some(diags),
                    // Nothing compiled: the task's current diagnostics are the persisted ones.
                    TaskStatus::UpToDate => Some(self.persisted(task)),
                    _ => None,
                };
                let (mut errors, mut warnings) = (0, 0);
                if let Some(diags) = diags {
                    errors = diags.iter().filter(|d| d.severity == Severity::Error).count();
                    warnings = diags.iter().filter(|d| d.severity == Severity::Warning).count();
                    self.server.publish(&self.model.ws.root, &uri, &self.origin, &diags);
                }
                params["dataKind"] = "compile-report".into();
                params["data"] = json!({"target": {"uri": uri}, "originId": self.origin, "errors": errors,
                                        "warnings": warnings, "time": duration_ms, "noOp": status == TaskStatus::UpToDate});
            }
            Some((uri, "test")) => {
                let c = lock(&self.state).tests.remove(task).unwrap_or_default();
                params["dataKind"] = "test-report".into();
                params["data"] = json!({"target": {"uri": uri}, "originId": self.origin, "passed": c[0], "failed": c[1],
                                        "ignored": c[2], "cancelled": c[3], "skipped": c[4], "time": duration_ms});
            }
            _ => {}
        }
        self.server.notify("build/taskFinish", params);
        let done = {
            let mut s = lock(&self.state);
            s.done += 1;
            s.done
        };
        self.server.notify(
            "build/taskProgress",
            json!({"taskId": {"id": self.parent}, "originId": self.origin, "eventTime": now_millis(),
                   "message": text, "progress": done, "unit": "tasks"}),
        );
    }

    /// Diagnostics `scpm compile` saved for an up-to-date task.
    fn persisted(&self, task: &str) -> Vec<Diagnostic> {
        let Some((variant, kind)) = task.rsplit_once('#') else { return Vec::new() };
        let name =
            if kind == "test-compile" { "test-fingerprint.diagnostics.json" } else { "fingerprint.diagnostics.json" };
        std::fs::read(self.model.ws.root.join(".scpm/out").join(variant).join(name))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
}

/// `refs` resolved against `model` (a build's own, which may have reloaded since the request
/// was checked): a target that no longer exists fails the build instead of being skipped.
fn current_targets(model: &Model, refs: &[TargetRef]) -> Result<Vec<TargetRef>, String> {
    refs.iter()
        .map(|r| {
            model.by_uri.get(&r.uri).cloned().ok_or_else(|| {
                format!("build target `{}` no longer exists (the workspace changed); re-import the build", r.uri)
            })
        })
        .collect()
}

/// A `buildTarget/run` request resolved against a model.
struct RunSpec {
    variant: Variant,
    main: String,
    args: Vec<String>,
    jvm_options: Vec<String>,
    env: Vec<(String, String)>,
    cwd: PathBuf,
}

fn run_spec(model: &Model, params: &Value) -> Rpc<RunSpec> {
    let target = Server::refs(model, &json!([params["target"]]), true)?.remove(0);
    let variant = model.variant(&target).clone();
    let data = (params["dataKind"] == "scala-main-class").then(|| params["data"].clone());
    let main = data
        .as_ref()
        .and_then(|d| d["class"].as_str().map(str::to_string))
        .or_else(|| variant.main_class.clone())
        .ok_or_else(|| (INVALID_PARAMS, format!("{} has no `mainClass`; pass a scala-main-class", variant.id)))?;
    let strings = |v: &Value| -> Vec<String> {
        v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
    };
    let args = match &data {
        Some(d) if d["arguments"].is_array() => strings(&d["arguments"]),
        _ => strings(&params["arguments"]),
    };
    // `scalaMainClasses` hands out the variant's own `jvmOptions`, and the launch adds them
    // again: a client echoing them back would apply each twice (two `-javaagent`s). Drop that
    // echoed prefix; options the client added are kept.
    let mut jvm_options = data.as_ref().map(|d| strings(&d["jvmOptions"])).unwrap_or_default();
    if jvm_options.starts_with(&variant.jvm_options) {
        jvm_options.drain(..variant.jvm_options.len());
    }
    let mut env: Vec<(String, String)> = params["environmentVariables"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect();
    if let Some(d) = &data {
        env.extend(strings(&d["environmentVariables"]).iter().filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        }));
    }
    let cwd = params["workingDirectory"].as_str().map(uri_or_path).unwrap_or_else(|| model.ws.root.clone());
    Ok(RunSpec { variant, main, args, jvm_options, env, cwd })
}

/// What a build body works with.
pub(super) struct Build<'a> {
    pub(super) server: &'a Arc<Server>,
    pub(super) model: &'a Arc<Model>,
    pub(super) tc: &'a Toolchain<'a>,
    pub(super) handle: &'a WorkerHandle<'a>,
    pub(super) reporter: &'a Arc<Reporter>,
    pub(super) flag: &'a Arc<AtomicBool>,
    pub(super) cancel: &'a CancelToken,
}

pub(super) fn kill_group(pid: u32) {
    #[cfg(unix)]
    // SAFETY: plain syscall on a process group we started.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    // No process groups: kill the process tree.
    #[cfg(not(unix))]
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

impl Server {
    /// Runs a build: one at a time, on the shared worker, holding the workspace's build lock,
    /// with a `build/taskStart`/`taskFinish` pair around it and run events turned into BSP
    /// notifications. Returns a `StatusCode`.
    pub(super) fn build(
        self: &Arc<Self>,
        key: &str,
        flag: &Arc<AtomicBool>,
        origin: &Value,
        title: &str,
        body: impl FnOnce(&Build) -> Result<bool, String>,
    ) -> Rpc<u8> {
        let _guard = lock(&self.build_lock);
        // Reset before publishing `current`: a cancel landing in between must not be undone.
        self.slot.reset_cancel();
        let test_cancel = Arc::new(CancelToken::new());
        self.register(key, test_cancel.clone())?;
        let result = (|| -> Rpc<u8> {
            if flag.load(Ordering::SeqCst) {
                return Ok(STATUS_CANCELLED);
            }
            let model = self.model_fresh()?;
            let Some(_ws_lock) = compile::workspace_lock_unless(&model.ws.root, flag).map_err(internal)? else {
                return Ok(STATUS_CANCELLED);
            };
            let parent = self.task_id();
            self.notify(
                "build/taskStart",
                json!({"taskId": {"id": parent}, "originId": origin, "eventTime": now_millis(), "message": title}),
            );
            let run = format!("{}-{}-bsp", now_millis(), std::process::id());
            let reporter = Arc::new(Reporter::new(Mode::Quiet, &model.ws.root, &run));
            let tasks = Arc::new(Tasks {
                server: self.clone(),
                model: model.clone(),
                origin: origin.clone(),
                parent: parent.clone(),
                cancelled: flag.clone(),
                state: Mutex::new(TaskState::default()),
            });
            {
                let tasks = tasks.clone();
                reporter.set_listener(move |e| tasks.on(e));
            }
            reporter.emit(Event::RunStart { run, command: title.to_string() });
            let started = std::time::Instant::now();
            let result = Toolchain::new(&model.ws, &model.lock).map_err(|e| e.to_string()).and_then(|tc| {
                let handle = WorkerHandle::shared(&tc, reporter.clone(), self.slot.clone(), false);
                let build = Build {
                    server: self,
                    model: &model,
                    tc: &tc,
                    handle: &handle,
                    reporter: &reporter,
                    flag,
                    cancel: &test_cancel,
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&build)))
                    .unwrap_or_else(|_| Err(format!("internal error in {title}")));
                handle.shutdown();
                result
            });
            let cancelled = flag.load(Ordering::SeqCst);
            let (ok, error) = match &result {
                Ok(ok) => (*ok, None),
                Err(e) => (false, Some(e.as_str())),
            };
            let run_error = error.map(crate::report::RunError::new);
            reporter.finish(title, ok, started.elapsed().as_millis() as u64, run_error.as_ref());
            if let Some(e) = error.filter(|_| !cancelled) {
                self.log_message(MSG_ERROR, e.to_string(), Some(origin));
                self.notify("build/showMessage", json!({"type": MSG_ERROR, "originId": origin, "message": e}));
            }
            let status = if cancelled {
                STATUS_CANCELLED
            } else if ok {
                STATUS_OK
            } else {
                STATUS_ERROR
            };
            self.notify(
                "build/taskFinish",
                json!({"taskId": {"id": parent}, "originId": origin, "eventTime": now_millis(),
                       "message": format!("{title}: {}", match status { STATUS_OK => "ok", STATUS_CANCELLED => "cancelled", _ => "failed" }),
                       "status": status}),
            );
            Ok(status)
        })();
        *lock(&self.current) = None;
        result
    }

    pub(super) fn compile(self: &Arc<Self>, params: &Value, key: &str, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let origin = params.get("originId").cloned().unwrap_or(Value::Null);
        let refs = Self::refs(&*self.model_fresh()?, &params["targets"], true)?;
        // Nothing to compile (Metals pings with an empty compile): no need to wait for a build.
        if refs.is_empty() {
            return Ok(json!({"originId": origin, "statusCode": STATUS_OK}));
        }
        let status = self.build(key, flag, &origin, "compile", |b| {
            // The build's own model (it may have reloaded): a target gone since is an error.
            let refs = current_targets(b.model, &refs)?;
            let tests: BTreeSet<String> = refs.iter().filter(|r| r.test).map(|r| r.variant.clone()).collect();
            let mains: BTreeSet<String> =
                refs.iter().filter(|r| !r.test && !tests.contains(&r.variant)).map(|r| r.variant.clone()).collect();
            let mut ok = true;
            for (set, with_tests) in [(tests, true), (mains, false)] {
                if set.is_empty() || b.flag.load(Ordering::SeqCst) {
                    continue;
                }
                let scope = compile::Scope { tests: with_tests, runtime: false };
                ok &= compile::compile(b.tc, &b.model.graph, &set, scope, b.handle).map_err(|e| e.to_string())?;
            }
            Ok(ok)
        })?;
        Ok(json!({"originId": origin, "statusCode": status}))
    }

    pub(super) fn test(self: &Arc<Self>, params: &Value, key: &str, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let origin = params.get("originId").cloned().unwrap_or(Value::Null);
        let model = self.model_fresh()?;
        let refs = Self::refs(&model, &params["targets"], true)?;
        // Which suites (and cases) to run, per variant; absent = all. Test names apply to every
        // suite of a runner request, so whole suites share one run and each suite with chosen
        // cases gets its own (selecting `A.foo` and `B.bar` must not also run `A.bar`).
        let mut selection: HashMap<String, Vec<TestRun>> = HashMap::new();
        let mut only_listed = false;
        match params["dataKind"].as_str() {
            Some("scala-test") => {
                let listed = params.pointer("/data/testClasses").and_then(Value::as_array);
                // A selection was given: only what it names runs, even if that is nothing current.
                only_listed = listed.is_some_and(|l| !l.is_empty());
                for item in listed.into_iter().flatten() {
                    let uri = item.pointer("/target/uri").and_then(Value::as_str).unwrap_or_default();
                    if let Some(r) = model.by_uri.get(uri) {
                        let classes = item["classes"].as_array().into_iter().flatten().filter_map(Value::as_str);
                        add_suites(selection.entry(r.variant.clone()).or_default(), classes.map(str::to_string), &[]);
                    }
                }
            }
            Some("scala-test-suites") => {
                let classes: Vec<String> = params["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                for r in &refs {
                    add_suites(selection.entry(r.variant.clone()).or_default(), classes.iter().cloned(), &[]);
                }
            }
            Some("scala-test-suites-selection") => {
                for suite in params.pointer("/data/suites").and_then(Value::as_array).into_iter().flatten() {
                    let tests: Vec<String> = suite["tests"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    for r in &refs {
                        let runs = selection.entry(r.variant.clone()).or_default();
                        add_suites(runs, suite["className"].as_str().map(str::to_string), &tests);
                    }
                }
            }
            _ => {}
        }
        if only_listed && selection.is_empty() {
            return Err((
                INVALID_PARAMS,
                "the scala-test selection names no current build target (re-run test discovery)".into(),
            ));
        }
        let status = self.build(key, flag, &origin, "test", |b| {
            let variants: BTreeSet<String> = current_targets(b.model, &refs)?
                .into_iter()
                .map(|r| r.variant)
                .filter(|v| !only_listed || selection.contains_key(v))
                .collect();
            let with_tests = testing::with_tests(b.tc, &variants).map_err(|e| e.to_string())?;
            let runner_cp = if with_tests.is_empty() {
                Vec::new()
            } else {
                testing::runner_classpath(b.tc).map_err(|e| e.to_string())?
            };
            testing::clear_reports(b.tc, &with_tests);
            let scope = compile::Scope { tests: true, runtime: true };
            if !compile::compile(b.tc, &b.model.graph, &variants, scope, b.handle).map_err(|e| e.to_string())? {
                return Ok(false);
            }
            if with_tests.is_empty() {
                b.server.log_message(MSG_INFO, "no test sources in the selected targets".into(), Some(&origin));
                return Ok(true);
            }
            let mut ok = true;
            for v in with_tests {
                if b.flag.load(Ordering::SeqCst) {
                    return Ok(false);
                }
                let runs = selection.get(&v.id).cloned().unwrap_or_else(|| vec![TestRun::default()]);
                for (i, run) in runs.into_iter().enumerate() {
                    if b.flag.load(Ordering::SeqCst) {
                        return Ok(false);
                    }
                    let opts = testing::TestOptions {
                        filters: run.suites,
                        test_names: run.tests,
                        timeout: Some(std::time::Duration::from_secs(TEST_TIMEOUT_SECS)),
                        // Each run keeps its own report: an earlier failure must not be overwritten.
                        report_name: (i > 0).then(|| format!("junit-{}.xml", i + 1)),
                        ..Default::default()
                    };
                    ok &= testing::run_tests(b.tc, &[v], &runner_cp, &opts, b.reporter, b.cancel);
                }
            }
            Ok(ok)
        })?;
        Ok(json!({"originId": origin, "statusCode": status}))
    }

    pub(super) fn run(self: &Arc<Self>, params: &Value, key: &str, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let origin = params.get("originId").cloned().unwrap_or(Value::Null);
        // Checked now for a quick answer, and again against the build's own model.
        run_spec(&*self.model_fresh()?, params)?;
        let status = self.build(key, flag, &origin, "run", |b| {
            let spec = run_spec(b.model, params).map_err(|(_, m)| m)?;
            let v = &spec.variant;
            let target_set: BTreeSet<String> = [v.id.clone()].into();
            let scope = compile::Scope { tests: false, runtime: true };
            if !compile::compile(b.tc, &b.model.graph, &target_set, scope, b.handle).map_err(|e| e.to_string())? {
                return Ok(false);
            }
            let task = format!("{}#run", v.id);
            b.reporter.emit(Event::TaskStart { task: task.clone() });
            let started = std::time::Instant::now();
            let result = b.server.run_program(b, &spec, &task);
            let (status, message) = match &result {
                Ok(0) => (TaskStatus::Ok, None),
                Ok(code) => (TaskStatus::Failed, Some(format!("exited with code {code}"))),
                Err(e) => (TaskStatus::Crashed, Some(e.clone())),
            };
            let status = if b.flag.load(Ordering::SeqCst) { TaskStatus::Cancelled } else { status };
            if let Some(m) = &message {
                b.reporter.emit(Event::Log {
                    task: task.clone(),
                    level: "error".into(),
                    message: format!("{} {m}", spec.main),
                });
            }
            b.reporter.emit(Event::TaskEnd {
                task,
                status,
                duration_ms: started.elapsed().as_millis() as u64,
                message,
                compiled_sources: None,
            });
            Ok(status == TaskStatus::Ok)
        })?;
        Ok(json!({"originId": origin, "statusCode": status}))
    }

    /// Runs a program like `scpm run`, its output becoming `build/logMessage`s. Returns its
    /// exit code (-1 if it was killed).
    ///
    /// The run ends when the JVM exits. Background processes it started may keep its output
    /// open: after a grace period they are stopped with its process group, so the build (and
    /// its locks) never wait for them.
    fn run_program(&self, b: &Build, spec: &RunSpec, task: &str) -> Result<i32, String> {
        let mut cmd = testing::main_command(b.tc, &spec.variant, &spec.main, &spec.jvm_options, &spec.args)
            .map_err(|e| e.to_string())?;
        cmd.envs(spec.env.iter().cloned())
            .current_dir(&spec.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| format!("cannot start java: {e}"))?;
        *lock(&self.program) = Some(child.id());
        // A cancel that came before the program was registered.
        if b.flag.load(Ordering::SeqCst) {
            kill_group(child.id());
        }
        let pipes: Vec<(Box<dyn Read + Send>, &str)> = vec![
            (Box::new(child.stdout.take().expect("piped")), "info"),
            (Box::new(child.stderr.take().expect("piped")), "error"),
        ];
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        for (pipe, level) in pipes {
            let (reporter, task, done) = (b.reporter.clone(), task.to_string(), done_tx.clone());
            std::thread::spawn(move || {
                // Byte lines decoded lossily: one invalid UTF-8 line mustn't stop forwarding (and
                // close the pipe on the program).
                for line in BufReader::new(pipe).split(b'\n') {
                    let Ok(line) = line else { break };
                    let line = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line)).into_owned();
                    reporter.emit(Event::Log { task: task.clone(), level: level.into(), message: line });
                }
                let _ = done.send(());
            });
        }
        drop(done_tx);
        let status = child.wait().map_err(|e| e.to_string());
        // Output still in the pipes is read; a background process holding them open is not
        // waited for.
        let drained = |limit: std::time::Duration| {
            let deadline = std::time::Instant::now() + limit;
            (0..2).all(|_| done_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).is_ok())
        };
        if !drained(OUTPUT_GRACE) {
            kill_group(child.id());
            b.server.log_message(
                MSG_WARNING,
                format!("{} exited, but a process it started kept its output open; stopped it", spec.main),
                None,
            );
            drained(OUTPUT_GRACE);
        }
        *lock(&self.program) = None;
        Ok(status?.code().unwrap_or(-1))
    }

    pub(super) fn clean_cache(self: &Arc<Self>, params: &Value, key: &str, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let model = self.model_fresh()?;
        let refs = Self::refs(&model, &params["targets"], true)?;
        let _guard = lock(&self.build_lock);
        if flag.load(Ordering::SeqCst) {
            return Ok(json!({"cleaned": false}));
        }
        self.register(key, Arc::new(CancelToken::new()))?;
        let lock_file = compile::workspace_lock_unless(&model.ws.root, flag);
        *lock(&self.current) = None;
        let Some(_ws_lock) = lock_file.map_err(internal)? else { return Ok(json!({"cleaned": false})) };
        let mut failed = Vec::new();
        for r in &refs {
            let out = model.ws.root.join(".scpm/out").join(&r.variant);
            let names: &[&str] = if r.test {
                &[
                    "test-classes",
                    "test-classes.json",
                    "test-analysis.zip",
                    "test-fingerprint",
                    "test-fingerprint.diagnostics.json",
                    "test-reports",
                ]
            } else {
                &["classes", "analysis.zip", "fingerprint", "fingerprint.diagnostics.json"]
            };
            for name in names {
                if flag.load(Ordering::SeqCst) {
                    return Ok(json!({"cleaned": false, "message": "cancelled"}));
                }
                let p = out.join(name);
                let removed = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
                if let Err(e) = removed
                    && e.kind() != io::ErrorKind::NotFound
                {
                    failed.push(format!("{}: {e}", p.display()));
                }
            }
        }
        if failed.is_empty() {
            Ok(json!({"cleaned": true, "message": format!("cleaned {} target(s)", refs.len())}))
        } else {
            Ok(json!({"cleaned": false, "message": failed.join("; ")}))
        }
    }
}
