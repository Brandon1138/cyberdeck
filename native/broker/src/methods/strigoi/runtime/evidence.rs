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

// A provider may append while the identity scan is running. Discard that
// scan and validate the entire new revision before publishing any source.
// Never retry a failed validation or a write to the continuity journal.
fn stable_native_version(
    file: &std::fs::File,
    path: &Path,
    mut validate: impl FnMut() -> store::Result<()>,
) -> store::Result<Version> {
    let mut before = Version::from(file.metadata()?);
    for _ in 0..3 {
        if version(path)? != Some(before) {
            break;
        }
        validate()?;
        let after = Version::from(file.metadata()?);
        if version(path)? != Some(after) {
            break;
        }
        if before == after {
            return Ok(after);
        }
        if before.dev != after.dev || before.ino != after.ino || after.size <= before.size {
            break;
        }
        before = after;
    }
    Err(StoreError::Changed(
        "Transcript changed during evidence read",
    ))
}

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
        let stamp = stable_native_version(&file, &path, || {
            let mut reader = store::NativeTranscriptReader::new(source.clone());
            reader.refresh_observations(&self.now())?;
            Ok(())
        })?;
        // Scan the pinned descriptor, never a path from the binding.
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
        if version(&path)? != Some(stamp) || Version::from(file.metadata()?) != stamp {
            return Err(StoreError::Changed(
                "Transcript changed during evidence read",
            ));
        }
        remember(path, stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_append_revalidates_all_frames_before_first_publication() {
        use std::{fs, io::Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evidence.jsonl");
        fs::write(&path, b"one\n").unwrap();
        let file = fs::File::open(&path).unwrap();
        let mut scans = Vec::new();
        let stable = stable_native_version(&file, &path, || {
            scans.push(fs::read_to_string(&path).unwrap());
            if scans.len() == 1 {
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)?
                    .write_all(b"two\n")?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(scans, ["one\n", "one\ntwo\n"]);
        assert_eq!(stable.size, 8);
        assert_eq!(version(&path).unwrap(), Some(stable));
    }

    #[test]
    fn native_evidence_rejects_rewrites_rotation_churn_and_invalid_frames() {
        use std::{fs, io::Write};
        for (case, expected) in [
            ("rewrite", 1),
            ("rotate", 1),
            ("truncate", 1),
            ("churn", 3),
            ("invalid", 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("evidence.jsonl");
            fs::write(&path, b"old\n").unwrap();
            let file = fs::File::open(&path).unwrap();
            let mut scans = 0;
            let result = stable_native_version(&file, &path, || {
                scans += 1;
                match case {
                    "rewrite" => fs::write(&path, b"new\n")?,
                    "truncate" => fs::write(&path, b"")?,
                    "rotate" => {
                        fs::rename(&path, path.with_extension("old"))?;
                        fs::write(&path, b"longer\n")?;
                    }
                    _ => fs::OpenOptions::new()
                        .append(true)
                        .open(&path)?
                        .write_all(b"x\n")?,
                }
                if case == "invalid" {
                    return Err(StoreError::Invalid("NATIVE_BINDING_INVALID"));
                }
                Ok(())
            });
            if case == "invalid" {
                assert!(matches!(
                    result,
                    Err(StoreError::Invalid("NATIVE_BINDING_INVALID"))
                ));
            } else {
                assert!(matches!(result, Err(StoreError::Changed(_))));
            }
            assert_eq!(scans, expected);
        }
    }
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
