use super::super::{contract::*, timestamp};
use super::{Instruction, InstructionAdmission, normalized_head};
use bytes::Bytes;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstructionTurnTarget {
    pub instruction_id: String,
    pub expected_turn: u64,
    pub rendered_at: String,
}
impl InstructionTurnTarget {
    fn from_ledger(value: &Value) -> Option<Self> {
        Some(Self {
            instruction_id: value["instructionId"].as_str()?.into(),
            expected_turn: value["expectedTurn"].as_u64()?,
            rendered_at: value["renderedAt"].as_str()?.into(),
        })
    }
    pub fn cancellation(&self, record: &SessionRecord) -> WorkerTurnObservation {
        WorkerTurnObservation {
            session_id: record["id"].as_str().unwrap_or_default().into(),
            provider: record["provider"].as_str().unwrap_or_default().into(),
            turn_number: self.expected_turn,
            turns: vec![ObservedWorkerTurn {
                provider_turn_id: format!("broker-instruction:{}", self.instruction_id),
                provider_occurred_at: timestamp(),
                text: "Instruction target cancelled when its process generation ended".into(),
                transport: "broker-lifecycle".into(),
                data: Some(
                    json!({"outcome":"cancelled","instructionId":self.instruction_id,"instructionTargets":[self]}),
                ),
            }],
            ..Default::default()
        }
    }
}

#[derive(Clone)]
pub struct RenderedInstruction {
    pub target: InstructionTurnTarget,
    pub state: &'static str,
    pub message_head: Option<String>,
    pub message_length: usize,
    pub submit_key: Bytes,
    pub submit_presses: u8,
    pub admission: Option<Arc<dyn InstructionAdmission>>,
    pub wake: bool,
}
impl RenderedInstruction {
    pub fn restored(target: InstructionTurnTarget) -> Self {
        Self {
            target,
            state: "rendered",
            message_head: None,
            message_length: 0,
            submit_key: Bytes::from_static(b"\r"),
            submit_presses: 0,
            admission: None,
            wake: false,
        }
    }
    pub fn new(target: InstructionTurnTarget, input: &Instruction, key: Bytes, wake: bool) -> Self {
        Self {
            message_head: Some(normalized_head(&input.message)),
            message_length: crate::jsjson::utf16_len(&input.message),
            submit_key: key,
            admission: input.admission.clone(),
            wake,
            ..Self::restored(target)
        }
    }
    fn abandoned(&self) -> &'static str {
        if matches!(self.state, "submitted" | "acknowledged") {
            "cancelled"
        } else {
            "undelivered"
        }
    }
}
fn allowed(from: &str, to: &str) -> bool {
    match from {
        "accepted" => matches!(to, "queued" | "rendered" | "undelivered" | "cancelled"),
        "queued" => matches!(to, "rendered" | "undelivered" | "cancelled"),
        "rendered" => matches!(to, "submitted" | "undelivered" | "cancelled"),
        "submitted" => matches!(
            to,
            "acknowledged" | "completed" | "undelivered" | "cancelled"
        ),
        "acknowledged" => matches!(to, "completed" | "undelivered" | "cancelled"),
        _ => false,
    }
}
#[derive(Default)]
pub struct WorkerInputRetirement {
    pub rendered: Vec<RenderedInstruction>,
    targets: IndexMap<u64, InstructionTurnTarget>,
    pub retiring: bool,
    pub failed: bool,
    pub cancelled: bool,
}
impl WorkerInputRetirement {
    pub fn remember(&mut self, target: InstructionTurnTarget) {
        self.targets.insert(target.expected_turn, target);
        if self.targets.len() > 64
            && let Some(min) = self.targets.keys().min().copied()
        {
            self.targets.shift_remove(&min);
        }
    }
    pub fn snapshot(&self) -> Vec<InstructionTurnTarget> {
        self.targets.values().cloned().collect()
    }
    pub fn pending(&self, completed: u64) -> Vec<InstructionTurnTarget> {
        let mut v = self.snapshot();
        v.retain(|t| {
            t.expected_turn > completed
                || self
                    .rendered
                    .iter()
                    .any(|entry| entry.target.expected_turn == t.expected_turn)
        });
        v.sort_by_key(|t| t.expected_turn);
        v
    }
    pub fn advance(
        &mut self,
        id: &str,
        state: &'static str,
        turn: Option<u64>,
    ) -> Vec<InstructionStateUpdate> {
        let at = timestamp();
        let mut updates = vec![];
        if state == "submitted" {
            let targets = self
                .rendered
                .iter()
                .map(|e| e.target.clone())
                .collect::<Vec<_>>();
            for target in targets {
                self.remember(target)
            }
        }
        let path: &[&str] = if matches!(state, "completed" | "cancelled") {
            &["submitted", "acknowledged", state]
        } else {
            &[state]
        };
        self.rendered.retain_mut(|entry| {
            if turn.is_none_or(|t| entry.target.expected_turn == t) {
                for &step in path {
                    if allowed(entry.state, step) {
                        entry.state = step;
                        updates.push(InstructionStateUpdate {
                            session_id: id.into(),
                            instruction_id: entry.target.instruction_id.clone(),
                            state: step.into(),
                            at: at.clone(),
                            turn,
                        });
                    }
                }
            }
            !matches!(entry.state, "completed" | "undelivered" | "cancelled")
        });
        updates
    }
    pub fn settle(
        &mut self,
        id: &str,
        target: u64,
        abandoned: bool,
        outcome: Option<&'static str>,
    ) -> Vec<InstructionStateUpdate> {
        let Some(entry) = self
            .rendered
            .iter()
            .find(|e| e.target.expected_turn == target)
        else {
            return vec![];
        };
        let state = if !abandoned {
            outcome.unwrap_or_else(|| entry.abandoned())
        } else {
            entry.abandoned()
        };
        self.advance(id, state, Some(target))
    }
    pub fn stop_pending(&mut self, id: &str) -> Vec<InstructionStateUpdate> {
        let turns = self
            .rendered
            .iter()
            .map(|entry| entry.target.expected_turn)
            .collect::<Vec<_>>();
        turns
            .into_iter()
            .flat_map(|t| self.settle(id, t, true, None))
            .collect()
    }
    pub fn restore(&mut self, id: &str, ledger: &Value) -> Vec<InstructionStateUpdate> {
        let mut updates = vec![];
        for value in ledger["instructionTargets"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let Some(target) = InstructionTurnTarget::from_ledger(value) else {
                continue;
            };
            self.remember(target.clone());
            if self
                .rendered
                .iter()
                .any(|e| e.target.instruction_id == target.instruction_id)
            {
                continue;
            }
            let receipt = ledger["turns"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|v| v["data"]["turnNumber"] == target.expected_turn);
            if let Some(turn) = receipt {
                let state = if turn["data"]["outcome"] == "cancelled" {
                    "cancelled"
                } else {
                    "completed"
                };
                updates.push(InstructionStateUpdate {
                    session_id: id.into(),
                    instruction_id: target.instruction_id,
                    turn: Some(target.expected_turn),
                    state: state.into(),
                    at: timestamp(),
                })
            } else if target.expected_turn > ledger["completedTurns"].as_u64().unwrap_or_default() {
                // Deliberately missing a message head. Never retransmit recovered text.
                self.rendered.push(RenderedInstruction::restored(target))
            }
        }
        updates
    }
}
