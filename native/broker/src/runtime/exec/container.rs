use super::*;
use network::{activate_worker_network, prepare_worker_network};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

#[derive(Clone)]
pub struct ContainerProfile {
    pub image: String,
    pub cpus: f64,
    pub memory_bytes: u64,
    pub slots: usize,
    pub network: String,
}
impl ContainerProfile {
    pub fn from_config(c: &Value) -> Result<Self> {
        let p = Self {
            image: text(&c["image"]).into(),
            cpus: c["cpus"].as_f64().unwrap_or(2.),
            memory_bytes: c["memoryBytes"].as_u64().unwrap_or(4 << 30),
            slots: c["slots"].as_u64().unwrap_or(2) as usize,
            network: c["network"].as_str().unwrap_or("egress").into(),
        };
        p.validate()?;
        Ok(p)
    }
    fn validate(&self) -> Result<()> {
        if !self
            .image
            .strip_prefix("sha256:")
            .is_some_and(|s| hex_id(s, 64))
            || !self.cpus.is_finite()
            || self.cpus <= 0.
            || !(64 * 1024 * 1024..=jsjson::MAX_SAFE_INTEGER).contains(&self.memory_bytes)
            || !matches!(self.network.as_str(), "none" | "egress")
        {
            return Err(err("CONTAINER_PROFILE_INVALID"));
        }
        Ok(())
    }
    pub fn support(&self) -> Value {
        if self.network == "none" {
            json!({"network":"none","supported":false,"reason":"readiness/report gateway and provider APIs require egress; no non-network transport is proved"})
        } else {
            json!({"network":"egress","supported":true})
        }
    }
    fn create(
        &self,
        r: &Value,
        ctx: &Value,
        read_only: bool,
        pipe: bool,
        host: Option<&str>,
    ) -> Result<Vec<String>> {
        let mount = |source: &Value, target: &str, ro: bool| -> Result<String> {
            let path = text(source);
            if path.contains(',') {
                return Err(err("CONTAINER_MOUNT_PATH_UNSUPPORTED"));
            }
            Ok(format!(
                "type=bind,src={path},dst={target}{}",
                if ro { ",readonly" } else { "" }
            ))
        };
        let mut args = vec![];
        let mut add = |items: &[&str]| args.extend(items.iter().map(|s| s.to_string()));
        add(&[
            "create",
            "--name",
            &container_name(r)?,
            "--label",
            &format!("cyberdeck.broker={}", text(&r["brokerId"])),
            "--label",
            &format!("cyberdeck.worker={}", text(&r["workerId"])),
            "--label",
            &format!("cyberdeck.execution={}", text(&r["executionId"])),
            "--init",
            "--user",
            "1000:1000",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--read-only",
            "--pids-limit",
            "512",
            "--cpus",
            &encode(&jsjson::number(self.cpus))?,
            "--memory",
            &self.memory_bytes.to_string(),
            "--memory-swap",
            &self.memory_bytes.to_string(),
            "--network",
            "bridge",
            "--interactive",
        ]);
        if let Some(ip) = host {
            add(&["--add-host", &format!("host.docker.internal:{ip}")])
        }
        if !pipe {
            add(&["--tty"])
        }
        add(&[
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=268435456",
            "--mount",
            &mount(&ctx["workspace"]["hostPath"], "/workspace", read_only)?,
            "--mount",
            &mount(&ctx["hostState"], "/home/worker", false)?,
            "--mount",
            &mount(&ctx["hostCredentials"], "/run/credentials", true)?,
            "--env",
            &format!("CYBERDECK_REPORT_URL={}", text(&ctx["reportingUrl"])),
            &self.image,
            "node",
            "/opt/cyberdeck/launch.mjs",
        ]);
        Ok(args)
    }
    fn boundary(
        &self,
        v: &Value,
        ctx: &Value,
        read_only: bool,
        network_host: Option<&str>,
    ) -> Result<()> {
        let h = &v["HostConfig"];
        let mounts = v["Mounts"]
            .as_array()
            .ok_or_else(|| err("CONTAINER_BOUNDARY_MISMATCH"))?;
        let has = |source: &Value, target: &str, rw: bool| {
            mounts
                .iter()
                .any(|m| m["Source"] == *source && m["Destination"] == target && m["RW"] == rw)
        };
        if v["Config"]["Image"] != self.image
            || v["Config"]["User"] != "1000:1000"
            || h["Privileged"] != false
            || h["Memory"] != self.memory_bytes
            || h["MemorySwap"] != self.memory_bytes
            || h["NanoCpus"].as_f64() != Some(self.cpus * 1e9)
            || h["ReadonlyRootfs"] != true
            || h["PidsLimit"] != 512
            || h["NetworkMode"] != "bridge"
            || h["PidMode"] != ""
            || !matches!(text(&h["IpcMode"]), "private" | "")
            || network_host
                .is_some_and(|ip| h["ExtraHosts"] != json!([format!("host.docker.internal:{ip}")]))
            || ["Devices", "CapAdd"]
                .iter()
                .any(|k| h[*k].as_array().is_some_and(|a| !a.is_empty()))
            || !h["CapDrop"]
                .as_array()
                .is_some_and(|a| a.iter().any(|s| s == "ALL"))
            || !h["SecurityOpt"]
                .as_array()
                .is_some_and(|a| a.iter().any(|s| text(s).starts_with("no-new-privileges")))
            || mounts.len() != 3
            || !has(&ctx["workspace"]["hostPath"], "/workspace", !read_only)
            || !has(&ctx["hostState"], "/home/worker", true)
            || !has(&ctx["hostCredentials"], "/run/credentials", false)
        {
            return Err(err("CONTAINER_BOUNDARY_MISMATCH"));
        }
        Ok(())
    }
}
#[derive(Clone)]
pub struct OrbStackExecutor {
    pub slots: Arc<ExecutionSlotScheduler>,
    pub profile: ContainerProfile,
    pub(super) client: OrbStackClient,
    pub(super) health: LiveHealth,
    contexts: Arc<dyn ContainerContexts>,
    reservations: Arc<Mutex<IndexMap<String, (u64, Reservation)>>>,
    attach: Arc<dyn SessionRuntimeAdapter>,
    evidence: PathBuf,
    proxy: u16,
}
impl OrbStackExecutor {
    pub fn new(
        client: OrbStackClient,
        profile: ContainerProfile,
        contexts: Arc<dyn ContainerContexts>,
        attach: Arc<dyn SessionRuntimeAdapter>,
        evidence: PathBuf,
        proxy: u16,
        health: LiveHealth,
    ) -> Result<Self> {
        profile.validate()?;
        let slots = ExecutionSlotScheduler::new(profile.slots, health.clone())?;
        Ok(Self {
            client,
            profile,
            contexts,
            attach,
            evidence,
            proxy,
            health,
            slots,
            reservations: Default::default(),
        })
    }
    pub(super) fn release(&self, r: &Value) {
        let mut map = self.reservations.lock();
        let id = text(&r["executionId"]);
        if map.get(id).is_some_and(|(g, _)| r["generation"] == *g) {
            map.shift_remove(id);
        }
    }
    async fn prepare_guest(&self, input: ExecutionLaunchInput) -> Result<PreparedExecution> {
        let p = &self.profile;
        let s = &input.launch;
        if p.network == "none" {
            return Err(err("CONTAINER_NETWORK_PROFILE_UNSUPPORTED"));
        }
        if s.cwd != Path::new("/workspace")
            || !matches!(s.executable.as_str(), "node" | "codex" | "claude")
            || s.env.keys().any(|k| !adapter::allowed(k))
        {
            return Err(err("CONTAINER_LAUNCH_NOT_TARGETED"));
        }
        let (cpus, memory) = self.client.capacity().await?;
        if p.slots as f64 * p.cpus > cpus || p.slots as f64 * p.memory_bytes as f64 > memory * 0.8 {
            return Err(err("CONTAINER_CAPACITY_EXCEEDED"));
        }
        let id = text(&input.identity["executionId"]);
        let slot = self.slots.reserve(id, &input.signal).await?;
        check(&input.signal)?;
        let ctx = self.contexts.prepare(&input).await?;
        let read_only = input.record["sandbox"] == "read-only";
        let host = if read_only {
            None
        } else {
            Some(prepare_worker_network(&self.client, &p.image, &ctx, self.proxy).await?)
        };
        check(&input.signal)?;
        let mut r = input.identity;
        r["executor"] = CONTAINER.into();
        r["workspaceId"] = ctx["workspace"]["hostPath"].clone();
        let launch = json!({"executable":s.executable,"args":s.args,"env":s.env,"cwd":ctx["guest"]["workspace"],"networkRestricted":!read_only});
        let path = Path::new(text(&ctx["hostCredentials"])).join("launch.json");
        blocking(move || atomic(&path, encode(&launch)?)).await?;
        let mut inspected = self.client.inspect(&r).await?;
        check(&input.signal)?;
        if inspected.is_none() {
            let args = p.create(
                &r,
                &ctx,
                read_only,
                s.transport == Transport::Pipe,
                host.as_deref(),
            )?;
            let backend = self
                .client
                .command(&args.iter().map(String::as_str).collect::<Vec<_>>())
                .await?;
            if !hex_id(backend.trim(), 64) {
                return Err(err("CONTAINER_ID_INVALID"));
            }
            r["backendId"] = backend.trim().into();
            inspected = self.client.inspect(&r).await?;
        }
        check(&input.signal)?;
        let inspected = inspected
            .filter(|v| v["State"]["Running"] == false)
            .ok_or_else(|| err("CONTAINER_NOT_READY"))?;
        r["backendId"] = inspected["Id"].clone();
        p.boundary(&inspected, &ctx, read_only, host.as_deref())?;
        self.client.verify().await?;
        check(&input.signal)?;
        self.reservations.lock().insert(
            text(&r["executionId"]).into(),
            (r["generation"].as_u64().unwrap_or(1), slot),
        );
        Ok(PreparedExecution {
            reference: r,
            launch: input.launch,
        })
    }
    async fn start_guest(
        &self,
        r: &Value,
        transport: Transport,
        replay: usize,
    ) -> Result<RuntimeHandle> {
        let id = text(&r["backendId"]);
        if !hex_id(id, 64) {
            return Err(err("CONTAINER_ID_INVALID"));
        }
        let spec = ProviderLaunchSpec {
            executable: "docker".into(),
            args: [
                "--context",
                "orbstack",
                "start",
                "--attach",
                "--interactive",
                id,
            ]
            .map(str::to_owned)
            .into(),
            cwd: text(&r["workspaceId"]).into(),
            env: client::environment(),
            transport,
            ..Default::default()
        };
        let attached = self.attach.create(&spec, replay).await?;
        let ctx = self
            .contexts
            .get(r)
            .await?
            .ok_or_else(|| err("CONTAINER_CONTEXT_MISMATCH"))?;
        let path = Path::new(text(&ctx["hostCredentials"])).join("launch.json");
        if blocking(move || read(&path)).await?["networkRestricted"] == true {
            activate_worker_network(&self.client, &self.profile.image, r, &ctx).await?;
        }
        Ok(guest::Guest::attach(self.clone(), r.clone(), attached))
    }
    fn manifest(&self, r: &Value) -> Result<PathBuf> {
        journal::validate_ref(r)?;
        Ok(self.evidence.join(format!(
            "{}-{}.json",
            text(&r["executionId"]),
            r["generation"]
        )))
    }
}
fn state(r: Value, result: Option<Value>) -> Value {
    match result {
        None => json!({"ref":r,"state":"absent"}),
        Some(v) => {
            json!({"ref":r,"state":if v["State"]["Running"]==true{"running"}else{"stopped"},"guestExitCode":v["State"]["ExitCode"],"oomKilled":v["State"]["OOMKilled"]})
        }
    }
}
impl WorkerExecutionPort for OrbStackExecutor {
    fn prepare(&self, input: ExecutionLaunchInput) -> Task<'_, PreparedExecution> {
        Box::pin(self.prepare_guest(input))
    }
    fn start(&self, p: PreparedExecution, replay: usize) -> Task<'_, RuntimeHandle> {
        Box::pin(async move {
            let result = self
                .start_guest(&p.reference, p.launch.transport, replay)
                .await;
            if result.is_err() && self.stop(p.reference, true).await.is_err() {
                self.health.failure()
            }
            result
        })
    }
    fn inspect(&self, r: Value) -> Task<'_, Value> {
        Box::pin(async move {
            Ok(match self.client.inspect(&r).await {
                Ok(v) => state(r, v),
                Err(_) => json!({"ref":r,"state":"unreachable"}),
            })
        })
    }
    fn stop(&self, r: Value, force: bool) -> Task<'_, Value> {
        Box::pin(async move {
            let v = self.client.stop(&r, force).await?;
            self.release(&r);
            Ok(state(r, v))
        })
    }
    fn collect(&self, r: Value) -> Task<'_, CollectedExecution> {
        Box::pin(async move {
            let path = self.manifest(&r)?;
            let status = self.inspect(r.clone()).await?;
            let absent = status["state"] == "absent";
            if !absent && status["state"] != "stopped" {
                return Err(err("CONTAINER_COLLECTION_REQUIRES_STOP"));
            }
            let ctx = self.contexts.get(&r).await?;
            let available = ctx.is_some();
            if !absent && !available {
                return Err(err("CONTAINER_CONTEXT_MISMATCH"));
            }
            // Never capture the source path from a failed preparation.
            let (files, provider) = blocking(move || {
                let Some(ctx) = ctx else {
                    return Ok((vec![], vec![]));
                };
                Ok((
                    workspace::workspace_manifest(
                        Path::new(text(&ctx["workspace"]["hostPath"])),
                        512 << 20,
                        false,
                    )?,
                    workspace::workspace_manifest(
                        Path::new(text(&ctx["hostState"])),
                        512 << 20,
                        true,
                    )?,
                ))
            })
            .await?;
            let logs = if absent {
                None
            } else {
                Some(
                    self.client
                        .command(&[
                            "logs",
                            "--timestamps",
                            r["backendId"].as_str().unwrap_or(&container_name(&r)?),
                        ])
                        .await?,
                )
            };
            blocking(move || {
                let mut payload = json!({"ref":r,"state":status});
                payload["files"] = Value::Array(files);
                payload["providerFiles"] = Value::Array(provider);
                payload["logs"] = logs.into();
                payload["contextAvailable"] = available.into();
                let hash = workspace::content_hash(encode(&payload)?);
                let mut body = json!({});
                body["payload"] = payload;
                body["sha256"] = hash.into();
                mkdir(path.parent().ok_or_else(|| err("INVALID_REQUEST"))?)?;
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path)?;
                f.write_all(encode(&body)?.as_bytes())?;
                files::sync_and_close(f).map_err(store_err)?;
                Ok(CollectedExecution {
                    manifest_ref: path.to_string_lossy().into_owned(),
                    complete: true,
                })
            })
            .await
        })
    }
    fn destroy(&self, r: Value) -> Task<'_> {
        Box::pin(async move {
            let path = self.manifest(&r)?;
            let expected = r.clone();
            blocking(move || {
                let manifest = read(&path)?;
                let payload = &manifest["payload"];
                if manifest["sha256"] != workspace::content_hash(encode(payload)?)
                    || encode(&payload["ref"])? != encode(&expected)?
                {
                    return Err(err("CONTAINER_COLLECTION_UNVERIFIED"));
                }
                Ok(())
            })
            .await?;
            if let Some(v) = self.client.inspect(&r).await? {
                if v["State"]["Running"] == true {
                    return Err(err("CONTAINER_STILL_RUNNING"));
                }
                self.client.command(&["rm", text(&v["Id"])]).await?;
            }
            self.contexts.release(&r).await
        })
    }
}
