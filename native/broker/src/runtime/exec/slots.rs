use super::*;
use tokio::sync::oneshot;
#[derive(Default)]
struct Queue {
    held: IndexMap<String, u64>,
    pending: IndexMap<String, (u64, oneshot::Sender<()>)>,
    next: u64,
}
pub struct ExecutionSlotScheduler {
    capacity: usize,
    queue: Mutex<Queue>,
    health: LiveHealth,
}
/// Ticket identity prevents a delayed release from touching a new generation.
pub struct Reservation {
    owner: Arc<ExecutionSlotScheduler>,
    id: String,
    ticket: u64,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut q = self.owner.queue.lock();
        if q.held.get(&self.id) == Some(&self.ticket) {
            q.held.shift_remove(&self.id);
        } else if q.pending.get(&self.id).is_some_and(|p| p.0 == self.ticket) {
            q.pending.shift_remove(&self.id);
        } else {
            return;
        }
        self.owner.drain(&mut q)
    }
}
impl ExecutionSlotScheduler {
    pub fn new(capacity: usize, health: LiveHealth) -> Result<Arc<Self>> {
        if capacity == 0 {
            return Err(err("EXECUTION_CAPACITY_INVALID"));
        }
        Ok(Arc::new(Self {
            capacity,
            queue: Mutex::default(),
            health,
        }))
    }
    pub async fn reserve(
        self: &Arc<Self>,
        id: &str,
        signal: &CancellationToken,
    ) -> Result<Reservation> {
        check(signal)?;
        let (tx, rx) = oneshot::channel();
        let ticket = {
            let mut q = self.queue.lock();
            if q.held.contains_key(id) || q.pending.contains_key(id) {
                return Err(err("EXECUTION_SLOT_ALREADY_RESERVED"));
            }
            q.next += 1;
            let ticket = q.next;
            q.pending.insert(id.into(), (ticket, tx));
            self.drain(&mut q);
            ticket
        };
        let guard = Reservation {
            owner: self.clone(),
            id: id.into(),
            ticket,
        };
        tokio::select! {biased;
            _=signal.cancelled()=>Err(err("EXECUTION_QUEUE_CANCELLED")),
            result=rx=>result.map(|_|guard).map_err(|_|err("EXECUTION_QUEUE_CANCELLED"))
        }
    }
    pub fn cancel(&self, id: &str) {
        let mut q = self.queue.lock();
        if q.pending.shift_remove(id).is_some() {
            self.health.changed()
        }
    }
    pub fn recover(&self, ids: &[String]) -> Result<()> {
        let mut q = self.queue.lock();
        if !q.held.is_empty() || !q.pending.is_empty() {
            return Err(err("EXECUTION_SCHEDULER_ALREADY_ACTIVE"));
        }
        for id in ids {
            q.held.insert(id.clone(), 0);
        }
        self.health.changed();
        Ok(())
    }
    pub fn release(&self, id: &str) {
        let mut q = self.queue.lock();
        if q.held.shift_remove(id).is_some() {
            self.drain(&mut q)
        }
    }
    fn drain(&self, q: &mut Queue) {
        while q.held.len() < self.capacity {
            let Some((id, (ticket, tx))) = q.pending.shift_remove_index(0) else {
                break;
            };
            if tx.send(()).is_ok() {
                q.held.insert(id, ticket);
            }
        }
        self.health.changed()
    }
    pub fn snapshot(&self) -> Value {
        let q = self.queue.lock();
        json!({"running":q.held.keys().collect::<Vec<_>>(),"queued":q.pending.keys().collect::<Vec<_>>(),"capacity":self.capacity})
    }
}
