//! Operator-only modal grants. All methods here run on a blocking worker.
//! The policy receives the execution runtime's resolved source cwd. A missing
//! guest mapping must never fall back to a host directory of the same name.
use super::*;
use crate::{
    providers::{
        Environment,
        commands::{CommandRequest, CommandRunner, HostCommandRunner},
    },
    runtime::timestamp,
    store::{self, files, lines},
};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub struct Grants {
    path: PathBuf,
    ledger: Mutex<Ledger>,
}

// Authority requires an exact stamp, including ctime. A changed ledger is
// fully validated before any grant is returned. Keep only a bounded set
// of compact grant timestamps, never the history or arbitrary JSON.
#[derive(Default)]
struct Ledger {
    version: Option<lines::Version>,
    grants: std::collections::HashMap<String, String>,
    complete: bool,
}

impl Grants {
    pub fn new(state: &Path) -> Self {
        Self {
            path: state.join("orchestration/modal-answer-grants.jsonl"),
            ledger: Default::default(),
        }
    }
    pub(super) fn request(&self, params: &Value) -> MethodResult {
        let path = jsjson::node_utf8(text(&params["root"]));
        if let Some(enabled) = params["enabled"].as_bool() {
            self.set(&canonical(&path)?, enabled)?;
        }
        let root = canonical(&path)?;
        let grant = self.lookup(&mut self.ledger.lock(), &root)?;
        let mut status = json!({"root":root,"enabled":grant.is_some()});
        if let Some(at) = grant {
            status["grant"] = json!({"root":root,"authority":"operator","grantedAt":at});
        }
        Ok(status)
    }

    fn set(&self, root: &str, enabled: bool) -> Result<(), RpcError> {
        let mut ledger = self.ledger.lock();
        if self.lookup(&mut ledger, root)?.is_some() == enabled {
            return Ok(());
        }
        let row = json!({"recordType":if enabled{"modal-answer.granted"}else{"modal-answer.revoked"},
            "eventId":Uuid::new_v4().to_string(),"occurredAt":timestamp(),"root":root,"authority":"operator"});
        let mut bytes = jsjson::to_vec(&row).map_err(internal)?;
        bytes.push(b'\n');
        // Like TS, preserve an unterminated tail. If the append turns a
        // torn line into corruption, the following status call refuses it.
        let mut file = files::open_private_append_file(&self.path).map_err(store_error)?;
        file.write_all(&bytes).map_err(|e| store_error(e.into()))?;
        files::sync_and_close(file).map_err(store_error)?;
        *ledger = Ledger::default();
        Ok(())
    }

    fn lookup(&self, cache: &mut Ledger, root: &str) -> Result<Option<String>, RpcError> {
        const CAP: usize = 512;
        let version = lines::version(&self.path).map_err(store_error)?;
        if version == cache.version && (cache.complete || cache.grants.contains_key(root)) {
            return Ok(cache.grants.get(root).cloned());
        }
        let mut next = Ledger {
            version,
            complete: true,
            ..Default::default()
        };
        let mut requested = None;
        store::complete_jsonl_lines(&self.path, |line, number| {
            if line.trim_matches(params::space).is_empty() {
                return Ok(());
            }
            let invalid = || StoreError::Record {
                code: "Invalid modal answer grant",
                line: number,
            };
            let row = jsjson::document(line).map_err(|_| invalid())?;
            let key = text(&row["root"]);
            let at = text(&row["occurredAt"]);
            if key.is_empty()
                || row["authority"] != "operator"
                || !store::jobs::schema::datetime(at)
                || !crate::projection::sessions::valid_uuid(text(&row["eventId"]))
            {
                return Err(invalid());
            }
            match text(&row["recordType"]) {
                "modal-answer.granted" => {
                    if key == root {
                        requested = Some(at.to_owned());
                    }
                    if next.grants.len() < CAP || next.grants.contains_key(key) {
                        next.grants.insert(key.into(), at.into());
                    } else {
                        next.complete = false;
                    }
                }
                "modal-answer.revoked" => {
                    if key == root {
                        requested = None;
                    }
                    next.grants.remove(key);
                }
                _ => return Err(invalid()),
            }
            Ok(())
        })
        .map_err(store_error)?;
        if lines::version(&self.path).map_err(store_error)? != version {
            return Err(internal("Modal answer grants changed during read"));
        }
        *cache = next;
        Ok(requested)
    }

    pub fn allows_root(&self, canonical_root: &str) -> Result<bool, RpcError> {
        Ok(self
            .lookup(&mut self.ledger.lock(), canonical_root)?
            .is_some())
    }

    pub fn evaluate(&self, cwd: Option<&str>, kind: &str, answer: Option<&str>) -> MethodResult {
        self.decide(kind, answer, || cwd.and_then(repository_root))
    }

    pub(super) fn decide(
        &self,
        kind: &str,
        answer: Option<&str>,
        resolve: impl FnOnce() -> Option<String>,
    ) -> MethodResult {
        let deny = |reason: String| Ok(json!({"allowed":false,"reason":reason}));
        if !matches!(
            kind,
            "workspace-trust" | "hook-review" | "mcp-approval" | "plan-confirm"
        ) {
            return deny(format!(
                "Modal kind {kind} is never answerable by policy; it stays with the operator"
            ));
        }
        if kind == "hook-review" && answer != Some("continue-without-hooks") {
            return deny(if answer.is_none() {
                "A hook-review prompt is answerable only with continue-without-hooks, and this request named no answer to check".into()
            } else {
                "A hook-review prompt is answerable only with continue-without-hooks; every other answer stays with the operator".into()
            });
        }
        let Some(root) = resolve() else {
            return deny(
                "Worker cwd does not resolve to a Git repository, so no grant can cover it".into(),
            );
        };
        let allowed = self.allows_root(&root)?;
        let reason = if allowed {
            format!("Operator grant covers {root}")
        } else {
            format!(
                "No operator modal-answer grant covers {root}; grant one with `cyberdeck modal-answers on --root {root}`"
            )
        };
        Ok(json!({"allowed":allowed,"reason":reason,"root":root}))
    }
}

fn realpath(path: &str) -> Result<String, RpcError> {
    if path.contains('\0') {
        let escaped = path
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
            .replace('\0', "\\x00");
        return Err(RpcError::new(
            "ERR_INVALID_ARG_VALUE",
            format!(
                "The argument 'path' must be a string, Uint8Array, or URL without null bytes. Received '{escaped}'"
            ),
        ));
    }
    let path = std::fs::canonicalize(path).map_err(|e| {
        let code = e
            .raw_os_error()
            .map(|n| format!("{:?}", nix::errno::Errno::from_raw(n)))
            .unwrap_or_else(|| "INTERNAL_ERROR".into());
        let reason = e
            .to_string()
            .split(" (os error")
            .next()
            .unwrap_or_default()
            .to_lowercase();
        RpcError::new(&code, format!("{code}: {reason}, realpath '{path}'"))
    })?;
    Ok(jsjson::from_utf16(path.to_string_lossy().encode_utf16()))
}

fn canonical(path: &str) -> Result<String, RpcError> {
    let resolved = realpath(path)?;
    let stdout = git(
        &jsjson::node_utf8(&resolved),
        &["rev-parse", "--show-toplevel"],
    )?;
    let root = realpath(stdout.trim_matches(params::space))?;
    if resolved != root {
        return Err(internal(format!(
            "Modal answer grant root must be the exact Git repository root: {root}"
        )));
    }
    Ok(root)
}

fn repository_root(cwd: &str) -> Option<String> {
    let probe = |cwd: &str, args: &[&str]| {
        let value = git(cwd, args).ok()?.trim_matches(params::space).to_owned();
        (!value.is_empty()).then_some(value)
    };
    let cwd = jsjson::node_utf8(cwd);
    let common = probe(
        &cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let dir = Path::new(&common);
    let primary = if dir.ends_with(".git") {
        dir.parent()?.to_owned()
    } else if let Some(configured) = probe(&common, &["config", "--get", "core.worktree"]) {
        dir.join(configured)
    } else {
        let list = probe(&common, &["worktree", "list", "--porcelain"])?;
        let reported = Path::new(list.lines().next()?.strip_prefix("worktree ")?);
        if reported == dir {
            return None;
        }
        reported.to_owned()
    };
    realpath(primary.to_str()?).ok()
}

fn git(cwd: &str, args: &[&str]) -> Result<String, RpcError> {
    let mut argv = vec!["--no-optional-locks", "-C", cwd];
    argv.extend_from_slice(args);
    let env = Environment::from_iter([
        ("PATH".into(), "/usr/bin:/bin:/opt/homebrew/bin".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("LC_ALL".into(), "C".into()),
    ]);
    HostCommandRunner(tokio::runtime::Handle::current())
        .run(CommandRequest {
            executable: "git",
            args: &argv,
            cwd: "/",
            env: Some(&env),
            timeout_ms: 5000,
            max_buffer: 1024 * 1024,
        })
        .map_err(|e| internal(e.message))
}
