//! The matter service's only way to reach an agent. It adds no queue: each
//! message is an ordinary broker-owned instruction, so composer safety, human
//! control and resident succession apply exactly as they do elsewhere.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::methods) struct Address {
    pub session: String,
    pub generation: u64,
    /// Follows the resident through renewals instead of naming one session.
    pub resident: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::methods) enum Phase {
    /// `movable` rows were never typed, so a renewed resident inherits them.
    Waiting {
        movable: bool,
        hold: Option<String>,
    },
    Reached,
    Undelivered,
    Cancelled,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::methods) struct Receipt {
    pub instruction: String,
    /// Where it is headed or landed, after any renewal.
    pub session: String,
    pub phase: Phase,
}

fn receipt(row: &Value) -> Receipt {
    let status = text(&row["status"]);
    Receipt {
        instruction: text(&row["id"]).to_owned(),
        session: instructions::target(row).to_owned(),
        phase: match status {
            "undelivered" => Phase::Undelivered,
            "cancelled" => Phase::Cancelled,
            _ if instructions::reached(status) => Phase::Reached,
            _ => Phase::Waiting {
                movable: matches!(status, "accepted" | "queued")
                    && row.get("deliveryAttemptAt").is_none()
                    && row["submissionAttempt"]["outcome"] != "unknown",
                hold: row["holdReason"].as_str().map(str::to_owned),
            },
        },
    }
}

impl Feed {
    /// Idempotent by message ID. Repeating it returns the original row.
    pub(in crate::methods) fn matter_send(
        &self,
        to: &Address,
        message: &str,
        body: &str,
    ) -> Result<Receipt> {
        let row = if to.resident {
            let row = self.accept_resident(body, message, || Ok(to.session.clone()))?;
            self.flush_instructions("resident:strigoi")?;
            self.instruction(text(&row["id"]))?.unwrap_or(row)
        } else {
            self.enqueue_broker(
                &json!({"actorSessionId":to.session,"targetSessionId":to.session,
                "messageId":message,"message":body}),
            )?
        };
        Ok(receipt(&row))
    }

    pub(in crate::methods) fn matter_receipt(&self, instruction: &str) -> Result<Option<Receipt>> {
        Ok(self.instruction(instruction)?.as_ref().map(receipt))
    }

    /// What the queue holds for a message ID, without sending anything.
    pub(in crate::methods) fn matter_find(&self, message: &str) -> Result<Option<Receipt>> {
        let rows = self.instruction_list(None)?;
        Ok(rows.iter().find(|r| r["messageId"] == message).map(receipt))
    }

    /// Withdraws a message that no longer applies, unless it was already typed.
    pub(in crate::methods) fn matter_cancel(&self, instruction: &str) -> Result<()> {
        self.serialized(|| match self.instruction(instruction)? {
            Some(row) => self.withdraw_wake(row),
            None => Ok(()),
        })
    }
}
