use super::*;
use crate::runtime::process::resident::{Action, Manifest};

impl SessionCore {
    pub(crate) fn resident_root(&self) -> &Path {
        self.root()
    }
    pub(crate) fn handoff_path(&self) -> PathBuf {
        self.root().join("strigoi-maintenance.json")
    }
    pub(crate) fn clear_handoff(&self) -> Result<()> {
        match std::fs::remove_file(self.handoff_path()) {
            Ok(()) => std::fs::File::open(self.root())?.sync_all()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
    pub(crate) fn seal_shutdown(&self) {
        self.closing.store(true, Ordering::Release);
    }
    pub(crate) fn recover_resident(&self) -> Option<String> {
        // Discovery only fences recovery. A file can never establish ownership.
        if [Manifest::path(self.root()),self.handoff_path()].iter().all(|p|matches!(std::fs::symlink_metadata(p), Err(e) if e.kind()==std::io::ErrorKind::NotFound))
        {
            return None;
        }
        let state = self.writers.evidence.read().ok()?;
        let id = state["activeBinding"]["sessionId"].as_str()?.to_owned();
        *self.maintenance.lock() = Some(id.clone());
        Some(id)
    }
    pub(crate) fn check_maintenance(&self) -> Result<()> {
        if self.maintenance.lock().is_some() {
            return Err(Error::new(
                "STRIGOI_MAINTENANCE",
                "Broker maintenance is in progress",
            ));
        }
        Ok(())
    }
    pub(crate) fn maintenance_guard(&self) -> Result<tokio::sync::RwLockWriteGuard<'_, ()>> {
        let guard = self
            .operations
            .try_write()
            .map_err(|_| internal("Session operation in progress"))?;
        if self.closing.load(Ordering::Acquire) {
            return Err(internal("Broker is closing"));
        }
        Ok(guard)
    }
    pub(crate) fn safe_blast_radius(&self, id: &str) -> bool {
        self.registry().list().iter().all(|r| {
            r["id"] == id
                || (!r["exitCode"].is_null()
                    && !matches!(
                        text(&r["executionState"]),
                        "active" | "starting" | "errored"
                    )
                    && self
                        .registry()
                        .session(text(&r["id"]))
                        .is_ok_and(|session| {
                            let s = session.lock();
                            !s.terminal_finalizing && !s.resuming
                        }))
        })
    }

    pub(crate) fn reconnect(&self, id: &str, handle: RuntimeHandle) -> Result<()> {
        let session = self.registry().session(id)?;
        {
            let r = session.lock();
            if r.handle.is_some()
                || !r.active()
                || r.stop_requested
                || r.deleting
                || r.resuming
                || r.record["pid"] != handle.pid()
                || !r.record["exitCode"].is_null()
            {
                return Err(internal("Resident ownership changed"));
            }
        }
        self.reset_engine(id);
        self.registry().adopt(id, handle)?;
        self.begin_turns(&session, false);
        self.registry().update(id);
        Ok(())
    }

    // Operator suspension is durable before reaching this point. It also
    // applies to an ownerless PTY. Never infer a signal target from the PID.
    pub(crate) fn stop_detached(&self, state: &Value) -> Result<()> {
        let id = text(&state["activeBinding"]["sessionId"]);
        if self.maintenance.lock().as_deref() != Some(id) {
            return Ok(());
        }
        let session = self.registry().session(id)?;
        let manifest = Manifest::load(self.root(), &self.resident_socket)?;
        if manifest.identity.session.to_string() != id
            || state["activeGeneration"] != manifest.identity.generation
            || state["incarnation"] != manifest.identity.incarnation
            || session.lock().record["pid"] != manifest.provider
        {
            return Err(internal("Resident identity changed"));
        }
        manifest.probe(Action::Stop, None)?;
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while Manifest::path(self.root()).try_exists()? {
            if std::time::Instant::now() >= until {
                return Err(internal("Resident retirement unverified"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        {
            let mut r = session.lock();
            if r.handle.is_some() {
                return Ok(());
            }
            // Lost final exit code. The ordinary retirement proof still has
            // to verify group absence before any subsequent renewal.
            Sessions::recover_retained(&mut r.record, &now());
        }
        complete(self.registry().persist(&session))?;
        self.clear_handoff()?;
        *self.maintenance.lock() = None;
        self.registry().update(id);
        Ok(())
    }
}
