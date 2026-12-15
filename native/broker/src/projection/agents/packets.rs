use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::io::Read;

impl Agents {
    /// Resolve the controller from the same resident generation that authorizes
    /// the write. Use a fresh view at each side of unlocked evidence I/O.
    pub(crate) fn resident_generation(
        &self,
        state: &Value,
        actor: Option<&str>,
    ) -> Result<Option<String>> {
        let b = &state["activeBinding"];
        if let Some(id) = actor {
            if b["sessionId"] != id || self.session(id)?["generation"] != state["activeGeneration"]
            {
                return Err(code("STRIGOI_STALE_INCARNATION"));
            }
            if !actors::allows(b, "thread.enqueue", Some(id), b["cwd"].as_str()) {
                return Err(code("CAPABILITY_DENIED"));
            }
        }
        Ok(state.get("activeBinding").map(actors::controller))
    }

    pub(crate) fn resident(&self, _: &Value) -> MethodResult {
        let state = self
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?;
        let id = state["activeBinding"]["sessionId"]
            .as_str()
            .or_else(|| state["transition"]["successor"]["sessionId"].as_str());
        let adopted = array(&state["continuityReceipts"]).iter().any(|r| {
            let identity = &r["adoption"]["identity"];
            id.is_some()
                && identity["sessionId"].as_str() == id
                && identity["generation"] == state["activeGeneration"]
                && r["packet"]["sha256"] == state["transition"]["packet"]["sha256"]
        });
        let mut out = json!({"state":state});
        if let Some(id) = id
            && let Some(runtime) = self.catalog()?.get(id)
        {
            out["runtime"] = runtime.as_ref().clone()
        }
        // A shadow reader cannot claim ownership or a ready runtime.
        out["ownership"] = json!(if id.is_some() { "unknown" } else { "none" });
        out["readiness"] = json!(if state.get("selection").is_some() {
            "held"
        } else {
            "unconfigured"
        });
        out["adoption"] = json!(if adopted {
            "acknowledged"
        } else if state.get("latestPacket").is_some() || num(&state["incarnation"]) > 1 {
            "pending"
        } else {
            "not-required"
        });
        out["usage"] = json!("unknown");
        Ok(out)
    }
    pub(crate) fn packet(&self, p: &Value) -> MethodResult {
        let id = text(&p["actorSessionId"]);
        let state = self
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?;
        let b = &state["activeBinding"];
        if b["sessionId"] != id || self.session(id)?["generation"] != state["activeGeneration"] {
            return Err(code("STRIGOI_STALE_INCARNATION"));
        }
        if !actors::allows(b, "thread.read", Some(id), b["cwd"].as_str()) {
            return Err(code("CAPABILITY_DENIED"));
        }
        let reference = &p["packet"];
        if !references(&state).any(|r| r == reference) {
            return Err(internal("STRIGOI_UNKNOWN_PACKET"));
        }
        let page = self.packet_page(reference, p["cursor"].as_str())?;
        // Never publish evidence on a different incarnation after I/O.
        if self
            .shared
            .bindings
            .lock()
            .resident_state()
            .map_err(store_error)?
            != state
        {
            return Err(code("STRIGOI_STALE_INCARNATION"));
        }
        Ok(page)
    }

    pub(super) fn packet_page(&self, reference: &Value, cursor: Option<&str>) -> MethodResult {
        let body = self.artifact(reference)?;
        if body.len() > 256 * 1024 {
            return Err(internal("STRIGOI_MANIFEST_TOO_LARGE"));
        }
        let packet = decode_record("packet", &body)?;
        if packet["coverageId"] != reference["coverageId"] {
            return Err(internal("STRIGOI_COVERAGE_MISMATCH"));
        }
        let count = num(&packet["sourceCount"]);
        let v2 = packet["schemaVersion"] == 2;
        if jsjson::node_utf8(text(&packet["prose"])).len() > 32768
            || (count == 0) != packet["inventory"].is_null()
            || (v2 && count != 0) != packet.get("inventoryPages").is_some()
        {
            return Err(internal("STRIGOI_INVENTORY_COUNT"));
        }
        let hash = text(&reference["sha256"]);
        let (page, next) = if v2 {
            if count == 0 {
                if cursor.is_some() {
                    return Err(invalid());
                }
                return Ok(json!({"packet":packet,"sources":[]}));
            }
            let (leaf, last, next) = self.index(&packet, hash, cursor)?;
            let page = decode_record("page", &self.artifact(&leaf["page"])?)?;
            let end = num(&leaf["offset"]) + array(&page["sources"]).len() as u64;
            if page.get("next").is_some() || end > count || (last && end != count) {
                return Err(internal("STRIGOI_INVENTORY_COUNT"));
            }
            (page, next)
        } else {
            self.legacy_page(&packet, hash, cursor)?
        };
        let mut out = json!({"packet":packet,"sources":[]});
        let mut bytes = 0;
        let mut sources = Vec::new();
        for row in array(&page["sources"]) {
            let mut source = row.clone();
            let content = self.source_text(row)?;
            bytes += content.len();
            if bytes > 32768 {
                return Err(internal("STRIGOI_SOURCE_TOO_LARGE"));
            }
            source["text"] = jsjson::from_utf16(content.encode_utf16()).into();
            sources.push(source);
        }
        out["sources"] = Value::Array(sources);
        if let Some(token) = next {
            out["nextCursor"] = json!(token)
        }
        Ok(out)
    }

    fn legacy_page(
        &self,
        packet: &Value,
        hash: &str,
        cursor: Option<&str>,
    ) -> Result<(Value, Option<String>)> {
        let count = num(&packet["sourceCount"]);
        let index = if let Some(token) = cursor {
            let s = token
                .strip_prefix(&format!("{hash}:"))
                .ok_or_else(invalid)?;
            let n = s.parse::<u64>().map_err(|_| invalid())?;
            if n.to_string() != s || n > count {
                return Err(invalid());
            }
            n
        } else {
            0
        };
        let mut current = packet["inventory"].clone();
        let mut seen = HashSet::new();
        let mut total = 0;
        for i in 0..=index {
            if current.is_null() {
                break;
            }
            if !seen.insert(text(&current["artifactId"]).to_owned()) {
                return Err(internal("STRIGOI_INVENTORY_CYCLE"));
            }
            let mut page = decode_record("page", &self.artifact(&current)?)?;
            total += array(&page["sources"]).len() as u64;
            if total > count || page["next"].is_null() && total != count {
                return Err(internal("STRIGOI_INVENTORY_COUNT"));
            }
            if i == index {
                let next = page.get("next").map(|_| format!("{hash}:{}", index + 1));
                return Ok((page, next));
            }
            current = page["next"].take();
        }
        if count == 0 && index == 0 {
            Ok((Value::Null, None))
        } else {
            Err(invalid())
        }
    }

    // A v2 cursor is a proof rooted at the manifest. Authenticate every
    // ancestor before using any caller-supplied reference for a file read.
    fn index(
        &self,
        packet: &Value,
        hash: &str,
        cursor: Option<&str>,
    ) -> Result<(Value, bool, Option<String>)> {
        let root = &packet["inventory"];
        let count = num(&packet["inventoryPages"]);
        let (index, mut path) = if let Some(s) = cursor {
            let bytes = URL_SAFE_NO_PAD
                .decode(s.strip_prefix("v2:").ok_or_else(invalid)?)
                .map_err(|_| invalid())?;
            let token =
                jsjson::document(&String::from_utf8_lossy(&bytes)).map_err(|_| invalid())?;
            let index = token["index"].as_u64().ok_or_else(invalid)?;
            let nodes = token["path"].as_array().ok_or_else(invalid)?;
            if token.as_object().is_none_or(|o| o.len() != 3)
                || token["packetHash"] != hash
                || index >= count
                || nodes.len() > depth(count)
            {
                return Err(invalid());
            }
            let path = nodes
                .iter()
                .map(|v| records::parse("node", v).map_err(|_| invalid()))
                .collect::<Result<Vec<_>>>()?;
            (index, path)
        } else {
            (0, self.descend(root, count)?)
        };
        let mut expected = text(&root["sha256"]);
        let mut remaining = count;
        let mut ordinal = index;
        let mut branch = None;
        for (i, node) in path.iter().enumerate() {
            if digest(&store::stringify(node).map_err(store_error)?) != expected {
                return Err(invalid());
            }
            if node.get("page").is_some() {
                if remaining != 1 || ordinal != 0 || i + 1 != path.len() {
                    return Err(invalid());
                }
            } else {
                let left = num(&node["left"]["count"]);
                if left + num(&node["right"]["count"]) != remaining {
                    return Err(invalid());
                }
                let child = if ordinal >= left {
                    ordinal -= left;
                    &node["right"]
                } else {
                    branch = Some(i);
                    &node["left"]
                };
                remaining = num(&child["count"]);
                expected = text(&child["ref"]["sha256"]);
            }
        }
        let leaf = path
            .last()
            .filter(|n| n.get("page").is_some())
            .ok_or_else(invalid)?
            .clone();
        let last = index + 1 == count;
        let next = if last {
            None
        } else {
            let i = branch.ok_or_else(invalid)?;
            let child = &path[i]["right"];
            let suffix = self.descend(&child["ref"], num(&child["count"]))?;
            path.truncate(i + 1);
            path.extend(suffix);
            let token = store::stringify(&json!({"packetHash":hash,"index":index+1,"path":path}))
                .map_err(store_error)?;
            Some(format!("v2:{}", URL_SAFE_NO_PAD.encode(token)))
        };
        Ok((leaf, last, next))
    }
    fn descend(&self, root: &Value, count: u64) -> Result<Vec<Value>> {
        let mut path = Vec::new();
        let mut current = root.clone();
        let mut seen = HashSet::new();
        loop {
            if !seen.insert(text(&current["sha256"]).to_owned()) {
                return Err(internal("STRIGOI_INVENTORY_CYCLE"));
            }
            if path.len() >= depth(count) {
                return Err(invalid());
            }
            let node = decode_record("node", &self.artifact(&current)?)?;
            current = node["left"]["ref"].clone();
            path.push(node);
            if current.is_null() {
                return Ok(path);
            }
        }
    }

    pub(super) fn source_text(&self, row: &Value) -> Result<String> {
        if row.get("text").is_some()
            || !row["sessionIds"].is_array()
            || !row["part"].is_number()
            || !row["sha256"].is_string()
            || row["coverageSourceId"] != source_digest(row, true).map_err(store_error)?
        {
            return Err(internal("STRIGOI_SOURCE_CORRUPT"));
        }
        self.artifact(&row["copy"])
    }

    fn artifact(&self, reference: &Value) -> Result<String> {
        let id = text(&reference["artifactId"]);
        if !records::uuid(id) {
            return Err(RpcError::new(
                "ARTIFACT_INVALID_ID",
                format!("Invalid artifact id {id}"),
            ));
        }
        let metadata = pages::open_copy(
            self.root(),
            &["artifacts", "metadata", &format!("{id}.json")],
        )
        .map_err(internal)?
        .ok_or_else(|| {
            RpcError::new("ARTIFACT_MISSING", format!("Artifact {id} does not exist"))
        })?;
        let raw = jsjson::document_reader(metadata.take(1024 * 1024)).map_err(internal)?;
        let corrupt = || {
            RpcError::new(
                "ARTIFACT_CORRUPT",
                format!("Artifact {id} metadata failed validation"),
            )
        };
        let d = records::parse("descriptor", &raw["descriptor"]).map_err(|_| corrupt())?;
        if raw.get("schemaVersion").is_some_and(|v| v != 1)
            || d["id"] != id
            || d["content"]["kind"] != "file"
        {
            return Err(corrupt());
        }
        let hash = text(&reference["sha256"]);
        if d["digest"] != format!("sha256:{hash}") {
            return Err(internal("STRIGOI_ARTIFACT_HASH_MISMATCH"));
        }
        if !Path::new(text(&d["content"]["path"]))
            .ends_with(Path::new("artifacts/sha256").join(hash))
        {
            return Err(RpcError::new(
                "ARTIFACT_PATH_ESCAPE",
                format!("Artifact {id} references an unexpected path"),
            ));
        }
        let mut file = pages::open_copy(self.root(), &["artifacts", "sha256", hash])
            .map_err(internal)?
            .ok_or_else(|| {
                RpcError::new(
                    "ARTIFACT_MISSING",
                    format!("Artifact content {id} does not exist"),
                )
            })?;
        let len = file.metadata().map_err(internal)?.len();
        if len > 10 * 1024 * 1024 {
            return Err(code("ARTIFACT_TOO_LARGE"));
        }
        if d["byteLength"] != len {
            return Err(RpcError::new(
                "ARTIFACT_CORRUPT",
                format!("Artifact {id} byte length does not match"),
            ));
        }
        let mut body = String::new();
        file.read_to_string(&mut body).map_err(internal)?;
        if digest(&body) != hash {
            return Err(RpcError::new(
                "ARTIFACT_CORRUPT",
                format!("Artifact {id} digest does not match"),
            ));
        }
        Ok(body)
    }
}

fn depth(count: u64) -> usize {
    1 + count
        .saturating_sub(1)
        .checked_ilog2()
        .map_or(0, |v| v as usize + 1)
}
fn invalid() -> RpcError {
    internal("STRIGOI_INVALID_CURSOR")
}
fn decode_record(name: &str, body: &str) -> MethodResult {
    records::parse(name, &*jsjson::document(body).map_err(internal)?)
}
pub(super) fn references(state: &Value) -> impl Iterator<Item = &Value> {
    [&state["latestPacket"], &state["transition"]["packet"]]
        .into_iter()
        .chain(
            array(&state["continuityReceipts"])
                .iter()
                .map(|r| &r["packet"]),
        )
        .filter(|r| !r.is_null())
}
