mod antigravity;
mod grok;
mod managed;

use super::*;
use crate::runtime::observe::*;
use std::os::unix::fs::MetadataExt;

#[derive(Default)]
pub(super) struct Sources {
    sessions: Mutex<HashMap<String, Arc<Mutex<Source>>>>,
    pub(super) roots: OnceLock<(PathBuf, PathBuf)>,
}
#[derive(Default)]
struct Source {
    #[cfg(test)]
    scanned: u64,
    host: Option<Host>,
    claude: ClaudeBindingStatus,
    container: Option<ContainerNativeSource>,
}
type Stamp = (u64, u64, i64, i64);
fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::symlink_metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}
struct Host {
    reader: BoundObservation,
    continuity: store::JsonlOffsetReader,
    checked: Option<Stamp>,
    path: PathBuf,
    file: (u64, u64),
    directory: Option<(u64, u64)>,
    binding: Option<Stamp>,
}
pub(super) struct Sample {
    pub observation: WorkerTurnObservation,
    pub model: Option<Value>,
}
fn unpack(mut value: Value, model: Option<Value>) -> Sample {
    let string = |k: &str| value[k].as_str().map(str::to_owned);
    let mut observation = WorkerTurnObservation {
        session_id: string("sessionId").unwrap_or_default(),
        provider: string("provider").unwrap_or_default(),
        turn_number: value["turnNumber"].as_u64().unwrap_or(0),
        activity_version: string("activityVersion"),
        native_session_id: string("nativeSessionId"),
        native_source_status: string("nativeSourceStatus"),
        native_source_reason: string("nativeSourceReason"),
        native_activity: string("nativeActivity"),
        native_source_available: value["nativeSourceAvailable"].as_bool(),
        native_fallback_allowed: value["nativeFallbackAllowed"].as_bool(),
        native_readiness: value.get("nativeReadiness").cloned(),
        native_bootstrap: value.get("nativeBootstrap").cloned(),
        native_activity_evidence: value.get("nativeActivityEvidence").cloned(),
        ..Default::default()
    };
    if let Some(turns) = value["turns"].as_array_mut() {
        for t in turns {
            observation.turns.push(ObservedWorkerTurn {
                provider_turn_id: text(&t["providerTurnId"]).into(),
                provider_occurred_at: text(&t["providerOccurredAt"]).into(),
                transport: text(&t["transport"]).into(),
                text: match t["text"].take() {
                    Value::String(s) => s,
                    _ => String::new(),
                },
                data: t.get_mut("data").map(Value::take),
            })
        }
    }
    Sample { observation, model }
}
impl Sources {
    pub(super) fn remove(&self, id: &str) {
        self.sessions.lock().remove(id);
    }
}
impl SessionCore {
    pub(super) fn provider_root(&self, provider: &str) -> PathBuf {
        if let Some((claude, codex)) = self.native.roots.get() {
            return if provider == "claude" { claude } else { codex }.clone();
        }
        if provider == "claude" {
            self.home.join(".claude/projects")
        } else {
            std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| self.home.join(".codex"))
                .join("sessions")
        }
    }
    fn observe_host(&self, source: &mut Source, input: &Value, at: &str) -> store::Result<Sample> {
        let id = text(&input["sessionId"]);
        let provider = text(&input["provider"]);
        let dir = self
            .root()
            .join(format!("threads/{provider}-conversations"));
        let directory = stamp(&dir).map(|s| (s.0, s.1));
        let file = dir.join(format!("{id}.json"));
        let binding = stamp(&file);
        // Re-resolve on binding edits or file replacement. For an append the
        // offset reader validates new frames against the original identity.
        if source.host.as_ref().is_none_or(|h| {
            h.directory != directory
                || h.binding != binding
                || stamp(&h.path).map(|s| (s.0, s.1)) != Some(h.file)
        }) {
            let previous = source.host.take();
            let root = self.provider_root(provider);
            let sources = store::NativeSources::new(self.root(), &root, &root)?;
            let initial = self
                .sessions
                .shared
                .transcript
                .lock()
                .initial_instruction(id)?;
            let resolved = sources.resolve(input, initial.as_ref())?;
            if provider == "codex" && binding.is_none() {
                let mut row = json!({"sessionId":id,"nativeSessionId":resolved.native_session_id,
                    "transcriptPath":resolved.path,"cwd":resolved.cwd});
                if let Some(identity) = initial.as_ref() {
                    let mut launch = json!({"id":identity["id"]});
                    if let Some(message) = identity["text"].as_str() {
                        launch["textHash"] =
                            store::transcript_lines::codex_launch_fingerprint(message).into()
                    }
                    row["launchIdentity"] = launch;
                } else if let Some(instruction) = input.get("initialInstructionId") {
                    row["launchIdentity"] = json!({"id":instruction});
                }
                self.writers.evidence.deletion_authority(|| {
                    if stamp(&file).is_some() {
                        return Err(StoreError::Invalid("NATIVE_BINDING_CONFLICT"));
                    }
                    store::files::write_atomic_private_file(&file, jsjson::stringify(&row)? + "\n")
                })?;
            }
            let current = stamp(&file);
            if (binding.is_some() || provider != "codex") && binding != current {
                return Err(StoreError::Invalid("NATIVE_BINDING_CONFLICT"));
            }
            let path = resolved.path.clone();
            let meta = std::fs::metadata(&path)?;
            let identity = (meta.dev(), meta.ino());
            let mut host = previous
                .filter(|h| h.file == identity && h.reader.matches(&resolved))
                .unwrap_or_else(|| Host {
                    path,
                    file: identity,
                    directory: None,
                    binding: None,
                    reader: BoundObservation::new(resolved),
                    continuity: Default::default(),
                    checked: None,
                });
            host.directory = directory;
            host.binding = current;
            source.host = Some(host);
        }
        let host = source.host.as_mut().expect("resolved");
        let before = stamp(&host.path);
        #[cfg(test)]
        let start = host.reader.reader.offset();
        let batch = host.reader.refresh(
            &mut self.sessions.shared.transcript.lock(),
            input["turnNumber"].as_u64().unwrap_or(1),
            at,
        )?;
        #[cfg(test)]
        {
            source.scanned += host.reader.reader.offset().saturating_sub(start);
        }
        // The transcript lock must be released before consulting evidence
        // ownership. Only attributed, complete lines can extend continuity.
        if host.checked != before {
            self.capture_host(host, id, provider, before)?;
            host.checked = before;
        }
        Ok(unpack(batch, host.reader.reader.read_observed_model()))
    }

    fn capture_host(
        &self,
        host: &mut Host,
        id: &str,
        provider: &str,
        before: Option<Stamp>,
    ) -> store::Result<()> {
        let evidence = &self.writers.evidence;
        let relevant = evidence.isolate_corruption(
            || {
                let controller = evidence
                    .read()?
                    .get("activeBinding")
                    .map(super::super::retirement::controller_id);
                Ok(evidence
                    .relevant(&[id.to_owned()], controller.as_deref())?
                    .then_some(controller))
            },
            None,
        )?;
        let Some(controller) = relevant else {
            return Ok(());
        };
        let through = host.reader.reader.offset();
        let path = &host.path;
        if before.is_none() || stamp(path) != before {
            return Err(StoreError::Changed("Transcript changed during read"));
        }
        host.continuity.scan(
            path,
            &mut (),
            |_| {},
            |_, line, offset, len| {
                if offset + len as u64 > through {
                    return Err(StoreError::Changed("Transcript changed during read"));
                }
                if !line.trim().is_empty() {
                    let frame = jsjson::document(line)?;
                    if let Some(message) = transcript_message(provider, &frame, true) {
                        evidence.record_native(
                            id,
                            &format!("{}:{offset}", path.display()),
                            &message,
                            controller.as_deref(),
                        )?;
                    }
                }
                Ok(())
            },
        )
    }
    pub(super) fn capture_activity(&self, work: impl FnOnce(&mut TurnNativeCapture<'_>)) {
        if let Some(feed) = self.feed() {
            feed.capture_activity(work);
        }
    }
    pub(super) fn sample(&self, input: &CaptureWorkerTurns) -> Result<Sample> {
        self.sample_with_messages(input, None)
    }
    pub(super) fn sample_with_messages(
        &self,
        input: &CaptureWorkerTurns,
        messages: Option<&mut Vec<Value>>,
    ) -> Result<Sample> {
        let id = &input.session_id;
        let request =
            jsjson::parse_slice(&jsjson::to_vec(input).map_err(internal)?).map_err(internal)?;
        let record = self
            .get(id)
            .ok()
            .or_else(|| {
                self.sessions
                    .binding_record(id)
                    .ok()
                    .flatten()
                    .map(|r| (*r).clone())
            })
            .unwrap_or_default();
        let at = now();
        let ledger = self.ledger(id);
        if ledger.is_err() && record["executor"] == "orbstack-container" {
            return Ok(unpack(
                unavailable_container(
                    &record,
                    &request,
                    None,
                    NativeFailure {
                        status: "source-error",
                        reason: "NATIVE_LEDGER_READ_ERROR",
                    },
                    &at,
                ),
                None,
            ));
        }
        let ledger = jsjson::Document(ledger.map_err(store_err)?);
        let managed = matches!(input.provider.as_str(), "antigravity" | "grok");
        let claimed = (managed || input.allow_fallback != Some(false))
            && self
                .sessions
                .shared
                .transcript
                .lock()
                .fallback_claimed(id, &input.provider, input.turn_number)
                .map_err(store_err)?;
        if managed {
            let orchestrator = record["kind"] == "orchestrator";
            let pending = || Ok(unpack(managed::pending(input), None));
            if record["provider"] != input.provider
                || record["cwd"] != input.cwd
                || record["createdAt"] != input.created_at
                || input.initial_instruction_id.as_deref()
                    != record["initialInstructionId"].as_str()
                || input.initial_instruction_id.is_some() && !orchestrator
            {
                return pending();
            }
            let mut peer = None;
            if orchestrator {
                let Some(generation) = record["generation"].as_u64().filter(|n| *n > 0) else {
                    return pending();
                };
                let mut brief = None;
                if input.turn_number == 1
                    && let Some(instruction) = &input.initial_instruction_id
                {
                    let initial = self
                        .sessions
                        .shared
                        .transcript
                        .lock()
                        .initial_instruction(id)
                        .map_err(store_err)?
                        .unwrap_or_default();
                    if generation != 1
                        || initial["id"] != *instruction
                        || !managed::uuid(instruction)
                    {
                        return pending();
                    }
                    let Some(message) = initial["text"].as_str().filter(|s| !s.trim().is_empty())
                    else {
                        return pending();
                    };
                    brief = Some(message.to_owned());
                }
                peer = Some(managed::Peer { generation, brief });
            }
            if let Some(result) = managed::observe(
                self.root(),
                input,
                ledger["completedTurns"].as_u64().unwrap_or(0),
                claimed,
                peer.as_ref(),
            ) {
                return Ok(unpack(result, None));
            }
        }
        if !matches!(input.provider.as_str(), "codex" | "claude") {
            return Ok(unpack(
                unavailable_host(
                    &request,
                    &ledger,
                    claimed,
                    NativeFailure {
                        status: "unbound",
                        reason: "NATIVE_CONVERSATION_UNBOUND",
                    },
                    None,
                    &at,
                ),
                None,
            ));
        }
        let source = self
            .native
            .sessions
            .lock()
            .entry(id.clone())
            .or_default()
            .clone();
        let mut source = source.lock();
        if record["executor"] == "orbstack-container" {
            let container = source
                .container
                .get_or_insert_with(|| ContainerNativeSource::new(self.root().join("containers")));
            let evidence = &self.writers.evidence;
            let mut capture = |session: &str, key: &str, message: Value| {
                let controller = evidence
                    .read()?
                    .get("activeBinding")
                    .map(super::super::retirement::controller_id);
                evidence.record_native(session, key, &message, controller.as_deref())
            };
            let prepared = container
                .refresh(&record, Some(&mut capture))
                .and_then(|obs| {
                    if let Some(messages) = messages {
                        messages.extend(obs.messages().iter().cloned());
                    }
                    Ok((
                        obs.prepare(&ledger, input.turn_number)?,
                        obs.model().cloned(),
                    ))
                });
            return Ok(match prepared {
                Ok((batch, model)) => {
                    if let Some((interval, n)) = batch.running {
                        self.capture_activity(|c| c.capture_running(&record, &interval, n))
                    }
                    unpack(batch.observation, model)
                }
                Err(e) => unpack(
                    unavailable_container(
                        &record,
                        &request,
                        Some(&ledger),
                        native_failure(&e),
                        &at,
                    ),
                    None,
                ),
            });
        }
        Ok(match self.observe_host(&mut source, &request, &at) {
            Ok(v) => {
                if input.provider == "claude" {
                    source.claude.bound();
                }
                if let Some(messages) = messages
                    && let Some(host) = &source.host
                {
                    *messages = host.reader.reader.read_transcript_messages();
                }
                v
            }
            Err(e) => {
                source.host = None;
                let (failure, status) = if input.provider == "claude" {
                    (source.claude.failure(&e), source.claude.get())
                } else {
                    (native_failure(&e), None)
                };
                unpack(
                    unavailable_host(&request, &ledger, claimed, failure, status, &at),
                    None,
                )
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn unrelated_bindings_do_not_replay_codex_history() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let registry = super::super::tests::registry(root);
        let core = registry.sessions().unwrap();
        let dir = root.join("threads/codex-conversations");
        let sessions = core.provider_root("codex");
        assert!(sessions.starts_with(root));
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let fixture = |name: &str| {
            let native = Uuid::new_v4().to_string();
            let path = sessions.join(format!("{name}.jsonl"));
            let body=jsjson::stringify(&json!({"type":"session_meta","payload":{"id":native,"cwd":root,"originator":"codex-tui","timestamp":now()}})).unwrap()+"\n" + &"{}\n".repeat(512);
            fs::write(&path, &body).unwrap();
            (native, path, body.len() as u64)
        };
        let mut readers = vec![];
        for n in 0..3 {
            let id = Uuid::new_v4().to_string();
            let (native, path, bytes) = fixture(&n.to_string());
            let file = dir.join(format!("{id}.json"));
            let binding = jsjson::stringify(
                &json!({"sessionId":id,"nativeSessionId":native,"cwd":root,"transcriptPath":path}),
            )
            .unwrap();
            fs::write(&file, &binding).unwrap();
            let input = json!({"sessionId":id,"provider":"codex","cwd":root,"turnNumber":1});
            let mut source = Source::default();
            core.observe_host(&mut source, &input, &now()).unwrap();
            assert_eq!(source.scanned, bytes);
            readers.push((input, source, file, binding));
        }
        let refresh = |source: &mut Source, input: &Value| {
            source.scanned = 0;
            core.observe_host(source, input, &now())
                .unwrap()
                .observation
                .native_session_id
                .unwrap()
        };
        for (input, source, _, _) in &mut readers {
            refresh(source, input);
        }
        fs::write(dir.join(format!("{}.json", Uuid::new_v4())), "{}").unwrap();
        for (input, source, _, _) in &mut readers {
            refresh(source, input);
            assert_eq!(source.scanned, 0);
        }
        let (input, source, file, binding) = &mut readers[0];
        let temp = root.join("replace");
        fs::write(&temp, binding).unwrap();
        fs::rename(&temp, &*file).unwrap();
        refresh(source, input);
        assert_eq!(source.scanned, 0);
        let (native, path, bytes) = fixture("replacement");
        fs::write(&temp,jsjson::stringify(&json!({"sessionId":input["sessionId"],"nativeSessionId":native,"cwd":root,"transcriptPath":path})).unwrap()).unwrap();
        fs::rename(&temp, &*file).unwrap();
        assert_eq!(refresh(source, input), native);
        assert_eq!(source.scanned, bytes);
    }
}
