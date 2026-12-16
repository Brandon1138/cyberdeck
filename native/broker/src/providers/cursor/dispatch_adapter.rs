use super::super::{Environment, LaunchSpec, ProviderError, Result, source_environment};
use super::{
    commands,
    stream_codec::{CursorStreamDecoder, CursorStreamFrame, MAX_STREAM_BYTES},
};
use crate::{
    jsjson,
    store::jobs::{Sources, schema},
};
use indexmap::IndexMap;
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::watch,
};

pub struct Cursor;
pub type CursorJobDispatchAdapter = JobDispatchAdapter<Cursor>;
pub struct CursorHeadlessOutcome {
    pub frames: Vec<CursorStreamFrame>,
    pub stderr: String,
}

pub struct Interpretation {
    pub result: Value,
    pub usage: Option<Value>,
}
impl Interpretation {
    pub fn from_result(result: Value) -> Self {
        Self {
            result,
            usage: None,
        }
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::from_result(
            json!({"outcome":"failed","error":{"code":"DISPATCH_REJECTED","message":message.into()},"artifacts":[]}),
        )
    }
}

pub trait DispatchProvider: Send + Sync + 'static {
    type Output;
    const ID: &'static str;
    const NAME: &'static str;
    const DEFAULT_LIMIT: usize;
    fn build(request: &Value, source: &Environment, partial: bool) -> Result<LaunchSpec>;
    fn interpret(
        out: Vec<u8>,
        err: Vec<u8>,
        code: i32,
        interpreter: &dyn Fn(Self::Output) -> Interpretation,
    ) -> Interpretation;
    fn unverified(out: Self::Output) -> Interpretation;
}
impl DispatchProvider for Cursor {
    type Output = CursorHeadlessOutcome;
    const ID: &'static str = "cursor";
    const NAME: &'static str = "Cursor";
    const DEFAULT_LIMIT: usize = MAX_STREAM_BYTES;
    fn build(request: &Value, source: &Environment, partial: bool) -> Result<LaunchSpec> {
        commands::build_headless_command(request, source, partial)
    }
    fn unverified(_: Self::Output) -> Interpretation {
        Interpretation::failed(
            "Cursor structured result interpretation is live-unverified: stream-json is documented, but its frame schema and terminal-result fields have not been established",
        )
    }
    fn interpret(
        out: Vec<u8>,
        err: Vec<u8>,
        code: i32,
        interpreter: &dyn Fn(Self::Output) -> Interpretation,
    ) -> Interpretation {
        let stderr = String::from_utf8_lossy(&err).into_owned();
        if code != 0 {
            return failed_exit(Self::NAME, code, &stderr);
        }
        let mut decoder = CursorStreamDecoder::default();
        // A byte limit alone still allows millions of tiny decoded frames.
        // Parse in bounded slices and stop at the first malformed record.
        let mut frames = Vec::new();
        for chunk in out.chunks(8192).chain(std::iter::once(b"\n".as_slice())) {
            let batch = match decoder.push(chunk) {
                Ok(f) => f,
                Err(e) => return Interpretation::failed(e.message),
            };
            if batch
                .iter()
                .any(|f| matches!(f, CursorStreamFrame::Malformed { .. }))
            {
                return Interpretation::failed(
                    "Cursor stream-json output contained a malformed or truncated frame",
                );
            }
            if frames.len() + batch.len() > 65536 {
                return Interpretation::failed(
                    "Cursor stream-json output exceeded the bounded 65536 frame limit",
                );
            }
            frames.extend(batch);
        }
        interpreter(CursorHeadlessOutcome { frames, stderr })
    }
}
pub(crate) fn failed_exit(provider: &str, code: i32, stderr: &str) -> Interpretation {
    let detail = if stderr.trim().is_empty() {
        String::new()
    } else {
        format!(": {}", stderr.trim())
    };
    Interpretation::failed(format!(
        "{provider} process exited with code {code}{detail}"
    ))
}

type Spawn = Arc<dyn Fn(&LaunchSpec) -> Command + Send + Sync>;
type Interpreter<P> = Arc<dyn Fn(<P as DispatchProvider>::Output) -> Interpretation + Send + Sync>;
type Listener = Arc<dyn Fn(&Value) + Send + Sync>;
pub struct DispatchOptions<P: DispatchProvider> {
    pub source: Environment,
    pub stream_partial_output: bool,
    pub timeout_ms: Option<f64>,
    pub max_output_bytes: Option<usize>,
    pub clock: Sources,
    pub command: Spawn,
    pub interpreter: Interpreter<P>,
}
impl<P: DispatchProvider> Default for DispatchOptions<P> {
    fn default() -> Self {
        Self {
            source: source_environment(),
            stream_partial_output: false,
            timeout_ms: None,
            max_output_bytes: None,
            clock: Sources::default(),
            command: Arc::new(|spec| {
                let mut cmd = spec.command();
                cmd.args(spec.args.iter().map(|s| jsjson::node_utf8(s).into_owned()));
                cmd
            }),
            interpreter: Arc::new(P::unverified),
        }
    }
}

#[derive(Default)]
struct State {
    running: HashMap<String, watch::Sender<Option<Option<String>>>>,
    seen: HashSet<String>,
    listeners: IndexMap<u64, Listener>,
    next: u64,
}
pub struct JobDispatchAdapter<P: DispatchProvider> {
    options: Arc<DispatchOptions<P>>,
    state: Arc<Mutex<State>>,
}
impl<P: DispatchProvider> JobDispatchAdapter<P> {
    pub fn new(options: DispatchOptions<P>) -> Result<Self> {
        if options
            .timeout_ms
            .is_some_and(|t| !t.is_finite() || t <= 0.0)
        {
            return Err(ProviderError::new(
                "timeoutMs must be a positive finite number",
            ));
        }
        if options
            .max_output_bytes
            .is_some_and(|b| b == 0 || b as u64 > jsjson::MAX_SAFE_INTEGER)
        {
            return Err(ProviderError::new(
                "maxOutputBytes must be a positive safe integer",
            ));
        }
        Ok(Self {
            options: Arc::new(options),
            state: Arc::default(),
        })
    }
    pub fn provider(&self) -> &'static str {
        P::ID
    }
    pub fn active_job_count(&self) -> usize {
        self.state.lock().running.len()
    }
    pub fn on_report(&self, listener: Listener) -> impl FnOnce() + Send + 'static + use<P> {
        let state = self.state.clone();
        let id = {
            let mut s = state.lock();
            s.next += 1;
            let id = s.next;
            s.listeners.insert(id, listener);
            id
        };
        move || {
            state.lock().listeners.shift_remove(&id);
        }
    }
    pub async fn dispatch(&self, request: &Value) -> Result<Value> {
        let job = super::super::field(request, "jobId")?.to_owned();
        let correlation = super::super::field(request, "correlationId")?.to_owned();
        let duplicate = || ProviderError::new(format!("Job {job} was already dispatched"));
        if self.state.lock().seen.contains(&job) {
            return Err(duplicate());
        }
        let options = self.options.clone();
        let body = jsjson::clone_value(&request["request"]);
        let spec = super::super::blocking(move || {
            P::build(&body, &options.source, options.stream_partial_output)
        })
        .await?;
        let (sender, receiver) = watch::channel(None);
        {
            let mut state = self.state.lock();
            if !state.seen.insert(job.clone()) {
                return Err(duplicate());
            }
            state.running.insert(job.clone(), sender);
        }
        let child = (self.options.command)(&spec)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let accepted = json!({"schemaVersion":1,"jobId":job,"acceptedAt":self.options.clock.now()});
        let state = self.state.clone();
        let options = self.options.clone();
        tokio::spawn(async move {
            let mut result = match child {
                Err(e) => {
                    let detail = match e.kind() {
                        std::io::ErrorKind::NotFound => format!("spawn {} ENOENT", spec.executable),
                        std::io::ErrorKind::PermissionDenied => {
                            format!("spawn {} EACCES", spec.executable)
                        }
                        _ => e.to_string(),
                    };
                    Interpretation::failed(format!("{} process error: {detail}", P::NAME))
                }
                Ok(child) => monitor(child, receiver, &options).await,
            };
            let listeners = {
                let mut s = state.lock();
                // A custom interpreter may run on another thread. Honor any
                // accepted cancellation up to the atomic terminal transition.
                if let Some(tx) = s.running.remove(&job)
                    && let Some(reason) = tx.borrow().clone()
                {
                    result = cancelled(reason);
                }
                s.listeners.values().cloned().collect::<Vec<_>>()
            };
            let mut report = json!({"schemaVersion":1,"jobId":job,"correlationId":correlation,"reportedAt":options.clock.now()});
            report["result"] = result.result;
            if let Some(usage) = result.usage {
                report["usage"] = usage;
            }
            // P2-MERGE(rt-jobs): subscribe once, before dispatch, and reconcile
            // this report via the control plane. Never synthesize successful output.
            let mut envelope = json!({});
            envelope["report"] = report;
            match schema::params("job.report", &envelope) {
                Ok(parsed) => {
                    for listener in listeners {
                        listener(&parsed["report"]);
                    }
                }
                Err(_) => tracing::error!(provider = P::ID, "invalid provider job report"),
            }
        });
        Ok(accepted)
    }
    pub fn cancel(&self, job: &str, reason: Option<&str>) -> Value {
        let state = self.state.lock();
        if let Some(tx) = state.running.get(job) {
            if P::ID == "cursor" || tx.borrow().is_none() {
                let reason = reason
                    .map(String::from)
                    .or_else(|| tx.borrow().clone().flatten());
                tx.send_replace(Some(reason));
            }
            return json!({"accepted":true,"jobId":job});
        }
        let code = if state.seen.contains(job) {
            "JOB_ALREADY_TERMINAL"
        } else {
            "JOB_NOT_FOUND"
        };
        json!({"accepted":false,"jobId":job,"code":code})
    }
}
fn terminate(child: &Child) {
    if let Some(id) = child.id() {
        let _ = kill(Pid::from_raw(id as i32), Signal::SIGTERM);
    }
}
fn cancelled(reason: Option<String>) -> Interpretation {
    let mut result = json!({"outcome":"cancelled"});
    if let Some(reason) = reason {
        result["reason"] = reason.into();
    }
    Interpretation::from_result(result)
}

// Cursor settles on process exit, unlike agy's stdio close. The child can
// exit before Tokio observes the final readiness event. Drain only the bytes
// available now on its nonblocking pipe; a descendant may still hold it open.
fn drain_at_exit(
    pipe: &impl std::os::fd::AsFd,
    data: &mut Vec<u8>,
    limit: usize,
    stream: &str,
) -> Result<()> {
    let mut buffer = [0; 8192];
    loop {
        match nix::unistd::read(pipe, &mut buffer) {
            Ok(0) | Err(nix::errno::Errno::EAGAIN) => return Ok(()),
            Err(nix::errno::Errno::EINTR) => continue,
            Ok(n) if data.len() + n <= limit => data.extend_from_slice(&buffer[..n]),
            Ok(_) => {
                return Err(ProviderError::new(format!(
                    "Cursor {stream} rejected: Cursor output exceeded the bounded {limit} byte limit"
                )));
            }
            Err(e) => return Err(ProviderError::new(format!("Cursor process error: {e}"))),
        }
    }
}
async fn monitor<P: DispatchProvider>(
    mut child: Child,
    mut signal: watch::Receiver<Option<Option<String>>>,
    options: &DispatchOptions<P>,
) -> Interpretation {
    drop(child.stdin.take()); // empty pipe, exactly once
    let Some(mut out) = child.stdout.take() else {
        return Interpretation::failed("Missing stdout");
    };
    let Some(mut err) = child.stderr.take() else {
        return Interpretation::failed("Missing stderr");
    };
    let timer = tokio::time::sleep(Duration::from_millis(
        options
            .timeout_ms
            .unwrap_or(1.0)
            .clamp(1.0, i32::MAX as f64) as u64,
    ));
    tokio::pin!(timer);
    let mut timed_out = false;
    let limit = options.max_output_bytes.unwrap_or(P::DEFAULT_LIMIT);
    let mut buffers = [vec![], vec![]];
    let (mut a, mut b) = ([0u8; 8192], [0u8; 8192]);
    let mut done = [false; 2];
    let mut status: Option<ExitStatus> = None;
    loop {
        let (i, buf, n) = tokio::select! {
            biased;
            _=signal.changed()=>{terminate(&child);continue}
            _=&mut timer,if options.timeout_ms.is_some() && !timed_out && signal.borrow().is_none()=>{
                timed_out=true;terminate(&child);continue
            }
            n=out.read(&mut a),if !done[0]=>(0,&a,n),
            n=err.read(&mut b),if !done[1]=>(1,&b,n),
            result=child.wait(),if status.is_none()=>{
                match result{
                    Ok(s)=>{status=Some(s);if done==[true,true]||P::ID=="cursor"{break}continue}
                    Err(e)=>return Interpretation::failed(format!("{} process error: {e}",P::NAME))
                }
            }
        };
        match n {
            Ok(0) => {
                done[i] = true;
                if status.is_some() && done == [true, true] {
                    break;
                }
            }
            Ok(n) if buffers[i].len() + n <= limit => buffers[i].extend_from_slice(&buf[..n]),
            Ok(_) => {
                terminate(&child);
                let name = P::NAME;
                let stream = ["stdout", "stderr"][i];
                return Interpretation::failed(format!(
                    "{name} {stream} rejected: {name} output exceeded the bounded {limit} byte limit"
                ));
            }
            Err(e) => {
                terminate(&child);
                return Interpretation::failed(format!("{} process error: {e}", P::NAME));
            }
        }
    }
    if let Some(reason) = signal.borrow().clone() {
        return cancelled(reason);
    }
    if timed_out {
        return Interpretation::from_result(json!({"outcome":"timedOut"}));
    }
    if P::ID == "cursor" {
        if !done[0]
            && let Err(e) = drain_at_exit(&out, &mut buffers[0], limit, "stdout")
        {
            return Interpretation::failed(e.message);
        }
        if !done[1]
            && let Err(e) = drain_at_exit(&err, &mut buffers[1], limit, "stderr")
        {
            return Interpretation::failed(e.message);
        }
    }
    let Some(exit) = status else {
        return Interpretation::failed("Missing process exit status");
    };
    if let Some(signal) = exit.signal() {
        let name = Signal::try_from(signal)
            .map(|s| s.to_string())
            .unwrap_or_else(|_| signal.to_string());
        return Interpretation::failed(format!("{} process exited from signal {name}", P::NAME));
    }
    let [out, err] = buffers;
    let interpreter = options.interpreter.clone();
    tokio::task::spawn_blocking(move || {
        P::interpret(out, err, exit.code().unwrap_or(-1), &*interpreter)
    })
    .await
    .unwrap_or_else(|e| Interpretation::failed(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cursor_exit_before_pipe_notification_keeps_last_frame_and_error() {
        let mut child = Command::new("/bin/sh")
            .env_clear()
            .args(["-c", "printf '{'; printf 'denied' >&2"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        assert!(child.wait().await.unwrap().success());
        let mut data = Vec::new();
        drain_at_exit(&out, &mut data, 64, "stdout").unwrap();
        assert_eq!(data, b"{");
        data.clear();
        drain_at_exit(&err, &mut data, 64, "stderr").unwrap();
        assert_eq!(data, b"denied");
    }
}
