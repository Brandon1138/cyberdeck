//! Resolve provider bindings on an immutable, explicitly mapped state copy.
//! Never open a recorded absolute path, write back a discovered binding or
//! fall back to a home directory. Supply the original provider root and its
//! counterpart in the copy (Claude projects or Codex sessions).
use super::transcript_lines::{
    candidate_day_directories, claude_project_slug, codex_launch_matches, read_codex_metadata,
};
use super::{BoundSource, Result, StoreError, ThreadTranscriptStore, files, list, string, wire};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};

const INVALID: StoreError = StoreError::Invalid("NATIVE_BINDING_INVALID");
const CONFLICT: StoreError = StoreError::Invalid("NATIVE_BINDING_CONFLICT");
const MULTIPLE: StoreError = StoreError::Invalid("NATIVE_BINDING_MULTIPLE_CLAIMANTS");
const AMBIGUOUS: StoreError = StoreError::Invalid("NATIVE_BINDING_AMBIGUOUS");
const UNBOUND: StoreError = StoreError::Invalid("NATIVE_CONVERSATION_UNBOUND");
const MISSING: StoreError = StoreError::Invalid("NATIVE_SOURCE_MISSING");
const NO_LAUNCH: StoreError = StoreError::Invalid("NATIVE_LAUNCH_IDENTITY_UNAVAILABLE");
const LIMIT: StoreError = StoreError::Invalid("NATIVE_DISCOVERY_LIMIT");

pub struct NativeSources {
    threads: PathBuf,
    recorded: PathBuf,
    copy: PathBuf,
}

fn child(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err(CONFLICT);
        };
        path.push(name);
        if files::optional(path.symlink_metadata())?.is_some_and(|m| m.is_symlink()) {
            return Err(CONFLICT);
        }
    }
    Ok(path)
}

fn binding(path: &Path, codex: bool) -> Result<Option<Value>> {
    let Some(file) = files::optional(File::open(path))? else {
        return Ok(None);
    };
    let raw = crate::jsjson::document_reader(file).map_err(|e| {
        if e.is_io() {
            StoreError::Json(e)
        } else {
            INVALID
        }
    })?;
    let row = wire::parse(
        if codex {
            "codexBinding"
        } else {
            "claudeBinding"
        },
        &raw,
    )
    .map_err(|_| INVALID)?;
    if codex && path.file_stem().and_then(|s| s.to_str()) != row["sessionId"].as_str() {
        return Err(INVALID);
    }
    Ok(Some(row))
}

fn check_claimants(dir: &Path, codex: bool, session: &str, key: &str) -> Result<()> {
    for entry in files::optional(fs::read_dir(dir))?.into_iter().flatten() {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json")
            || codex
                && !path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(wire::uuid)
        {
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Err(CONFLICT);
        }
        match binding(&path, codex) {
            Ok(Some(other))
                if other["sessionId"] != session
                    && other[if codex {
                        "nativeSessionId"
                    } else {
                        "transcriptPath"
                    }] == key =>
            {
                return Err(MULTIPLE);
            }
            Err(StoreError::Invalid("NATIVE_BINDING_INVALID")) | Ok(_) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl NativeSources {
    pub fn new(state: &Path, recorded_root: &Path, copy_root: &Path) -> Result<Self> {
        if !recorded_root.is_absolute() {
            return Err(INVALID);
        }
        Ok(Self {
            threads: child(state, Path::new("threads"))?,
            recorded: recorded_root.into(),
            copy: copy_root.into(),
        })
    }

    fn mapped(&self, path: &str) -> Result<PathBuf> {
        let decoded = crate::jsjson::node_utf8(path);
        let relative = Path::new(decoded.as_ref())
            .strip_prefix(&self.recorded)
            .map_err(|_| CONFLICT)?;
        let local = child(&self.copy, relative)?;
        if !local.try_exists()? {
            return Err(MISSING);
        }
        if !local.is_file() {
            return Err(CONFLICT);
        }
        Ok(local)
    }

    pub fn resolve(&self, input: &Value, initial: Option<&Value>) -> Result<BoundSource> {
        let session = string(input, "sessionId")?;
        if !wire::uuid(session) {
            return Err(INVALID);
        }
        let cwd = string(input, "cwd")?;
        let provider = string(input, "provider")?;
        let codex = provider == "codex";
        if !codex && provider != "claude" {
            return Err(UNBOUND);
        }
        let dir = child(
            &self.threads,
            Path::new(&format!("{provider}-conversations")),
        )?;
        let record = binding(&child(&dir, Path::new(&format!("{session}.json")))?, codex)?;
        if let Some(record) = &record {
            if record["cwd"] != cwd {
                return Err(StoreError::Invalid("NATIVE_BINDING_CWD_CONFLICT"));
            }
            if record["sessionId"] != session {
                return Err(CONFLICT);
            }
        }
        let (path, native) = if codex {
            let launch = match input.get("initialInstructionId") {
                Some(id) if initial.is_none_or(|i| i["id"] != *id) => Some(json!({"id":id})),
                _ => initial.cloned(),
            };
            self.codex(input, &dir, record.as_ref(), launch)?
        } else {
            let (path, native) = if let Some(row) = &record {
                (
                    PathBuf::from(string(row, "transcriptPath")?),
                    string(row, "nativeSessionId")?,
                )
            } else {
                (
                    self.recorded
                        .join(claude_project_slug(cwd))
                        .join(format!("{session}.jsonl")),
                    session,
                )
            };
            let recorded = path.to_str().ok_or(INVALID)?;
            check_claimants(&dir, false, session, recorded)?;
            (self.mapped(recorded)?, native.to_owned())
        };
        Ok(BoundSource {
            path,
            provider: provider.into(),
            session_id: session.into(),
            native_session_id: native,
            cwd: cwd.into(),
        })
    }

    fn codex(
        &self,
        input: &Value,
        dir: &Path,
        record: Option<&Value>,
        launch: Option<Value>,
    ) -> Result<(PathBuf, String)> {
        let session = string(input, "sessionId")?;
        let cwd = string(input, "cwd")?;
        let marker = input["codexMarkerRequired"] == true;
        let created = input["createdAt"].as_str().and_then(wire::millis);
        let in_window = |meta: &Value| {
            created
                .zip(meta["timestamp"].as_str().and_then(wire::millis))
                .is_some_and(|(a, b)| a.abs_diff(b) <= 30_000)
        };
        let persisted = record.and_then(|r| r.get("launchIdentity"));
        let identity = match (&launch, persisted) {
            (Some(l), Some(p)) if l["id"] == p["id"] && l.get("text").is_none() => Some(p),
            _ => launch.as_ref().or(persisted),
        };
        let mut candidate = None;
        if let Some(row) = record {
            let native = string(row, "nativeSessionId")?;
            let path = self.mapped(string(row, "transcriptPath")?)?;
            let meta = read_codex_metadata(&path)?.ok_or(CONFLICT)?;
            if meta["cwd"] != cwd || meta["id"] != native {
                return Err(CONFLICT);
            }
            check_claimants(dir, true, session, native)?;
            if let Some(id) = identity
                && !codex_launch_matches(&path, id)?
            {
                return Err(NO_LAUNCH);
            }
            let claims = claims(&path, session)?;
            if claims.other {
                return Err(CONFLICT);
            }
            if marker && !claims.mine {
                return Err(UNBOUND);
            }
            if identity.is_none() || claims.mine {
                return Ok((path, native.into()));
            }
            if !in_window(&meta) {
                return Err(NO_LAUNCH);
            }
            candidate = Some((path, native.to_owned()));
        }

        let mut foreign_paths = HashSet::new();
        let mut other_owners = HashSet::new();
        for day in created
            .into_iter()
            .flat_map(|at| candidate_day_directories(&self.copy, at))
        {
            let day = child(
                &self.copy,
                day.strip_prefix(&self.copy).map_err(|_| CONFLICT)?,
            )?;
            for entry in files::optional(fs::read_dir(&day))?.into_iter().flatten() {
                let entry = entry?;
                let path = entry.path();
                if !entry.file_type()?.is_file()
                    || path.extension().is_none_or(|ext| ext != "jsonl")
                {
                    continue;
                }
                let Some(meta) = read_codex_metadata(&path)? else {
                    continue;
                };
                if meta["cwd"] != cwd {
                    continue;
                }
                let native = string(&meta, "id")?;
                let claims = claims(&path, session)?;
                if claims.other {
                    if claims.mine {
                        return Err(AMBIGUOUS);
                    }
                    other_owners.insert(native.to_owned());
                    foreign_paths.insert(path);
                    continue;
                }
                let matches = match identity {
                    Some(identity) => codex_launch_matches(&path, identity)?,
                    None => true,
                };
                let legacy = !marker && identity.is_some() && in_window(&meta);
                if matches && (claims.mine || legacy) {
                    if let Some((prior, _)) = &candidate {
                        if prior != &path {
                            return Err(AMBIGUOUS);
                        }
                    } else {
                        candidate = Some((path, native.to_owned()));
                    }
                }
            }
        }
        let Some((path, native)) = candidate else {
            return Err(if has_rollouts(&self.copy, &foreign_paths, 0, &mut 0)? {
                UNBOUND
            } else {
                MISSING
            });
        };
        if other_owners.contains(&native) {
            return Err(AMBIGUOUS);
        }
        check_claimants(dir, true, session, &native)?;
        Ok((path, native))
    }
}

impl ThreadTranscriptStore {
    pub fn resolve_native(
        &mut self,
        sources: &NativeSources,
        input: &Value,
    ) -> Result<BoundSource> {
        let launch = self.initial_instruction(string(input, "sessionId")?)?;
        sources.resolve(input, launch.as_ref())
    }
}

#[derive(Default)]
struct Claims {
    mine: bool,
    other: bool,
}

fn claims(path: &Path, session: &str) -> Result<Claims> {
    let mut found = Claims::default();
    let mut inspect = |text: &str| {
        const PREFIX: &str = "[cyberdeck-native-session:";
        for line in text.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
            if line.len() == PREFIX.len() + 37
                && line.ends_with(']')
                && line
                    .get(..PREFIX.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(PREFIX))
            {
                let id = &line[PREFIX.len()..line.len() - 1];
                if id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
                    if id == session {
                        found.mine = true;
                    } else {
                        found.other = true;
                    }
                }
            }
        }
    };
    super::complete_jsonl_lines(path, |line, _| {
        let Ok(frame) = crate::jsjson::document(line) else {
            return Ok(());
        };
        let payload = &frame["payload"];
        if frame["type"] == "turn_context" {
            if let Some(s) = payload["developer_instructions"].as_str() {
                inspect(s);
            }
        } else if frame["type"] == "response_item"
            && payload["type"] == "message"
            && payload["role"] == "developer"
        {
            for block in list(payload, "content") {
                if block["type"] == "input_text"
                    && let Some(s) = block["text"].as_str()
                {
                    inspect(s);
                }
            }
        }
        Ok(())
    })?;
    Ok(found)
}

fn has_rollouts(
    dir: &Path,
    foreign: &HashSet<PathBuf>,
    depth: usize,
    visited: &mut usize,
) -> Result<bool> {
    if depth > 4 {
        return Err(LIMIT);
    }
    let entries = if depth == 0 {
        files::optional(fs::read_dir(dir))?
    } else {
        Some(fs::read_dir(dir)?)
    };
    for entry in entries.into_iter().flatten() {
        let entry = entry?;
        *visited += 1;
        if *visited > 10_000 {
            return Err(LIMIT);
        }
        let ty = entry.file_type()?;
        let path = entry.path();
        if ty.is_symlink()
            || ty.is_file()
                && path.extension().is_some_and(|ext| ext == "jsonl")
                && !foreign.contains(&path)
            || ty.is_dir() && has_rollouts(&path, foreign, depth + 1, visited)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
