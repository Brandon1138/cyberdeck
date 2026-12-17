//! The registry port is also used internally without an agent read cursor.
//! The existing agent.scout.read RPC owns grants and monotonic cursor checks.
use super::*;
use std::os::unix::fs::{FileExt, OpenOptionsExt};

fn decode(bytes: &[u8], end: bool) -> Result<(String, u64)> {
    for trim in 0..=3.min(bytes.len()) {
        let n = bytes.len() - trim;
        if (n > 0 || end)
            && let Ok(s) = std::str::from_utf8(&bytes[..n])
        {
            return Ok((s.strip_prefix('\u{feff}').unwrap_or(s).to_owned(), n as u64));
        }
    }
    if end {
        return Ok((
            String::from_utf8_lossy(bytes).into_owned(),
            bytes.len() as u64,
        ));
    }
    Err(internal(
        "Scout artifact byte cursor does not point to a UTF-8 boundary",
    ))
}

impl SessionCore {
    pub async fn read_scout_artifact(
        &self,
        id: &str,
        artifact: &str,
        after: u64,
        max: usize,
    ) -> Result<Value> {
        let row = self.get(id)?;
        if row["profile"] != "scout" || !row["scout"].is_object() {
            return Err(Error::new(
                "INVALID_WORKER_PROFILE",
                format!("Session {id} is not a Scout"),
            ));
        }
        let supervisor = self.supervisor(id);
        let _owned = supervisor.tail.lock().await;
        let root = self.root().to_path_buf();
        let id = id.to_owned();
        let artifact = artifact.to_owned();
        blocking(move||{
            let state=&row["scout"];
            let (field,file)=match artifact.as_str(){
                "card" if Path::new(text(&state["reportPath"])).ends_with("report.json")=>("reportPath","report.json"),
                "card"=>("reportPath","card.md"),
                "trace"=>("tracePath","trace.jsonl"),
                "evidence"=>("evidencePath","evidence.md"),
                _=>return Err(Error::new("INVALID_REQUEST","Unknown Scout artifact")),
            };
            let empty=||json!({"artifact":artifact,"text":"","afterByte":after,"nextByte":after,"totalBytes":0,"complete":true});
            let Some(name)=state[field].as_str() else{return Ok(empty())};
            let dir=Path::new(text(&state["dropBoxPath"]));
            if !dir.is_absolute()||!dir.ends_with(Path::new("scouts").join(&id))||dir.join(file)!=Path::new(name){
                return Err(internal("Invalid Scout artifact path"))
            }
            let file=card::directory(&root,&id)?.join(file);
            let Some(handle)=store::files::optional(std::fs::OpenOptions::new().read(true)
                .custom_flags(libc::O_NOFOLLOW|libc::O_NONBLOCK).open(file))? else{return Ok(empty())};
            let metadata=handle.metadata()?;
            if !metadata.is_file(){return Err(internal("Invalid Scout artifact"))}
            let total=metadata.len();
            let start=after.min(total);
            let mut bytes=vec![0;max.clamp(4,64*1024).min((total-start) as usize)];
            let n=handle.read_at(&mut bytes,start)?;
            let (content,used)=decode(&bytes[..n],start+n as u64>=total)?;
            let next=start+used;
            Ok(json!({"artifact":artifact,"text":content,"afterByte":start,"nextByte":next,"totalBytes":total,"complete":next>=total}))
        }).await
    }
}
