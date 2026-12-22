use super::live::*;
use std::{collections::HashMap, io::Write, path::Path};
use store::{
    StoreError,
    lines::{Version, version},
};

#[derive(Default)]
pub(super) struct Preferences {
    approvals: Snapshot,
    egress: Snapshot,
    modal: Snapshot,
    mode: Option<(Option<Version>, bool)>,
}
#[derive(Default)]
struct Snapshot {
    stamp: Option<Version>,
    values: HashMap<String, String>,
}

impl Snapshot {
    fn load(&mut self, path: &Path, kind: &str) -> Result<(), RpcError> {
        let current = version(path).map_err(internal)?;
        if self.stamp == current {
            return Ok(());
        }
        let mut next = HashMap::new();
        store::complete_jsonl_lines(path, |line, n| {
            if line.trim().is_empty() {
                return Ok(());
            }
            let invalid = || StoreError::Record {
                code: match kind {
                    "scout-egress" => "Invalid Scout egress grant",
                    "modal-answer" => "Invalid modal answer grant",
                    _ => "Invalid provider permission preference",
                },
                line: n,
            };
            let row = jsjson::document(line).map_err(|_| invalid())?;
            if !crate::projection::sessions::valid_uuid(text(&row["eventId"])) {
                return Err(invalid());
            }
            if kind == "permission" {
                let provider = text(&row["provider"]);
                if row["recordType"] != "provider.permission-policy"
                    || !store::attention::timestamp(text(&row["persistedAt"]))
                    || !provider
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_lowercase)
                    || !provider
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                    || !matches!(text(&row["policy"]), "automatic" | "permissioned")
                {
                    return Err(invalid());
                }
                next.insert(provider.to_owned(), text(&row["policy"]).to_owned());
            } else {
                let root = text(&row["root"]);
                let at = text(&row["occurredAt"]);
                if root.is_empty()
                    || row["authority"] != "operator"
                    || !store::attention::timestamp(at)
                    || (kind == "scout-egress"
                        && (row["profile"] != "scout"
                            || row["provider"] != "cursor"
                            || row["access"] != "read-only"))
                {
                    return Err(invalid());
                }
                if row["recordType"] == format!("{kind}.granted") {
                    next.insert(root.to_owned(), at.to_owned());
                } else if row["recordType"] == format!("{kind}.revoked") {
                    next.remove(root);
                } else {
                    return Err(invalid());
                }
            }
            Ok(())
        })
        .map_err(internal)?;
        if version(path).map_err(internal)? != current {
            return Err(internal("Grant journal changed during read"));
        }
        self.stamp = current;
        self.values = next;
        Ok(())
    }
}
impl Live {
    pub(crate) fn approval(&self, p: &mut Value, orc: bool) -> Result<(), RpcError> {
        if p.get("approvalMode").is_some() {
            return Ok(());
        }
        let provider = text(&p["provider"]);
        let mut prefs = self.preferences.lock();
        prefs.approvals.load(
            &self
                .shared
                .ctx
                .state_dir
                .join("preferences/provider-permissions.jsonl"),
            "permission",
        )?;
        let auto = match prefs.approvals.values.get(provider).map(String::as_str) {
            Some("automatic") if provider == "grok" => {
                return Err(RpcError::new(
                    "APPROVAL_MODE_NOT_SUPPORTED",
                    "Grok Build requires interactive approval",
                ));
            }
            Some("automatic") if provider == "antigravity" => {
                return Err(RpcError::new(
                    "APPROVAL_MODE_NOT_SUPPORTED",
                    "Antigravity does not support automatic permission policy",
                ));
            }
            Some(policy) => policy == "automatic",
            None if orc && provider == "claude" => true,
            None => return Ok(()),
        };
        p["approvalMode"] = if auto { "auto" } else { "prompt" }.into();
        Ok(())
    }
    pub(super) fn mode(&self) -> Result<&'static str, RpcError> {
        let mut prefs = self.preferences.lock();
        let store =
            store::worker_preferences::WorkerPreferenceStore::new(&self.shared.ctx.state_dir);
        let stamp = version(&store.path).map_err(internal)?;
        if prefs.mode.is_none_or(|(s, _)| s != stamp) {
            prefs.mode = Some((stamp, store.get().map_err(internal)?))
        }
        Ok(if prefs.mode.is_some_and(|(_, v)| v) {
            "caveman"
        } else {
            "normal"
        })
    }
    pub(super) fn modal_granted(&self, root: &str) -> Result<bool, RpcError> {
        let mut prefs = self.preferences.lock();
        prefs.modal.load(
            &self
                .shared
                .ctx
                .state_dir
                .join("orchestration/modal-answer-grants.jsonl"),
            "modal-answer",
        )?;
        Ok(prefs.modal.values.contains_key(root))
    }
    pub(super) fn egress(&self, p: &Value) -> MethodResult {
        let root = block(
            crate::providers::cursor::workspace_state::canonical_scout_repository_root(Path::new(
                text(&p["root"]),
            )),
        )
        .map_err(|e| RpcError::new(e.code.unwrap_or("INTERNAL_ERROR"), e.message))?;
        self.canonical_grant(&root.to_string_lossy(), p["enabled"].as_bool())
    }
    pub(super) fn canonical_grant(&self, root: &str, enabled: Option<bool>) -> MethodResult {
        let path = self
            .shared
            .ctx
            .state_dir
            .join("orchestration/scout-egress-grants.jsonl");
        let mut prefs = self.preferences.lock();
        let grants = &mut prefs.egress;
        grants.load(&path, "scout-egress")?;
        if let Some(enable) = enabled
            && grants.values.contains_key(root) != enable
        {
            let row = json!({"recordType":if enable{"scout-egress.granted"}else{"scout-egress.revoked"},
                "eventId":uuid(),"occurredAt":now(),"root":root,"provider":"cursor","profile":"scout","access":"read-only","authority":"operator"});
            let mut file = store::files::open_private_append_file(&path).map_err(internal)?;
            writeln!(file, "{}", jsjson::stringify(&row).map_err(internal)?).map_err(internal)?;
            store::files::sync_and_close(file).map_err(internal)?;
            grants.load(&path, "scout-egress")?;
        }
        let mut out = json!({"root":root,"enabled":grants.values.contains_key(root)});
        if let Some(at) = grants.values.get(root) {
            out["grant"] = json!({"root":root,"provider":"cursor","profile":"scout","access":"read-only","authority":"operator","grantedAt":at});
        }
        Ok(out)
    }
}

pub(crate) fn warnings(p: &Value, orc: bool) -> Vec<&'static str> {
    if p["approvalMode"] != "auto" {
        return vec![];
    }
    match text(&p["provider"]) {
        "codex" if !orc => vec![
            "codex applies automatic approval to shell execution but not to Cyberdeck MCP tool calls, so a session that reports over MCP will still stop at an interactive approval prompt. Instruct it to report through the `cyberdeck` CLI instead.",
        ],
        "claude" if p["sandbox"] == "read-only" => vec![
            "Claude's only write-denying permission mode is `plan`, which still asks before leaving it. Automatic approval cannot be honored without widening the read-only sandbox this request asked for.",
        ],
        "cursor" if p["sandbox"] == "read-only" => vec![
            "Cursor grants automatic approval with `/run-everything`, which is not bounded by the read-only mode. It is withheld so a read-only request is not widened; the session keeps asking.",
        ],
        _ => vec![],
    }
}
