use super::super::contract::{ComposerObservation, ProviderTerminalActivity as Activity};
use tokio::time::Instant;

#[derive(Clone, Debug, Default)]
pub struct DeliveryGate {
    pub active: bool,
    pub modal: bool,
    pub occupied: bool,
    pub launch: bool,
    pub rendered: bool,
    pub commit_poisoned: Option<bool>,
    pub retiring: bool,
    pub retirement_failed: bool,
    pub deferred: u64,
    pub captured: u64,
    pub native_refused: bool,
    pub native_available: bool,
    pub activity: Activity,
    pub observed_working: bool,
    pub starting: bool,
}
impl DeliveryGate {
    pub fn hold(&self) -> Option<&'static str> {
        let checks = [
            (!self.active, "worker-terminal"),
            (self.modal, "provider-modal"),
            (self.occupied, "composer-occupied"),
            (
                self.commit_poisoned == Some(true),
                "completion-commit-failed",
            ),
            (self.retirement_failed, "input-retirement-failed"),
            (self.commit_poisoned.is_some(), "completion-commit-pending"),
            (self.retiring, "input-retirement-pending"),
            (self.launch, "launch-pending"),
            (self.rendered, "input-consumption-pending"),
            (self.deferred > self.captured, "completion-evidence-pending"),
            (self.native_refused, "native-evidence-unavailable"),
            (
                self.activity == Activity::Working || self.observed_working,
                "provider-busy",
            ),
            (
                self.native_available && self.activity == Activity::Unknown,
                "native-evidence-unavailable",
            ),
            (self.starting, "provider-starting"),
        ];
        checks
            .into_iter()
            .find_map(|(held, reason)| held.then_some(reason))
    }
}
pub fn delivery_hold_failed(hold: &str) -> bool {
    matches!(hold, "completion-commit-failed" | "input-retirement-failed")
}
pub fn delivery_detail(hold: &str) -> &'static str {
    match hold {
        "human-controller" => "A human controller currently owns this thread",
        "provider-modal" => {
            "The worker is blocked at a provider prompt; the instruction is held until it clears"
        }
        "composer-occupied" => {
            "The worker's composer already holds unsent text; the instruction is held until it clears"
        }
        "provider-starting" => {
            "Provider input readiness is unconfirmed; the instruction remains queued until a recognized empty composer appears. Inspect the provider if startup does not finish"
        }
        "provider-busy" => {
            "The worker is mid-turn; the instruction is held until that turn finishes so it is answered by its own turn"
        }
        "launch-pending" => {
            "Waiting for the native launch receipt; native reconciliation retries automatically. Inspect the bound transcript if it never arrives"
        }
        "input-consumption-pending" => {
            "Prior input was rendered but consumption is unconfirmed; submission verification and native reconciliation own recovery. Do not resend its text"
        }
        "completion-commit-pending" => {
            "Waiting for the durable completion commit to settle; its settlement triggers retry"
        }
        "completion-commit-failed" => {
            "Delivery failed: completion journal ownership is uncertain. Preserve the journal and reconcile its receipts before resuming this worker; no new input was written"
        }
        "input-retirement-pending" => {
            "Waiting for prior generation input targets to retire; retirement settlement triggers retry"
        }
        "input-retirement-failed" => {
            "Delivery failed: prior generation input retirement failed. Inspect and reconcile the retained instruction targets before resuming; no new input was written"
        }
        "completion-evidence-pending" => {
            "Waiting for exact reserved completion evidence; native reconciliation and capture settlement retry automatically. Inspect the bound transcript if evidence remains missing"
        }
        "native-evidence-unavailable" => {
            "Native activity cannot be established; native reconciliation retries automatically. Inspect transcript availability, binding and completion boundaries if this persists"
        }
        "admission-in-progress" => {
            "Another input admission owns the worker; its release triggers retry"
        }
        "completion-restore-pending" => {
            "Completion ledger restoration is unavailable; native reconciliation retries. Inspect the completion ledger if this persists"
        }
        "completion-reconcile-pending" => {
            "Completion reconciliation has not settled; native reconciliation retries without terminal output"
        }
        "observation-changed" => {
            "Input or terminal activity changed during admission; retry requires the current generation's safe boundary"
        }
        "worker-terminal" => "The worker is terminal and cannot consume this instruction",
        _ => "Unknown delivery hold",
    }
}

pub struct WorkerInputReadiness {
    observed: bool,
    pub observed_cursor_work: bool,
    pub started_at: Instant,
    pub starting: bool,
}
impl Default for WorkerInputReadiness {
    fn default() -> Self {
        Self {
            observed: false,
            observed_cursor_work: false,
            started_at: Instant::now(),
            starting: false,
        }
    }
}
impl WorkerInputReadiness {
    pub fn pending(&self) -> bool {
        !self.observed || self.starting
    }
    pub fn reset(&mut self) {
        *self = Self {
            starting: true,
            ..Default::default()
        }
    }
    pub fn finish_initialization(&mut self, prompt_in_flight: bool) {
        self.starting = !prompt_in_flight
    }
    pub fn stalled_for_seconds(&self, window: u64) -> Option<u64> {
        let elapsed = self.started_at.elapsed().as_secs();
        (self.pending() && elapsed >= window).then_some(elapsed)
    }
    pub fn observe(&mut self, provider: &str, activity: Activity, composer: &ComposerObservation) {
        if provider == "cursor" && activity == Activity::Working {
            self.observed_cursor_work = true
        }
        if composer.input_ready == Some(true)
            && activity != Activity::Working
            && !composer.modal_open
            && !composer.occupied
        {
            self.observed = true;
            self.starting = false
        }
    }
}
