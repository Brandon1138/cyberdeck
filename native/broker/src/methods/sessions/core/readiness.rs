//! An idle probe can only corroborate the exact identity and observation
//! that requested it. Re-read both after the provider's asynchronous reply.
use super::observation::Sample;
use super::*;
use crate::providers::codex::{
    remote_bootstrap::read_bootstrap,
    remote_thread_readiness::{Readiness, read_codex_remote_idle},
};

async fn binding(path: &Path) -> Option<jsjson::Document> {
    let bytes = tokio::fs::read(path).await.ok()?;
    jsjson::parse_slice(&bytes).ok().map(jsjson::Document)
}

impl SessionCore {
    pub(super) async fn codex_readiness(
        &self,
        input: &CaptureWorkerTurns,
        sample: &mut Sample,
        ready: bool,
    ) {
        if input.provider != "codex"
            || input.codex_marker_required != Some(true)
            || !crate::projection::sessions::valid_uuid(&input.session_id)
        {
            return;
        }
        let id = &input.session_id;
        let prior = &mut sample.observation;
        let file = self
            .root()
            .join(format!("threads/codex-conversations/{id}.json"));
        let root = self.provider_root("codex");
        let Some(dir) = root.parent() else { return };
        let home = dir.join("cyberdeck-orchestrator");
        if input.allow_codex_bootstrap == Some(true)
            && input.turn_number == 1
            && input.initial_instruction_id.is_none()
            && matches!(
                prior.native_source_status.as_deref(),
                Some("missing" | "unbound")
            )
            && matches!(tokio::fs::try_exists(&file).await, Ok(false))
        {
            let core = self.owner();
            let key = id.clone();
            if !matches!(
                blocking(move || core
                    .sessions
                    .shared
                    .transcript
                    .lock()
                    .initial_instruction(&key)
                    .map_err(store_err))
                .await,
                Ok(None)
            ) {
                return;
            }
            let Some(receipt) = read_bootstrap(&home, id).await else {
                return;
            };
            let native = text(&receipt["nativeSessionId"]);
            if receipt["cwd"] != input.cwd
                || jsjson::date_parse_ms(text(&receipt["createdAt"]))
                    .zip(jsjson::date_parse_ms(&input.created_at))
                    .is_none_or(|(a, b)| a < b)
            {
                return;
            }
            if read_codex_remote_idle(
                &Readiness {
                    home_directory: &home,
                    native_session_id: native,
                    cwd: &input.cwd,
                    transcript_path: Path::new(""),
                    fresh_bootstrap: true,
                },
                None,
            )
            .await
                && read_bootstrap(&home, id).await.as_ref() == Some(&receipt)
                && matches!(tokio::fs::try_exists(&file).await, Ok(false))
            {
                prior.native_bootstrap = Some(json!({"nativeSessionId":native,"observedAt":now()}))
            }
            return;
        }
        if !ready
            || prior.native_source_available != Some(true)
            || prior.native_source_status.as_deref() != Some("available")
            || prior.native_source_reason.is_some()
            || prior.native_activity.as_deref() != Some("idle")
            || prior.native_activity_evidence.is_none()
        {
            return;
        }
        let Some(native) = prior.native_session_id.as_deref() else {
            return;
        };
        let Some(bound) = binding(&file).await else {
            return;
        };
        if bound["sessionId"] != *id
            || bound["nativeSessionId"] != native
            || bound["cwd"] != input.cwd
        {
            return;
        }
        let Some(path) = bound["transcriptPath"].as_str() else {
            return;
        };
        if !read_codex_remote_idle(
            &Readiness {
                home_directory: &home,
                native_session_id: native,
                cwd: &input.cwd,
                transcript_path: Path::new(path),
                fresh_bootstrap: false,
            },
            None,
        )
        .await
        {
            return;
        }
        let observed_at = now();
        let core = self.owner();
        let mut next = input.clone();
        next.allow_fallback = Some(false);
        let Ok(mut current) = blocking(move || core.sample(&next)).await else {
            return;
        };
        let Some(rebound) = binding(&file).await else {
            return;
        };
        let check = &mut current.observation;
        if *bound != *rebound
            || check.native_source_status.as_deref() != Some("available")
            || check.native_source_available != Some(true)
            || check.native_source_reason.is_some()
            || check.native_activity.as_deref() != Some("idle")
            || check.native_session_id != prior.native_session_id
            || check.activity_version != prior.activity_version
            || check.native_activity_evidence != prior.native_activity_evidence
        {
            return;
        }
        check.native_readiness = Some(json!({"nativeSessionId":native,"observedAt":observed_at}));
        *sample = current;
    }
}
