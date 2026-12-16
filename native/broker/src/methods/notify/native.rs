//! Live turns and recovered claims share the same cursor and recorder.
use super::*;
use crate::runtime::observe::{NativeActivityCursor, TurnNativeCapture};
impl Feed {
    pub(crate) fn capture_activity(&self, work: impl FnOnce(&mut TurnNativeCapture<'_>)) {
        let shared = &self.shared;
        let mut cursor = self.native_cursor.lock();
        let mut activity = shared.coordination.activity.lock();
        let Some(recorder) = activity.as_mut() else {
            return;
        };
        let mut instructions = store::InstructionStore::new(self.root());
        let mut threads = shared.transcript.lock();
        let mut history = (&mut instructions, &mut *threads);
        let mut capture = TurnNativeCapture::with_cursor(
            cursor.take().unwrap_or_else(|| {
                NativeActivityCursor::new(self.root().join("activity/native-cursors"))
            }),
            recorder,
            &mut history,
        );
        work(&mut capture);
        *cursor = Some(capture.into_cursor());
    }
    pub(super) fn committed_instruction(&self, record: &Value, worker: Option<&Value>) {
        let target = instructions::target(record);
        {
            let mut slot = self.shared.coordination.activity.lock();
            let Some(recorder) = slot.as_mut() else {
                return;
            };
            recorder.instruction(record, target, worker);
        }
        if matches!(
            text(&record["status"]),
            "completed" | "undelivered" | "cancelled"
        ) {
            let effective = routing::effective(record);
            self.capture_activity(|capture| capture.capture_instruction(&effective, worker));
        }
        self.shared.invalidate(Cache::Activity);
    }
}
