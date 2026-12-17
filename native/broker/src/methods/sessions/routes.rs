use super::*;
pub(super) fn install(
    registry: &mut MethodRegistry,
    stores: Arc<Shared>,
    initial: OnceCell<Arc<Sessions>>,
    writers: Option<Arc<Writers>>,
    include: fn(&str) -> bool,
) {
    let shared = Arc::new(initial);
    // One Clients per registry (p2fix-jobs); orchestrator writes reach it
    // through Shared::fleet_invalidate (p2fix-orch).
    let clients = registry.fleet_clients.clone();
    if writers.is_some() {
        let subscribers = clients.clone();
        let _ = stores
            .fleet_invalidate
            .set(Box::new(move || subscribers.invalidate()));
    }

    let additional = if writers.is_some() {
        WRITE_METHODS
    } else {
        &[]
    };
    for &method in METHODS.iter().chain(additional).filter(|m| include(m)) {
        let writers = writers.clone();
        let shared = shared.clone();
        let clients = clients.clone();
        let stores = stores.clone();
        registry.register(
            method,
            move |connection: Connection, params: Box<serde_json::value::RawValue>| {
                let writers = writers.clone();
                let shared = shared.clone();
                let clients = clients.clone();
                let stores = stores.clone();
                async move {
                    let sessions = shared
                        .get_or_try_init(|| {
                            blocking(move || {
                                Sessions::from_shared(stores)
                                    .map(Arc::new)
                                    .map_err(store_error)
                            })
                        })
                        .await?;
                    if writers.is_some() {
                        sessions.enable_writes();
                    }
                    if method == "session.delete"
                        && let Some(core) = writers.as_ref().and_then(|w| w.live())
                    {
                        let id = blocking(move || {
                            Ok(write::text(
                                &super::write_params::parse(method, params.as_ref())?["sessionId"],
                            )
                            .to_owned())
                        })
                        .await?;
                        let outcome = tokio::spawn(async move { core.delete(id).await })
                            .await
                            .map_err(|_| RpcError::new("INTERNAL_ERROR", "Request failed"))?;
                        if outcome.is_ok() {
                            clients.invalidate()
                        }
                        return outcome;
                    }
                    let model = if matches!(
                        method,
                        "fleet.snapshot" | "fleet.subscribe" | "fleet.unsubscribe"
                    ) || method.starts_with("local.worker.v1.")
                    {
                        clients.model(sessions.clone(), connection, writers)
                    } else {
                        Model {
                            writers,
                            ..Model::new(sessions.clone())
                        }
                    };
                    // Node projects these replies synchronously. Keep only a
                    // snapshot handle queued, then materialize in the same poll
                    // as encoding, before write_all can suspend. I/O, locks and
                    // validation stay on the blocking worker.
                    match method {
                        // Node answers this from memory on its only thread. A
                        // blocking-pool round trip (plus a record clone the
                        // reply never uses) cost Rust its p99/p999 here. Only
                        // a large replay still encodes off the reactor.
                        "session.snapshot" if params.get().len() <= 512 => {
                            if let Some(core) = model.writers.as_ref().and_then(|w| w.live()) {
                                let p = Schema::Snapshot.parse(params.as_ref())?;
                                let replay = core.registry().snapshot(&p.id).map_err(core::rpc)?;
                                use base64::{Engine, engine::general_purpose::STANDARD};
                                let data = if replay.len() <= 64 * 1024 {
                                    STANDARD.encode(&replay)
                                } else {
                                    tokio::task::spawn_blocking(move || STANDARD.encode(&replay))
                                        .await
                                        .map_err(|_| {
                                            RpcError::new("INTERNAL_ERROR", "Request failed")
                                        })?
                                };
                                return Ok(serde_json::json!({"data":data}));
                            }
                        }
                        "session.list" | "thread.list" => {
                            let snapshot = blocking(move || {
                                model.sessions.list_snapshot().map_err(store_error)
                            })
                            .await?;
                            return Ok(snapshot.into_value());
                        }
                        "fleet.snapshot" => {
                            let render = blocking(move || fleet_reply(&model, &params)).await?;
                            return Ok(render());
                        }
                        "local.worker.v1.snapshot" => {
                            let render = blocking(move || local_reply(&model, &params)).await?;
                            return Ok(render());
                        }
                        _ => {}
                    }
                    // A cancelled connection may abandon this blocking task.
                    // Keep the result guarded until the join actually succeeds.
                    blocking(move || {
                        clients
                            .dispatch(method, || handle(&model, method, params.as_ref()))
                            .map(crate::jsjson::Document)
                    })
                    .await
                    .map(crate::jsjson::Document::into_value)
                }
            },
        );
    }
    // Preference reads are a pure fold of one broker-written journal. Answer an
    // unchanged reply on the reactor instead of a blocking-pool round trip,
    // which is where these sub-millisecond calls picked up their tail.
    let preferences = stores.ctx.state_dir.join("ui/fleet-preferences.jsonl");
    for method in [
        "fleet.preferences",
        "fleet.folderDispositions",
        "fleet.nvimLayout",
        "fleet.projects",
    ] {
        if include(method) {
            let path = preferences.clone();
            crate::methods::health::cache_read(registry, method, move || {
                crate::store::lines::stamp(&path)
            });
        }
    }
    for method in [
        "execution.health",
        "telemetry.health",
        "session.launchRecord",
        "thread.list",
        "session.list",
    ] {
        if include(method) {
            let stores = stores.clone();
            let live = matches!(method, "session.list" | "thread.list")
                .then(|| writers.as_ref()?.live())
                .flatten();
            crate::methods::health::cache_read(registry, method, move || {
                // Both counters only increase. Invalidate list aliases on
                // live output without forcing catalog or ledger rehydration.
                let cursor = live.as_ref().map_or(0, |core| core.cursor());
                Some([
                    stores.generation(Cache::Config).wrapping_add(cursor),
                    stores.generation(Cache::Catalog),
                ])
            });
        }
    }
}
