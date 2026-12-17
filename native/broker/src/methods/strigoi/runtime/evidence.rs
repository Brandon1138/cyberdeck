//! Continuity needs originals (including instructions), not the tail used
//! for previews. Only the store may decide to fall back to an archive.
use super::*;
use crate::{
    runtime::observe::{ContainerNativeSource, open_contained_source, transcript_message},
    store::{
        self, ThreadTranscriptStore,
        lines::{Version, version},
    },
};
use std::path::PathBuf;

pub(super) struct Native {
    root: PathBuf,
    live: Option<(Weak<SessionCore>, Weak<Shared>)>,
    startup: Mutex<Option<ThreadTranscriptStore>>,
    // Live turn observations reuse the session owner’s incremental reader.
    seen: Mutex<indexmap::IndexMap<String, Seen>>,
}

// Keep only file identities, never a second transcript projection per session.
// Invalidate on a binding change, replacement, truncation or in-place edit.
#[derive(Clone)]
struct Seen {
    path: PathBuf,
    stamp: Version,
    binding: [Option<Version>; 2],
    identity: [u8; 32],
}

fn identity(record: &Value) -> store::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let fields = [
        "provider",
        "cwd",
        "createdAt",
        "generation",
        "execution",
        "initialInstructionId",
        "codexActorMarker",
    ];
    Ok(Sha256::digest(jsjson::to_vec(&fields.map(|field| &record[field]))?).into())
}
fn stamps(binding: &Path) -> store::Result<[Option<Version>; 2]> {
    Ok([
        version(binding)?,
        version(binding.parent().expect("binding directory"))?,
    ])
}

#[cfg(test)]
fn directory(root: &Path, provider: &str) -> PathBuf {
    root.join(if provider == "claude" {
        "projects"
    } else {
        "codex"
    })
}
#[cfg(not(test))]
fn directory(_: &Path, provider: &str) -> PathBuf {
    let home = std::env::home_dir().unwrap_or_default();
    if provider == "claude" {
        home.join(".claude/projects")
    } else {
        std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"))
            .join("sessions")
    }
}

impl Native {
    pub(super) fn new(root: &Path, live: Option<(&Arc<SessionCore>, &Arc<Shared>)>) -> Self {
        Self {
            root: root.into(),
            live: live.map(|(core, shared)| (Arc::downgrade(core), Arc::downgrade(shared))),
            startup: Default::default(),
            seen: Default::default(),
        }
    }

    fn resolve(&self, record: &Value) -> store::Result<Option<store::BoundSource>> {
        let id = text(&record["id"]);
        let provider = text(&record["provider"]);
        let root = directory(&self.root, provider);
        let bindings = store::NativeSources::new(&self.root, &root, &root)?;
        let mut input = json!({"sessionId":id,"provider":provider,"cwd":record["cwd"],
            "createdAt":record["createdAt"],"codexMarkerRequired":record["codexActorMarker"]==true});
        if let Some(instruction) = record.get("initialInstructionId") {
            input["initialInstructionId"] = instruction.clone();
        }
        let initial = if provider != "codex" {
            None
        } else if let Some((_, shared)) = &self.live {
            shared
                .upgrade()
                .ok_or(StoreError::Invalid("STRIGOI_REGISTRY_UNAVAILABLE"))?
                .transcript
                .lock()
                .initial_instruction(id)?
        } else {
            self.startup
                .lock()
                .get_or_insert_with(|| ThreadTranscriptStore::new(&self.root))
                .initial_instruction(id)?
        };
        match bindings.resolve(&input, initial.as_ref()) {
            Ok(source) => Ok(Some(source)),
            Err(StoreError::Invalid("NATIVE_SOURCE_MISSING" | "NATIVE_CONVERSATION_UNBOUND"))
                if !self
                    .root
                    .join(format!("threads/{provider}-conversations/{id}.json"))
                    .try_exists()? =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn observe(&self, identity: &Value, receipt: &Value) -> Option<bool> {
        let core = self.live.as_ref()?.0.upgrade()?;
        let id = identity["sessionId"].as_str()?;
        let record = core.get(id).ok()?;
        if record["generation"] != identity["generation"] {
            return None;
        }
        let input = crate::runtime::contract::CaptureWorkerTurns {
            session_id: id.into(),
            provider: record["provider"].as_str()?.into(),
            cwd: record["cwd"].as_str()?.into(),
            created_at: record["createdAt"].as_str()?.into(),
            turn_number: receipt["data"]["expectedTurn"].as_u64()?,
            initial_instruction_id: record["initialInstructionId"].as_str().map(str::to_owned),
            codex_marker_required: Some(record["codexActorMarker"] == true),
            allow_fallback: Some(false),
            ..Default::default()
        };
        let obs = core.native_observation(&input).ok()?;
        let at = jsjson::date_parse_ms(obs.native_activity_evidence?["occurredAt"].as_str()?)?;
        Some(
            obs.native_source_available == Some(true)
                && matches!(obs.native_activity.as_deref(), Some("working" | "idle"))
                && at >= jsjson::date_parse_ms(receipt["occurredAt"].as_str()?)?
                && at >= jsjson::date_parse_ms(record["createdAt"].as_str()?)?
                && core.get(id).ok()?["generation"] == identity["generation"],
        )
    }
}

impl Environment for Native {
    fn native_turn_observed(&self, identity: &Value, rendered: &Value) -> bool {
        self.observe(identity, rendered).unwrap_or(false)
    }

    fn capture_native(&self, store: &StrigoiStore, record: &Value) -> store::Result<()> {
        let id = text(&record["id"]);
        let provider = text(&record["provider"]);
        if !matches!(provider, "claude" | "codex") {
            return Ok(());
        }
        if !store::jobs::schema::uuid(id) {
            return Err(StoreError::Invalid("NATIVE_BINDING_INVALID"));
        }
        let container = record["executor"] == "orbstack-container";
        let mut guest = ContainerNativeSource::new(self.root.join("containers"));
        let (base, binding) = if container {
            (guest.state_root(id)?, guest.binding_path(id)?)
        } else {
            (
                directory(&self.root, provider),
                self.root
                    .join(format!("threads/{provider}-conversations/{id}.json")),
            )
        };
        let key = identity(record)?;
        let before = stamps(&binding)?;
        let prior = self.seen.lock().get(id).cloned();
        if !store.held()
            && let Some(old) = prior
            && old.identity == key
            && old.binding == before
            && open_contained_source(&base, &old.path)
                .and_then(|f| Ok(Version::from(f.metadata()?)))
                .ok()
                == Some(old.stamp)
        {
            return Ok(());
        }
        let remember = |path: PathBuf, stamp: Version| -> store::Result<()> {
            let after = stamps(&binding)?;
            if after != before {
                return Ok(());
            }
            let mut seen = self.seen.lock();
            seen.shift_remove(id);
            if seen.len() >= 256 {
                seen.shift_remove_index(0);
            }
            seen.insert(
                id.to_owned(),
                Seen {
                    path,
                    stamp,
                    binding: after,
                    identity: key,
                },
            );
            Ok(())
        };
        let ids = [id.to_owned()];
        let mut capture = |session: &str, key: &str, message: Value| {
            store.capture("turn", &format!("native:{session}:{key}"), &message, &ids)
        };
        if container {
            let resolved = match guest.resolve(record) {
                Err(StoreError::Invalid(
                    "NATIVE_SOURCE_MISSING" | "NATIVE_CONVERSATION_UNBOUND",
                )) if before[0].is_none() => return Ok(()),
                result => result?,
            };
            let file = open_contained_source(&base, &resolved.path)?;
            let stamp = Version::from(file.metadata()?);
            let obs = guest.refresh(record, Some(&mut capture))?;
            if obs.source != resolved || Version::from(file.metadata()?) != stamp {
                return Err(StoreError::Changed(
                    "Transcript changed during evidence read",
                ));
            }
            return remember(resolved.path, stamp);
        }
        let Some(source) = self.resolve(record)? else {
            return Ok(());
        };
        let path = source.path.clone();
        let file = open_contained_source(&base, &path)?;
        let stamp = Version::from(file.metadata()?);
        // Validate provider identity across every frame before publishing any
        // source. Scan the pinned descriptor, never a path from the binding.
        let mut reader = store::NativeTranscriptReader::new(source);
        reader.refresh_observations(&self.now())?;
        let unchanged = || {
            if version(&path)? == Some(stamp) && Version::from(file.metadata()?) == stamp {
                Ok(())
            } else {
                Err(StoreError::Changed(
                    "Transcript changed during evidence read",
                ))
            }
        };
        unchanged()?;
        store::lines::committed_file_lines(
            &file,
            0,
            Some(stamp.size),
            |_| {},
            |line, offset, _| {
                if !line.trim().is_empty() {
                    let frame = jsjson::document(line)?;
                    if let Some(message) = transcript_message(provider, &frame, true) {
                        capture(id, &format!("{}:{offset}", path.display()), message)?;
                    }
                }
                Ok(())
            },
            |_| Ok(()),
        )?;
        unchanged()?;
        remember(path, stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::{files::write_atomic_private_file, transcript_lines::claude_project_slug};
    #[test]
    fn startup_archives_complete_originals_and_distinguishes_absence_from_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = uuid::Uuid::new_v4().to_string();
        let cwd = root.to_str().unwrap();
        let row = json!({"provider":"claude","id":id,"cwd":cwd});
        let native = Native::new(root, None);
        let store = StrigoiStore::new(root);
        native.capture_native(&store, &row).unwrap();
        let path = root
            .join("projects")
            .join(claude_project_slug(cwd))
            .join(format!("{id}.jsonl"));
        let line = jsjson::stringify(
            &json!({"type":"user","message":{"role":"user","content":"original"}}),
        )
        .unwrap();
        write_atomic_private_file(&path, format!("{line}\n{line}")).unwrap();
        native.capture_native(&store, &row).unwrap();
        let first = store.sources().unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["id"], format!("native:{id}:{}:0", path.display()));
        native.capture_native(&store, &row).unwrap();
        assert_eq!(store.sources().unwrap(), first);
        write_atomic_private_file(&path, format!("{line}\n{line}\n")).unwrap();
        native.capture_native(&store, &row).unwrap();
        assert_eq!(store.sources().unwrap().len(), 2);
        let binding = root.join(format!("threads/claude-conversations/{id}.json"));
        let set_path = |p: &Path| {
            let v = json!({"sessionId":id,"nativeSessionId":id,"cwd":cwd,"transcriptPath":p,"source":"startup","observedAt":System.now()});
            write_atomic_private_file(&binding, jsjson::stringify(&v).unwrap()).unwrap();
        };
        set_path(&root.join("projects/missing.jsonl"));
        assert_eq!(
            native.capture_native(&store, &row).unwrap_err().code(),
            "NATIVE_SOURCE_MISSING"
        );
        set_path(&root.join("outside.jsonl"));
        assert_eq!(
            native.capture_native(&store, &row).unwrap_err().code(),
            "NATIVE_BINDING_CONFLICT"
        );
    }
}
