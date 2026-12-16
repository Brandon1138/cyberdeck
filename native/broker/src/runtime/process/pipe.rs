use super::*;
use bytes::BytesMut;
use serde_json::json;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};

fn framed(kind: &str, text: &str) -> Bytes {
    let mut body = crate::jsjson::to_vec(
        &json!({"type":kind,"text":crate::jsjson::from_utf16(text.encode_utf16())}),
    )
    .expect("flat stream event");
    body.push(b'\n');
    Bytes::from(body)
}
async fn pump(mut stream: impl AsyncRead + Unpin, owner: &Process, stderr: bool) {
    loop {
        let mut chunk = BytesMut::with_capacity(16 * 1024);
        match stream.read_buf(&mut chunk).await {
            Ok(0) => break,
            Err(e) => {
                owner.emit(RuntimeEvent::Output(framed(
                    "cyberdeck_process_error",
                    &e.to_string(),
                )));
                break;
            }
            Ok(_) => owner.emit(RuntimeEvent::Output(if stderr {
                framed("cyberdeck_stderr", &String::from_utf8_lossy(&chunk))
            } else {
                chunk.freeze()
            })),
        }
    }
}
pub(super) fn spawn(spec: &ProviderLaunchSpec, capacity: usize) -> Result<RuntimeHandle> {
    let mut cmd = command(spec);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match tokio::process::Command::from(cmd).spawn() {
        Ok(child) => child,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            let owner = Process::new(0, capacity, None);
            let code = if e.kind() == io::ErrorKind::NotFound {
                "ENOENT"
            } else {
                "EACCES"
            };
            owner.emit(RuntimeEvent::Output(framed(
                "cyberdeck_process_error",
                &format!("spawn {} {code}", spec.executable),
            )));
            owner.emit(RuntimeEvent::Exit(ProcessExit {
                exit_code: e.raw_os_error().map_or(1, |n| -n),
                signal: None,
            }));
            return Ok(owner);
        }
        Err(e) => return Err(e.into()),
    };
    let stdout = child.stdout.take().ok_or_else(closed)?;
    let stderr = child.stderr.take().ok_or_else(closed)?;
    let process = Process::new(child.id().ok_or_else(closed)?, capacity, None);
    let owner = process.clone();
    tokio::spawn(async move {
        let (status, _, _) = tokio::join!(
            owner.wait(&mut child),
            pump(stdout, &owner, false),
            pump(stderr, &owner, true)
        );
        let code = status.ok().and_then(|s| s.code()).unwrap_or(1);
        owner.emit(RuntimeEvent::Exit(ProcessExit {
            exit_code: code,
            signal: None,
        }));
    });
    Ok(process)
}
