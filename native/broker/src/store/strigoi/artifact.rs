//! Share the jobs store's descriptor, lexical path and digest checks. The
//! Strigoi reference additionally authenticates the UTF-8 decoded text.
use super::super::{artifacts::ArtifactStore, jobs::Sources};
use super::*;

impl StrigoiStore {
    pub(super) fn put(&self, kind: &str, content: &str) -> Result<Value> {
        self.put_named(kind, kind, content)
    }
    pub(super) fn put_named(&self, name: &str, kind: &str, content: &str) -> Result<Value> {
        let clock = self.env.clone();
        let ids = self.env.clone();
        let artifact = ArtifactStore::new(&self.root)
            .with_sources(Sources::new(move || clock.now(), move || ids.uuid()))
            .put(
                content.as_bytes(),
                &json!({
                    "name":format!("{name}.json"),"logicalKind":kind,"mediaType":"application/json"
                }),
            )?;
        Ok(json!({"artifactId":artifact["descriptor"]["id"],"sha256":wire::digest(content)}))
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
        let artifact = ArtifactStore::new(&self.root).get(string(reference, "artifactId")?)?;
        let text = String::from_utf8_lossy(&artifact.content);
        if reference["sha256"] != wire::digest(text.as_bytes()) {
            return Err(plain("STRIGOI_ARTIFACT_HASH_MISMATCH"));
        }
        Ok(text.into_owned())
    }
}
