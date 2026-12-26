//! Explicit in-process fixture for hosts where bind(2) is unavailable.
//! Replaces only listener discovery and helper exec. The PTY, authenticated
//! stream protocol, leases, replay and registry recovery use production code.
use super::*;
use std::{collections::HashMap, sync::LazyLock};
type Fixture = Option<Arc<server::Supervisor>>;
static FIXTURES: LazyLock<Mutex<HashMap<PathBuf, Fixture>>> = LazyLock::new(Default::default);

pub(crate) struct Guard(PathBuf);
pub(crate) fn enable(root: &Path) -> Guard {
    let path = root.canonicalize().unwrap();
    assert!(FIXTURES.lock().insert(path.clone(), None).is_none());
    Guard(path)
}
impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(Some(s)) = FIXTURES.lock().remove(&self.0) {
            s.kill_fixture();
        }
    }
}
pub(super) fn enabled(root: &Path) -> bool {
    FIXTURES.lock().contains_key(root)
}
pub(super) fn start(init: Bootstrap, spec: &ProviderLaunchSpec) -> Result<RuntimeHandle> {
    let root = init.domain.root.clone();
    let mut fixtures = FIXTURES.lock();
    let entry = fixtures.get_mut(&root).ok_or_else(held)?;
    if entry.is_some() {
        return Err(held());
    }
    let process = pty::spawn(spec, init.replay)?;
    let manifest = Manifest {
        domain: init.domain,
        identity: init.identity,
        endpoint: root.join("paired"),
        token: Uuid::new_v4(),
        witness: Uuid::new_v4(),
        supervisor: std::process::id(),
        provider: process.pid(),
    };
    crate::store::files::write_atomic_private_file(
        &Manifest::path(&root),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let supervisor =
        server::Supervisor::new(manifest.clone(), process.clone(), std::process::id(), None);
    *entry = Some(supervisor);
    drop(fixtures);
    tokio::spawn(async move {
        while process.stream.lock().exit.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if let Some(entry) = FIXTURES.lock().get_mut(&root) {
            let _ = fs::remove_file(Manifest::path(&root));
            *entry = None;
        }
    });
    manifest.attach(Action::Launch, None, init.replay)
}
pub(super) fn connect(m: &Manifest) -> io::Result<UnixStream> {
    let s = FIXTURES
        .lock()
        .get(&m.domain.root)
        .cloned()
        .flatten()
        .ok_or_else(invalid)?;
    let (a, b) = UnixStream::pair()?;
    b.set_nonblocking(true)?;
    let socket = tokio::net::UnixStream::from_std(b)?;
    tokio::spawn(async move {
        let _ = server::serve(s, socket).await;
    });
    Ok(a)
}
