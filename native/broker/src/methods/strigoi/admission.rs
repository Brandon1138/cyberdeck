use super::*;
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;

// Use exactly the three coordinates of the TypeScript admission key.
// Never depend on object insertion order for an in-process barrier.
type Key = (String, u64, u64);
fn key(who: &Value) -> Key {
    (
        text(&who["sessionId"]).to_owned(),
        who["incarnation"].as_u64().unwrap_or_default(),
        who["generation"].as_u64().unwrap_or_default(),
    )
}
#[derive(Default)]
struct Gates {
    active: HashMap<Key, usize>,
    closed: HashSet<Key>,
}
/// Permits span unowned artifact I/O, but a drain never holds binding authority.
#[derive(Default)]
pub(in crate::methods) struct Admission {
    gates: Mutex<Gates>,
    drained: Condvar,
}
pub(in crate::methods) struct Permit<'a> {
    owner: &'a Admission,
    key: Key,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut gates = self.owner.gates.lock();
        if let Some(n) = gates.active.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                gates.active.remove(&self.key);
                self.owner.drained.notify_all();
            }
        }
    }
}
impl Admission {
    pub(super) fn reopen(&self, who: &Value) {
        self.gates.lock().closed.remove(&key(who));
    }
    /// Maintenance is operator-driven. Refuse rather than waiting on a
    /// mutation while holding the final binding authority.
    pub(super) fn try_freeze(&self, who: &Value) -> bool {
        let key = key(who);
        let mut gates = self.gates.lock();
        if gates.closed.contains(&key) || gates.active.contains_key(&key) {
            return false;
        }
        gates.closed.insert(key);
        true
    }
    pub(super) fn drain(&self, who: &Value) -> bool {
        let key = key(who);
        let mut gates = self.gates.lock();
        gates.closed.insert(key.clone());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while gates.active.contains_key(&key) {
            if self.drained.wait_until(&mut gates, until).timed_out() {
                return false;
            }
        }
        true
    }
    pub(in crate::methods) fn acquire(&self, state: &Value, who: &Value) -> Result<Permit<'_>> {
        let key = key(who);
        let mut gates = self.gates.lock();
        if gates.closed.contains(&key) {
            return Err(code("STRIGOI_FROZEN"));
        }
        if state["desired"] != "enabled" {
            return Err(code("STRIGOI_SUSPENDED"));
        }
        if state["hold"]["code"] == "continuity-evidence-unavailable" {
            return Err(code("STRIGOI_EVIDENCE_UNAVAILABLE"));
        }
        if matches!(
            text(&state["transition"]["phase"]),
            "sealed" | "retiring" | "launching" | "committed" | "adopting" | "reconciling"
        ) {
            return Err(code("STRIGOI_RECOVERING"));
        }
        *gates.active.entry(key.clone()).or_default() += 1;
        Ok(Permit { owner: self, key })
    }
    pub(in crate::methods) fn freeze(&self, who: &Value) {
        let key = key(who);
        let mut gates = self.gates.lock();
        gates.closed.insert(key.clone());
        while gates.active.contains_key(&key) {
            self.drained.wait(&mut gates)
        }
    }
}

#[test]
fn freeze_blocks_new_permits_then_drains_only_the_matching_generation() {
    let a = Admission::default();
    let state = json!({"desired":"enabled"});
    let current = json!({"sessionId":"a","incarnation":1,"generation":2});
    let reordered = json!({"generation":2,"incarnation":1,"sessionId":"a"});
    let other = json!({"sessionId":"a","incarnation":1,"generation":3});
    let first = a.acquire(&state, &current).unwrap();
    let second = a.acquire(&state, &current).unwrap();
    let _next = a.acquire(&state, &other).unwrap();
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| a.freeze(&reordered));
        let start = std::time::Instant::now();
        while !a.gates.lock().closed.contains(&key(&current)) {
            assert!(start.elapsed().as_secs() < 5);
            std::thread::yield_now();
        }
        assert_eq!(
            a.acquire(&state, &current).err().unwrap().code,
            "STRIGOI_FROZEN"
        );
        drop(first);
        assert!(!handle.is_finished());
        drop(second);
        handle.join().unwrap();
        assert!(a.acquire(&state, &other).is_ok());
    });
}
