use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone)]
pub struct OrbStackClient {
    endpoint: String,
    runner: Arc<dyn CommandRunner>,
}
pub(super) fn environment() -> IndexMap<String, String> {
    ["PATH", "HOME"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.into(), v)))
        .collect()
}
pub fn container_name(r: &Value) -> Result<String> {
    Ok(format!(
        "cyberdeck-{}-{}",
        uuid(text(&r["brokerId"]))?,
        uuid(text(&r["executionId"]))?
    ))
}
fn valid(v: &Value) -> bool {
    let c = &v["Config"];
    let host = &v["HostConfig"];
    let state = &v["State"];
    let strings =
        |v: &Value| v.is_null() || v.as_array().is_some_and(|a| a.iter().all(Value::is_string));
    v["Id"].is_string()
        && v["Name"].is_string()
        && c["User"].is_string()
        && c["Image"].is_string()
        && c.get("Labels").is_some_and(|l| {
            l.is_null()
                || l.as_object()
                    .is_some_and(|o| o.values().all(Value::is_string))
        })
        && state["Running"].is_boolean()
        && state["ExitCode"].is_i64()
        && state["OOMKilled"].is_boolean()
        && ["Memory", "MemorySwap", "NanoCpus", "PidsLimit"]
            .iter()
            .all(|k| host[*k].is_number())
        && ["Privileged", "ReadonlyRootfs"]
            .iter()
            .all(|k| host[*k].is_boolean())
        && ["PidMode", "IpcMode", "NetworkMode"]
            .iter()
            .all(|k| host[*k].is_string())
        && ["CapAdd", "CapDrop", "SecurityOpt"]
            .iter()
            .all(|k| host.get(*k).is_some_and(strings))
        && host
            .get("Devices")
            .is_some_and(|d| d.is_null() || d.is_array())
        && strings(&host["ExtraHosts"])
        && v["Mounts"].as_array().is_some_and(|a| {
            a.iter().all(|m| {
                m["Source"].is_string() && m["Destination"].is_string() && m["RW"].is_boolean()
            })
        })
}
impl OrbStackClient {
    pub fn new(endpoint: String, runner: Arc<dyn CommandRunner>) -> Result<Self> {
        if !endpoint.starts_with("unix:///") {
            return Err(err("ORBSTACK_ENDPOINT_INVALID"));
        }
        Ok(Self { endpoint, runner })
    }
    async fn run(&self, args: &[&str]) -> Result<String> {
        let argv: Vec<String> = ["--context", "orbstack"]
            .into_iter()
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect();
        let runner = self.runner.clone();
        blocking(move || {
            let args: Vec<_> = argv.iter().map(String::as_str).collect();
            runner
                .run(CommandRequest {
                    executable: "docker",
                    args: &args,
                    cwd: ".",
                    env: Some(&environment()),
                    timeout_ms: 60000,
                    max_buffer: 8 * 1024 * 1024,
                })
                .map_err(|e| RegistryError::new("ORBSTACK_COMMAND_FAILED", e.message))
        })
        .await
    }
    pub async fn verify(&self) -> Result<()> {
        let ctx = parse(&self.run(&["context", "inspect", "orbstack"]).await?)?;
        if ctx.as_array().is_none_or(|a| a.len() != 1)
            || ctx[0]["Name"] != "orbstack"
            || ctx[0]["Endpoints"]["docker"]["Host"] != self.endpoint
        {
            return Err(err("ORBSTACK_ENDPOINT_INVALID"));
        }
        Ok(())
    }
    pub async fn command(&self, args: &[&str]) -> Result<String> {
        self.verify().await?;
        self.run(args).await
    }
    pub async fn capacity(&self) -> Result<(f64, f64)> {
        let info = parse(&self.command(&["info", "--format", "{{json .}}"]).await?)?;
        let cpus = info["NCPU"].as_f64().unwrap_or_default();
        let memory = info["MemTotal"].as_f64().unwrap_or_default();
        if cpus <= 0. || memory <= 0. || info["MemoryLimit"] != true {
            return Err(err("CONTAINER_CAPACITY_INVALID"));
        }
        Ok((cpus, memory))
    }
    pub async fn inspect(&self, r: &Value) -> Result<Option<Value>> {
        let name = container_name(r)?;
        let ids = self
            .command(&[
                "ps",
                "-a",
                "--filter",
                &format!("name=^/{name}$"),
                "--format",
                "{{.ID}}",
            ])
            .await?;
        if ids.trim().is_empty() {
            return Ok(None);
        }
        let mut list = parse(&self.command(&["inspect", &name]).await?)?;
        if list.as_array().is_none_or(|a| a.len() != 1) || !valid(&list[0]) {
            return Err(err("CONTAINER_INSPECTION_INVALID"));
        }
        let v = list[0].take();
        let labels = &v["Config"]["Labels"];
        if labels["cyberdeck.broker"] != r["brokerId"]
            || labels["cyberdeck.execution"] != r["executionId"]
            || labels["cyberdeck.worker"] != r["workerId"]
            || r.get("backendId").is_some_and(|id| *id != v["Id"])
        {
            return Err(err("CONTAINER_OWNERSHIP_MISMATCH"));
        }
        if !hex_id(text(&v["Id"]), 64) {
            return Err(err("CONTAINER_ID_INVALID"));
        }
        Ok(Some(v))
    }
    pub async fn stop(&self, r: &Value, force: bool) -> Result<Option<Value>> {
        let Some(v) = self.inspect(r).await? else {
            return Ok(None);
        };
        if v["State"]["Running"] != true {
            return Ok(Some(v));
        }
        let id = text(&v["Id"]);
        if force {
            self.command(&["kill", id]).await?;
        } else {
            self.command(&["stop", "--timeout", "10", id]).await?;
        }
        let stopped = self.inspect(r).await?;
        if stopped
            .as_ref()
            .is_some_and(|v| v["State"]["Running"] == true)
        {
            return Err(err("CONTAINER_STOP_UNCONFIRMED"));
        }
        Ok(stopped)
    }
    pub async fn resize(&self, r: &Value, cols: u16, rows: u16) -> Result<()> {
        self.verify().await?;
        let id = text(&r["backendId"]);
        if !hex_id(id, 64) {
            return Err(err("CONTAINER_ID_INVALID"));
        }
        tokio::time::timeout(Duration::from_secs(5),async{
            let mut socket=tokio::net::UnixStream::connect(&self.endpoint[7..]).await?;
            let body=format!("POST /containers/{id}/resize?w={cols}&h={rows} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            socket.write_all(body.as_bytes()).await?;
            let mut response=Vec::new();
            socket.take(65537).read_to_end(&mut response).await?;
            if response.len()>65536||!response.windows(4).any(|s|s==b"\r\n\r\n")||
                !(response.starts_with(b"HTTP/1.1 200 ")||response.starts_with(b"HTTP/1.0 200 ")){
                return Err(err("CONTAINER_RESIZE_FAILED"))
            }
            Ok(())
        }).await.map_err(|_|err("CONTAINER_RESIZE_TIMEOUT"))?
    }
}
