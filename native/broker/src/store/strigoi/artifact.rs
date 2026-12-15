//! P2-MERGE(p2-jobs): replace put/get with ArtifactStore::write/read. Keep
//! descriptor and SHA-256 verification before admitting a reference. Both
//! content and metadata are durable before the source log or packet CAS.
use super::*;
use std::fs;
const LIMIT: usize = 10 * 1024 * 1024;
const JSON: &str = "application/json";

impl StrigoiStore {
    pub(super) fn put(&self, kind: &str, content: &str) -> Result<Value> {
        self.put_named(kind, kind, content)
    }
    pub(super) fn put_named(&self, name: &str, kind: &str, content: &str) -> Result<Value> {
        if content.len() > LIMIT {
            return Err(diagnostic(
                "ARTIFACT_TOO_LARGE",
                format!("Artifact is {} bytes; limit is {LIMIT}", content.len()),
            ));
        }
        let id = self.env.uuid();
        let digest = wire::digest(content);
        let root = self.root.join("artifacts");
        let bodies = root.join("sha256");
        let descriptors = root.join("metadata");
        let path = bodies.join(&digest);
        files::ensure_private_directory(&bodies)?;
        files::ensure_private_directory(&descriptors)?;
        match files::optional(fs::read(&path))? {
            None => files::write_atomic_private_file(&path, content)?,
            Some(bytes) if bytes != content.as_bytes() => {
                return Err(diagnostic(
                    "ARTIFACT_CORRUPT",
                    format!("Digest collision at {}", path.display()),
                ));
            }
            _ => {}
        }
        let path = jsjson::from_utf16(path.to_string_lossy().encode_utf16());
        let meta = json!({"schemaVersion":1,"logicalKind":kind,"descriptor":{
            "schemaVersion":1,"id":id,"name":format!("{name}.json"),"mediaType":JSON,"byteLength":content.len(),
            "digest":format!("sha256:{digest}"),"content":{"kind":"file","path":path,"mediaType":JSON},"createdAt":self.env.now()
        }});
        files::write_atomic_private_file(
            &descriptors.join(format!("{id}.json")),
            wire::line(&meta)?,
        )?;
        // P2-MERGE(p2-jobs): invalidate the jobs artifact inventory here,
        // after metadata directory sync, including unreferenced packet copies.
        Ok(json!({"artifactId":id,"sha256":digest}))
    }
    pub(super) fn body_path(&self, reference: &Value) -> Result<String> {
        require(archive::digest_string(&reference["sha256"]))?;
        let path = self
            .root
            .join("artifacts/sha256")
            .join(string(reference, "sha256")?);
        Ok(jsjson::from_utf16(path.to_string_lossy().encode_utf16()))
    }
    pub(super) fn get(&self, reference: &Value) -> Result<String> {
        let id = string(reference, "artifactId")?;
        if !wire::uuid(id) {
            return Err(diagnostic(
                "ARTIFACT_INVALID_ID",
                format!("Invalid artifact id {id}"),
            ));
        }
        let root = self.root.join("artifacts");
        let meta = files::optional(fs::read(root.join(format!("metadata/{id}.json"))))?
            .ok_or_else(|| {
                diagnostic("ARTIFACT_MISSING", format!("Artifact {id} does not exist"))
            })?;
        let text = String::from_utf8_lossy(&meta);
        let m = jsjson::document(&text).map_err(|e| {
            diagnostic(
                "ARTIFACT_CORRUPT",
                format!(
                    "Artifact {id} metadata is invalid JSON: {}",
                    jsjson::syntax_message(&text, &e)
                ),
            )
        })?;
        if let Some(v) = m.get("schemaVersion").filter(|v| *v != 1) {
            let version = v
                .as_str()
                .map(str::to_owned)
                .unwrap_or(jsjson::stringify(v)?);
            return Err(diagnostic(
                "SCHEMA_VERSION_UNSUPPORTED",
                format!("Unsupported artifact schema version {version}"),
            ));
        }
        let error = || {
            diagnostic(
                "ARTIFACT_CORRUPT",
                format!("Artifact {id} metadata failed validation"),
            )
        };
        let descriptor = schema::parse("descriptor", &m["descriptor"]).map_err(|_| error())?;
        if descriptor["id"] != id
            || m.get("logicalKind")
                .is_some_and(|k| k.as_str().is_none_or(str::is_empty))
        {
            return Err(error());
        }
        if descriptor["content"]["kind"] != "file" {
            return Err(diagnostic(
                "ARTIFACT_CORRUPT",
                format!("Stored artifact {id} is not a file reference"),
            ));
        }
        let hash = descriptor["digest"]
            .as_str()
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|s| archive::digest_string(&Value::from(*s)))
            .ok_or_else(|| {
                diagnostic("ARTIFACT_CORRUPT", "Artifact digest is missing or invalid")
            })?;
        let expected = root.join("sha256").join(hash);
        let path = jsjson::node_utf8(string(&descriptor["content"], "path")?);
        if Path::new(path.as_ref()) != expected {
            if !Path::new(path.as_ref()).starts_with(&root) {
                return Err(diagnostic(
                    "ARTIFACT_PATH_ESCAPE",
                    format!("Artifact path escapes store root: {path}"),
                ));
            }
            return Err(diagnostic(
                "ARTIFACT_PATH_ESCAPE",
                format!("Artifact {id} references an unexpected path"),
            ));
        }
        let meta = files::optional(fs::symlink_metadata(&expected))?.ok_or_else(|| {
            diagnostic(
                "ARTIFACT_MISSING",
                format!("Artifact content {id} does not exist"),
            )
        })?;
        if !meta.is_file() {
            return Err(diagnostic(
                "ARTIFACT_CORRUPT",
                format!("Artifact content {id} is not a file"),
            ));
        }
        if meta.len() > LIMIT as u64 {
            return Err(diagnostic(
                "ARTIFACT_TOO_LARGE",
                format!("Artifact is {} bytes; read limit is {LIMIT}", meta.len()),
            ));
        }
        if descriptor["byteLength"] != meta.len() {
            return Err(diagnostic(
                "ARTIFACT_CORRUPT",
                format!("Artifact {id} byte length does not match"),
            ));
        }
        let bytes = fs::read(expected)?;
        if wire::digest(&bytes) != hash {
            return Err(diagnostic(
                "ARTIFACT_CORRUPT",
                format!("Artifact {id} digest does not match"),
            ));
        }
        let text = String::from_utf8_lossy(&bytes);
        if reference["sha256"] != wire::digest(text.as_bytes()) {
            return Err(plain("STRIGOI_ARTIFACT_HASH_MISMATCH"));
        }
        Ok(text.into_owned())
    }
}
