//! Headless dispatch behind the existing synchronous job adapter. Spawn on
//! the blocking pool, service pipes and wait on Tokio, then validate and
//! deliver reports off-reactor. No frame or exit status implies success.
use super::{
    HeadlessCommand, HeadlessOptions, build_headless_command,
    stream::{ClaudeStreamDecoder, MAX_FRAMES, MAX_STREAM_BYTES},
};
use crate::{
    jsjson::{self, Document},
    store::{
        Result, StoreError,
        jobs::{self, Adapter, Sources},
    },
};
use indexmap::IndexMap;
use nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::{Pid, read},
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io,
    os::{fd::AsFd, unix::process::ExitStatusExt},
    process::Stdio,
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    runtime::Handle,
    sync::Notify,
};

pub struct HeadlessOutcome {
    pub frames: Vec<Document>,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}
pub struct Interpretation {
    pub result: Value,
    pub usage: Option<Value>,
}
pub type Interpreter = dyn Fn(&HeadlessOutcome) -> Interpretation + Send + Sync;
pub type Spawn = dyn Fn(&HeadlessCommand) -> io::Result<Child> + Send + Sync;
pub type Listener = dyn Fn(&Value) + Send + Sync;

pub fn unverified_result(_: &HeadlessOutcome) -> Interpretation {
    failed(
        "Claude structured result interpretation is unverified: the stream-json frame schema and exit semantics are not established, so no terminal outcome can be derived without fabricating provider behaviour",
    )
}
fn failed(message: &str) -> Interpretation {
    Interpretation {
        result: json!({"outcome":"failed","error":{"code":"DISPATCH_REJECTED","message":message},"artifacts":[]}),
        usage: None,
    }
}
pub fn host_spawn(command: &HeadlessCommand) -> io::Result<Child> {
    Command::new(&command.executable)
        .args(
            command
                .args
                .iter()
                .map(|s| jsjson::node_utf8(s).into_owned()),
        )
        .current_dir(&command.cwd)
        .env_clear()
        .envs(&command.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

#[derive(Default)]
struct Running {
    cancelled: bool,
    reason: Option<String>,
    terminate: Arc<Notify>,
}
#[derive(Default)]
struct State {
    running: HashMap<String, Running>,
    seen: HashSet<String>,
    listeners: IndexMap<usize, Arc<Listener>>,
    next: usize,
}

#[derive(Clone)]
pub struct ClaudeJobDispatchAdapter {
    state: Arc<Mutex<State>>,
    runtime: Handle,
    options: Arc<HeadlessOptions>,
    pub sources: Sources,
    pub spawn: Arc<Spawn>,
    pub interpret: Arc<Interpreter>,
}
impl ClaudeJobDispatchAdapter {
    pub fn new(runtime: Handle, options: HeadlessOptions) -> Self {
        Self {
            state: Default::default(),
            runtime,
            options: Arc::new(options),
            sources: Sources::default(),
            spawn: Arc::new(host_spawn),
            interpret: Arc::new(unverified_result),
        }
    }
    // P2-MERGE(rt-jobs): subscribe once, enqueue reports to the serialized
    // JobControlPlane::report path. No listener runs with state locked.
    pub fn on_report(&self, listener: Arc<Listener>) -> usize {
        let mut state = self.state.lock();
        if let Some((id, _)) = state
            .listeners
            .iter()
            .find(|(_, l)| Arc::ptr_eq(l, &listener))
        {
            return *id;
        }
        let id = state.next;
        state.next += 1;
        state.listeners.insert(id, listener);
        id
    }
    pub fn unsubscribe(&self, id: usize) {
        self.state.lock().listeners.shift_remove(&id);
    }
    pub fn dispatch_job(&self, request: &Value) -> Result<Value> {
        let id = super::required(request, "jobId")?.to_owned();
        let correlation = super::required(request, "correlationId")?.to_owned();
        if !jobs::schema::uuid(&id) || !jobs::schema::uuid(&correlation) {
            return Err(StoreError::Invalid("Invalid UUID"));
        }
        let duplicate = || {
            super::error(
                "DISPATCH_REJECTED",
                format!("Job {id} was already dispatched"),
            )
        };
        if self.state.lock().seen.contains(&id) {
            return Err(duplicate());
        }
        let command = build_headless_command(&request["request"], &self.options)?;
        let entry = Running::default();
        let terminate = entry.terminate.clone();
        let child = {
            let mut state = self.state.lock();
            if !state.seen.insert(id.clone()) {
                return Err(duplicate());
            }
            let _context = self.runtime.enter();
            let child = (self.spawn)(&command)?;
            state.running.insert(id.clone(), entry);
            child
        };
        let accepted = json!({"schemaVersion":1,"jobId":id,"acceptedAt":self.sources.now()});
        let adapter = self.clone();
        let stdin = jsjson::node_utf8(&command.stdin).into_owned();
        self.runtime.spawn(async move {
            let capture = capture(child, stdin, terminate).await;
            let Some(entry) = adapter.state.lock().running.remove(&id) else {
                return;
            };
            tokio::task::spawn_blocking(move || {
                let interpretation = if entry.cancelled {
                    let mut result = json!({"outcome":"cancelled"});
                    if let Some(reason) = entry.reason {
                        result["reason"] = reason.into();
                    }
                    Interpretation {
                        result,
                        usage: None,
                    }
                } else {
                    match capture.decode() {
                        Ok(outcome) => (adapter.interpret)(&outcome),
                        Err(e) => failed(&e.to_string()),
                    }
                };
                adapter.emit(&id, &correlation, interpretation);
            })
            .await
            .ok();
        });
        Ok(accepted)
    }
    fn emit(&self, id: &str, correlation: &str, interpretation: Interpretation) {
        let mut report = json!({"schemaVersion":1,"jobId":id,"correlationId":correlation,
            "reportedAt":self.sources.now(),"result":interpretation.result});
        if let Some(usage) = interpretation.usage {
            report["usage"] = usage;
        }
        let validated = jobs::schema::params("job.report", &json!({"report":report}));
        let report = match validated {
            Ok(wrapper) => wrapper["report"].clone(),
            Err(_) => {
                tracing::error!("Rejected invalid Claude job interpretation");
                return;
            }
        };
        let listeners: Vec<_> = self.state.lock().listeners.values().cloned().collect();
        for notify in listeners {
            notify(&report);
        }
    }
    pub fn cancel_job(&self, request: &Value) -> Result<Value> {
        let id = super::required(request, "jobId")?;
        if !jobs::schema::uuid(id) {
            return Err(StoreError::Invalid("Invalid UUID"));
        }
        let mut state = self.state.lock();
        if let Some(entry) = state.running.get_mut(id) {
            entry.cancelled = true;
            if let Some(reason) = request["reason"].as_str() {
                entry.reason = Some(reason.into());
            }
            entry.terminate.notify_one();
            Ok(json!({"accepted":true,"jobId":id}))
        } else {
            let code = if state.seen.contains(id) {
                "JOB_ALREADY_TERMINAL"
            } else {
                "JOB_NOT_FOUND"
            };
            Ok(json!({"accepted":false,"jobId":id,"code":code}))
        }
    }
}
impl Adapter for ClaudeJobDispatchAdapter {
    fn dispatch(&self, request: &Value) -> std::result::Result<(), String> {
        self.dispatch_job(request)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    fn cancel(&self, request: &Value) -> Result<Value> {
        self.cancel_job(request)
    }
}

#[derive(Default)]
struct Capture {
    stdout: Vec<u8>,
    stderr: String,
    status: Option<std::process::ExitStatus>,
    failure: Option<&'static str>,
}
impl Capture {
    fn decode(self) -> Result<HeadlessOutcome> {
        if let Some(reason) = self.failure {
            return Err(StoreError::Invalid(reason));
        }
        let mut decoder = ClaudeStreamDecoder::default();
        let mut frames = decoder.push(&self.stdout)?;
        frames.extend(decoder.flush());
        if frames.len() > MAX_FRAMES {
            return Err(StoreError::Invalid("Claude stream exceeds capture limit"));
        }
        Ok(HeadlessOutcome {
            frames,
            stderr: self.stderr,
            exit_code: self.status.and_then(|s| s.code()),
            signal: self
                .status
                .and_then(|s| s.signal())
                .and_then(|n| Signal::try_from(n).ok())
                .map(|s| s.as_str().into()),
        })
    }
}
// A fast child can exit before Tokio delivers the pipe readiness edge.
// The descriptors are nonblocking. Drain bytes already written without
// waiting for EOF from an unrelated descendant that inherited the pipe.
fn drain(stream: &impl AsFd, mut append: impl FnMut(&[u8]) -> usize) -> Option<&'static str> {
    let mut buffer = [0; 8192];
    loop {
        match read(stream, &mut buffer) {
            Ok(0) | Err(Errno::EAGAIN) => return None,
            Err(Errno::EINTR) => continue,
            Err(_) => return Some("Could not read Claude output"),
            Ok(n) => {
                if append(&buffer[..n]) > MAX_STREAM_BYTES {
                    return Some("Claude stream exceeds capture limit");
                }
            }
        }
    }
}

async fn capture(mut child: Child, stdin: String, terminate: Arc<Notify>) -> Capture {
    let mut capture = Capture::default();
    let (Some(mut input), Some(mut out), Some(mut err)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill().await;
        capture.failure = Some("Claude job requires piped stdio");
        return capture;
    };
    let writer = tokio::spawn(async move {
        let _ = input.write_all(stdin.as_bytes()).await;
    });
    let (mut stdout, mut stderr) = ([0u8; 8192], [0u8; 8192]);
    let (mut out_open, mut err_open) = (true, true);
    loop {
        tokio::select! {
            biased;
            _=terminate.notified()=>{
                // Only this task can reap this child. Never signal a PID
                // obtained before a concurrent wait.
                if let Some(pid)=child.id() {let _=kill(Pid::from_raw(pid as i32),Signal::SIGTERM);}
            }
            n=out.read(&mut stdout),if out_open=>match n {
                Ok(0)=>out_open=false,
                Ok(n)=>capture.stdout.extend_from_slice(&stdout[..n]),
                Err(_)=>capture.failure=Some("Could not read Claude stdout"),
            },
            n=err.read(&mut stderr),if err_open=>match n {
                Ok(0)=>err_open=false,
                Ok(n)=>capture.stderr.push_str(&String::from_utf8_lossy(&stderr[..n])),
                Err(_)=>capture.failure=Some("Could not read Claude stderr"),
            },
            status = child.wait() => {
                capture.status = status.ok();
                if capture.status.is_none() {
                    capture.failure = Some("Could not wait for Claude job");
                } else {
                    capture.failure = drain(&out, |bytes| {
                        capture.stdout.extend_from_slice(bytes);
                        capture.stdout.len()
                    }).or_else(|| drain(&err, |bytes| {
                        capture.stderr.push_str(&String::from_utf8_lossy(bytes));
                        capture.stderr.len()
                    }));
                }
                break;
            }
        }
        if capture.stdout.len() > MAX_STREAM_BYTES || capture.stderr.len() > MAX_STREAM_BYTES {
            capture.failure = Some("Claude stream exceeds capture limit");
        }
        if capture.failure.is_some() {
            let _ = child.kill().await;
            break;
        }
    }
    writer.abort();
    capture
}
