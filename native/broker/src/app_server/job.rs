use super::{
    protocol::{string, trim},
    *,
};
use tokio::time::{Duration, Instant};

static VERSION: LazyLock<Value> = LazyLock::new(|| {
    let mut package =
        jsjson::parse(include_str!("../../../../package.json")).expect("package metadata");
    package["version"].take()
});

pub(super) fn failed(code: &str, message: String) -> Value {
    json!({"outcome":"failed","error":{"code":code,"message":message},"artifacts":[]})
}
type Process = dyn AppServerProcessHandle;
pub(super) struct Job<'a> {
    inner: &'a Inner,
    pub input: &'a Value,
    decoder: AppServerJsonDecoder,
    stdout: usize,
    stderr_bytes: usize,
    stderr: String,
    next_id: u64,
    pending: Option<(u64, &'static str, Instant)>,
    thread: Option<String>,
    turn: Option<String>,
    summaries: Vec<String>,
    pub usage: Option<Value>,
    pub cancelled: Option<Option<String>>,
    pub cancellation_deadline: Option<Instant>,
    pub deadline: Option<Instant>,
    pub accepted: Option<oneshot::Sender<Result<Value>>>,
}
impl<'a> Job<'a> {
    pub fn new(
        inner: &'a Inner,
        input: &'a Value,
        accepted: oneshot::Sender<Result<Value>>,
    ) -> Self {
        Self {
            inner,
            input,
            decoder: AppServerJsonDecoder::new(inner.options.max_frame_bytes)
                .expect("validated frame bound"),
            stdout: 0,
            stderr_bytes: 0,
            stderr: String::new(),
            next_id: 1,
            pending: None,
            thread: None,
            turn: None,
            summaries: vec![],
            usage: None,
            cancelled: None,
            cancellation_deadline: None,
            deadline: None,
            accepted: Some(accepted),
        }
    }
    fn write(&self, process: &mut Process, frame: Value) -> Result<()> {
        let mut line = jsjson::stringify(&frame).map_err(Error::process)?;
        line.push('\n');
        process.write(line)
    }
    fn rpc(&mut self, process: &mut Process, method: &'static str, params: Value) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        if method != "turn/interrupt" {
            self.pending = Some((
                id,
                method,
                Instant::now() + Duration::from_millis(self.inner.options.request_timeout_ms),
            ));
        }
        self.write(
            process,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
    }
    pub fn initialize(&mut self, process: &mut Process) -> Result<()> {
        self.rpc(
            process,
            "initialize",
            json!({
                "clientInfo":{"name":"cyberdeck","title":"Cyberdeck","version":*VERSION},
                "capabilities":{"experimentalApi":false}
            }),
        )
    }
    pub fn request_deadline(&self) -> Option<Instant> {
        self.pending.map(|(_, _, d)| d)
    }
    pub fn request_timeout(&self) -> Error {
        let method = self.pending.expect("pending request").1;
        Error::new(
            "REQUEST_TIMEOUT",
            format!("App Server {method} request timed out"),
        )
    }
    pub fn interrupt(&mut self, process: &mut Process) {
        if let (Some(thread), Some(turn)) = (&self.thread, &self.turn) {
            let _ = self.rpc(
                process,
                "turn/interrupt",
                json!({"threadId":thread,"turnId":turn}),
            );
        }
    }
    pub fn cancellation(&self) -> Value {
        let mut result = json!({"outcome":"cancelled"});
        if let Some(Some(reason)) = &self.cancelled {
            result["reason"] = reason.clone().into()
        }
        result
    }
    pub fn fatal(&self, e: Error) -> Value {
        if self.cancelled.is_some() {
            return self.cancellation();
        }
        let code = if matches!(e.code, "DISCONNECTED" | "LEASE_HEARTBEAT") {
            "RUNTIME_INTERRUPTED"
        } else {
            "DISPATCH_REJECTED"
        };
        failed(
            code,
            format!(
                "{e}; correlationId={}",
                string(self.input.get("correlationId"))
            ),
        )
    }

    pub fn event(&mut self, event: Event) -> Result<Vec<jsjson::Document>> {
        let max = self.inner.options.max_output_bytes;
        match event {
            Event::Stdout(bytes) => {
                self.stdout += bytes.len();
                if self.stdout > max {
                    return Err(Error::new(
                        "OUTPUT_LIMIT_EXCEEDED",
                        "App Server stdout exceeded the bounded output limit",
                    ));
                }
                self.decoder.push(&bytes)
            }
            Event::Stderr(bytes) => {
                self.stderr_bytes += bytes.len();
                if self.stderr_bytes > max {
                    return Err(Error::new(
                        "OUTPUT_LIMIT_EXCEEDED",
                        "App Server stderr exceeded the bounded output limit",
                    ));
                }
                self.stderr.push_str(&jsjson::from_utf16(
                    String::from_utf8_lossy(&bytes).encode_utf16(),
                ));
                Ok(vec![])
            }
            Event::Error(e) => Err(Error::process(e)),
            Event::Exit { code, signal } => {
                self.decoder
                    .flush()
                    .map_err(|e| Error::new("DISCONNECTED", e.message))?;
                let stderr = trim(&self.stderr);
                let suffix = if stderr.is_empty() {
                    String::new()
                } else {
                    format!("; stderr: {stderr}")
                };
                let code = code.map_or_else(|| "null".to_owned(), |c| c.to_string());
                let signal = signal.as_deref().unwrap_or("null");
                Err(Error::new(
                    "DISCONNECTED",
                    format!(
                        "App Server disconnected before terminal completion (exit={code}, signal={signal}){suffix}"
                    ),
                ))
            }
        }
    }

    pub async fn frame(&mut self, process: &mut Process, frame: &Value) -> Result<Option<Value>> {
        if frame["id"].is_number()
            && (frame.get("result").is_some() || frame.get("error").is_some())
        {
            let Some((id, method, _)) = self.pending else {
                return Ok(None);
            };
            if jsjson::js_number_to_index(&frame["id"]) != Some(id) {
                return Ok(None);
            }
            self.pending = None;
            if let Some(error) = frame.get("error") {
                require_object(error, &format!("{method} error"))?;
                let detail = if error["message"].is_null() {
                    "unknown error".into()
                } else {
                    string(error.get("message"))
                };
                return Err(Error::plain(format!(
                    "App Server {method} failed: {detail}"
                )));
            }
            let result = require_object(&frame["result"], &format!("{method} result"))?;
            match method {
                "initialize" => self.start_thread(process, result)?,
                "thread/start" => self.start_turn(process, result).await?,
                "turn/start" => {
                    let turn = require_object(&result["turn"], "turn/start turn")?;
                    self.turn = Some(require_string(&turn["id"], "turn id")?.into());
                    if self.cancelled.is_none() {
                        self.deadline = self
                            .inner
                            .options
                            .timeout_ms
                            .map(|n| Instant::now() + Duration::from_millis(n));
                    } else {
                        self.interrupt(process)
                    }
                    let accepted = json!({
                        "schemaVersion":1,
                        "jobId":self.input["jobId"],
                        "acceptedAt":self.inner.options.sources.now()
                    });
                    static ACCEPTED: LazyLock<Value> = LazyLock::new(|| {
                        json!({
                            "type":"object","properties":{
                                "schemaVersion":DISPATCH["properties"]["schemaVersion"],
                                "jobId":DISPATCH["properties"]["jobId"],
                                "acceptedAt":{"type":"string","format":"date-time"}
                            },"required":["jobId","acceptedAt"]
                        })
                    });
                    let accepted = jobs::schema::parse_as(&ACCEPTED, &accepted, false)
                        .map_err(|e| Error::plain(e.to_string()))?;
                    if let Some(tx) = self.accepted.take() {
                        let _ = tx.send(Ok(accepted));
                    }
                }
                _ => {}
            }
            return Ok(None);
        }
        match frame["method"].as_str() {
            Some(method) => self.notification(method, &frame["params"]),
            None => Ok(None),
        }
    }
    fn start_thread(&mut self, process: &mut Process, result: &Value) -> Result<()> {
        let agent = require_string(&result["userAgent"], "initialize userAgent")?;
        for key in ["codexHome", "platformFamily", "platformOs"] {
            require_string(&result[key], &format!("initialize {key}"))?;
        }
        let expected = &self.inner.options.compatible_codex_minor;
        if !agent.contains(expected) {
            return Err(Error::mismatch(format!(
                "Incompatible App Server user agent {agent}; Cyberdeck is pinned to v2 schemas from Codex {expected}.x"
            )));
        }
        self.write(process, json!({"jsonrpc":"2.0","method":"initialized"}))?;
        let req = &self.input["request"];
        let mut params = json!({"cwd":req["cwd"],"sandbox":req["sandbox"],"approvalPolicy":"on-request","approvalsReviewer":"user","ephemeral":true});
        if let Some(model) = req.get("model") {
            params["model"] = model.clone()
        }
        self.rpc(process, "thread/start", params)
    }
    async fn start_turn(&mut self, process: &mut Process, result: &Value) -> Result<()> {
        let req = &self.input["request"];
        if req["cwd"] != require_string(&result["cwd"], "thread/start cwd")? {
            return Err(Error::mismatch("App Server returned a different cwd"));
        }
        if result["approvalPolicy"] != "on-request" || result["approvalsReviewer"] != "user" {
            return Err(Error::mismatch(
                "App Server did not retain user-routed on-request approvals",
            ));
        }
        if let Some(model) = req.get("model")
            && model != require_string(&result["model"], "thread/start model")?
        {
            return Err(Error::mismatch(
                "App Server returned a different explicit model",
            ));
        }
        let sandbox = require_object(&result["sandbox"], "thread/start sandbox")?;
        let expected = if req["sandbox"] == "read-only" {
            "readOnly"
        } else {
            "workspaceWrite"
        };
        if sandbox["type"] != expected {
            return Err(Error::mismatch(format!(
                "App Server returned sandbox {} instead of {expected}",
                string(sandbox.get("type"))
            )));
        }
        let thread = require_object(&result["thread"], "thread/start thread")?;
        self.thread = Some(require_string(&thread["id"], "thread id")?.into());
        let policy = self.inner.options.policy.clone();
        let instruction = req["instruction"].as_str().unwrap_or_default().to_owned();
        let mode = req["workerMode"].as_str().map(str::to_owned);
        let text =
            tokio::task::spawn_blocking(move || policy.instruction(&instruction, mode.as_deref()))
                .await
                .map_err(Error::process)?;
        self.rpc(
            process,
            "turn/start",
            json!({"threadId":self.thread,"input":[{"type":"text","text":text}],
            "cwd":req["cwd"],"approvalPolicy":"on-request"}),
        )
    }

    fn notification(&mut self, method: &str, params: &Value) -> Result<Option<Value>> {
        match method {
            "turn/started" => {}
            "item/completed" => {
                let params = require_object(params, "item/completed params")?;
                let item = require_object(&params["item"], "item/completed item")?;
                if item["type"] == "agentMessage"
                    && let Some(text) = item["text"].as_str()
                {
                    self.summaries.push(text.into())
                }
            }
            "thread/tokenUsage/updated" => {
                let params = require_object(params, "token usage params")?;
                let usage = require_object(&params["tokenUsage"], "tokenUsage")?;
                let last = require_object(&usage["last"], "last token usage")?;
                let mut mapped = json!({"schemaVersion":1});
                for key in ["inputTokens", "outputTokens", "totalTokens"] {
                    if let Some(n) = jsjson::js_number_to_index(&last[key]) {
                        mapped[key] = n.into()
                    }
                }
                if mapped.as_object().is_some_and(|obj| obj.len() > 1) {
                    self.usage = Some(mapped)
                }
            }
            "turn/completed" => {
                let params = require_object(params, "turn/completed params")?;
                let turn = require_object(&params["turn"], "turn/completed turn")?;
                let id = require_string(&turn["id"], "completed turn id")?;
                if self.turn.as_deref().is_some_and(|current| current != id) {
                    return Ok(None);
                }
                let status = require_string(&turn["status"], "completed turn status")?;
                let result = match status {
                    "completed" => {
                        let mut result = json!({"outcome":"completed"});
                        if !self.summaries.is_empty() {
                            result["summary"] = self.summaries.join("\n").into()
                        }
                        result["artifacts"] = json!([]);
                        result
                    }
                    "interrupted" if self.cancelled.is_some() => self.cancellation(),
                    _ => {
                        let detail = turn["error"].get("message").map_or_else(
                            || format!("turn completed with status {status}"),
                            |v| string(Some(v)),
                        );
                        failed(
                            "DISPATCH_REJECTED",
                            format!("App Server {detail}; reconciliation may be required"),
                        )
                    }
                };
                return Ok(Some(result));
            }
            _ => return Ok(None),
        }
        self.inner.progress.emit(
            &json!({"jobId":self.input["jobId"],"correlationId":self.input["correlationId"],
            "method":method,"occurredAt":self.inner.options.sources.now()}),
        );
        Ok(None)
    }
}
