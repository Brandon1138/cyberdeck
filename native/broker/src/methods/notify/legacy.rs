//! Coalesced notices for controllers without an explicit attention epoch.
use super::*;

const HOUR: i64 = 3_600_000;

#[derive(Default)]
pub(super) struct Window {
    attempts: Vec<i64>,
    zero_start: Option<i64>,
}
impl Window {
    fn limited_since(&mut self, maximum: usize, now: i64) -> Option<i64> {
        self.attempts.retain(|t| *t > now - HOUR);
        if maximum == 0 {
            if self.zero_start.is_none_or(|t| t <= now - HOUR) {
                self.zero_start = Some(now)
            }
            self.zero_start
        } else {
            self.attempts
                .len()
                .checked_sub(maximum)
                .map(|i| self.attempts[i])
        }
    }
}

fn delivered(r: &Value) -> bool {
    r["status"] == "rendered" || instructions::reached(text(&r["status"]))
}
fn legacy(r: &Value, cid: &str) -> bool {
    r["brokerOwned"] == true
        && r["submissionKind"] == "wake"
        && r["wake"]["controllerId"] == cid
        && r["wake"].get("attentionEpoch").is_none()
}
fn pending(r: &Value) -> bool {
    matches!(text(&r["status"]), "accepted" | "queued")
}
pub(super) fn eligible(inbox: &Inbox, cid: &str) -> bool {
    if inbox.policy(cid)["wake"] == "off" {
        return false;
    }
    let mut after = num(&inbox.notice_state(cid)["lastNoticedCursor"]);
    loop {
        let page = inbox.list_pending(cid, after, 50, None, None);
        if page.iter().any(|r| r["wakeEligible"] == true) {
            return true;
        }
        if page.len() < 50 {
            return false;
        }
        after = num(&page[49]["cursor"]);
    }
}

impl Feed {
    pub(super) fn withdraw_legacy(&self, cid: &str, actor: &str) -> Result<()> {
        let mut store = InstructionStore::new(self.root());
        if let Some(row) = self
            .mailbox(actor)?
            .into_iter()
            .find(|r| legacy(r, cid) && pending(r))
        {
            self.withdraw_wake(&mut store, row)?;
        }
        Ok(())
    }
    fn finish_wake(&self, inbox: &mut Inbox, cid: &str, r: &Value) -> Result<()> {
        let last = num(&inbox.notice_state(cid)["lastNoticedCursor"]);
        inbox
            .deliver(
                self.clock(),
                cid,
                rows(&r["wake"]["notificationIds"]),
                "wake",
            )
            .map_err(store_error)?;
        inbox
            .notice(self.clock(), cid, num(&r["wake"]["cursor"]).max(last))
            .map_err(store_error)?;
        self.rewrite(inbox, cid)
    }
    fn working(&self, actor: &str) -> Result<bool> {
        let sources = self.sources();
        Ok(self.observed_truth(sources.model.feed_session(actor)?)?["state"] == "working")
    }
    pub(super) fn recover_wake(&self, inbox: &mut Inbox, cid: &str, actor: &str) -> Result<bool> {
        let mut store = InstructionStore::new(self.root());
        let last = num(&inbox.notice_state(cid)["lastNoticedCursor"]);
        let Some(mut r) = self.mailbox(actor)?.into_iter().find(|r| {
            legacy(r, cid) && (pending(r) || delivered(r) && num(&r["wake"]["cursor"]) > last)
        }) else {
            return Ok(false);
        };
        if records::get(self.root(), cid)
            .map_err(store_error)?
            .is_some()
        {
            self.withdraw_wake(&mut store, r)?;
            return Ok(false);
        }
        if pending(&r) {
            if inbox.pending_count(cid) == 0 || self.working(actor)? {
                self.withdraw_wake(&mut store, r)?;
                return Ok(false);
            }
            self.flush_instructions(actor)?;
            let Some(fresh) = store.get(text(&r["id"])).map_err(internal)? else {
                return Ok(false);
            };
            r = fresh;
            *inbox = self.inbox()?;
        }
        if delivered(&r) {
            self.finish_wake(inbox, cid, &r)?
        }
        Ok(pending(&r))
    }

    /// One wake timer firing. The broker queue owns all attempts, including
    /// duplicate message IDs, provider refusals and retained unknown outcomes.
    pub fn idle_wake(&self, cid: &str) -> Result<()> {
        self.serialized(|| self.wake_legacy(cid))
    }
    fn wake_legacy(&self, cid: &str) -> Result<()> {
        if records::get(self.root(), cid)
            .map_err(store_error)?
            .is_some()
        {
            return Ok(());
        }
        let mut inbox = self.inbox()?;
        let Some(owner) = self.sources().model.feed_owner(cid)? else {
            return Ok(());
        };
        let actor = text(&owner["sessionId"]);
        if self.recover_wake(&mut inbox, cid, actor)?
            || !eligible(&inbox, cid)
            || self.working(actor)?
        {
            return Ok(());
        }
        let head = inbox.head_cursor(cid);
        if notices::shown(self.root(), actor).unwrap_or_default() >= head {
            return Ok(());
        }
        let maximum = num(&inbox.policy(cid)["maxWakesPerHour"]) as usize;
        let now = millis(&json!(self.now()));
        let start = self
            .windows
            .lock()
            .entry(cid.to_owned())
            .or_default()
            .limited_since(maximum, now);
        if let Some(start) = start {
            if maximum > 0 {
                self.set_deadline(cid, Some(start + HOUR));
            }
            let summary = format!(
                "wake ceiling of {maximum} per hour reached; wakes suppressed until {}",
                Agents::feed_time(start + HOUR)
            );
            let key = format!("wake-budget:{cid}:{}", Agents::feed_time(start));
            let out = inbox
                .append(
                    self.clock(),
                    json!({"controllerId":cid,"sessionId":actor,"kind":"budget",
                "severity":"warning","summary":summary,"wakeEligible":false,"dedupeKey":key}),
                    Dedupe::Once,
                )
                .map_err(store_error)?;
            if out["outcome"] != "duplicate" {
                self.changed(&inbox, cid);
            }
            return Ok(());
        }
        let Some((notice, ids)) = self.snapshot(&inbox, cid) else {
            return Ok(());
        };
        let message = format!("[cyberdeck notice] {}", text(&notice["text"]));
        let key = schedule::stable_id(&format!("notice:{cid}:{head}"));
        let row = self.enqueue_broker(&json!({"actorSessionId":actor,"targetSessionId":actor,"message":message,
            "messageId":key,"submissionKind":"wake","wake":{"controllerId":cid,"cursor":head,"notificationIds":ids}}))?;
        self.windows
            .lock()
            .entry(cid.to_owned())
            .or_default()
            .attempts
            .push(millis(&json!(self.now())));
        inbox = self.inbox()?;
        if delivered(&row) {
            self.finish_wake(&mut inbox, cid, &row)?;
        } else if pending(&row) {
            self.recover_wake(&mut inbox, cid, actor)?;
        }
        Ok(())
    }
}
