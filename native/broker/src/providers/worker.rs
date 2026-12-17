use super::{Environment, files::read_text, trim, whitespace};
use std::path::{Path, PathBuf};

const MARKER: &str = "CAVEMAN MODE ACTIVE — Cyberdeck worker output policy.";
const FALLBACK: &str = "Respond terse like smart caveman. Keep all technical substance.
Drop articles, filler, pleasantries, and hedging. Fragments are fine.
Keep code, commands, API names, technical terms, and error strings exact.
Apply this policy to every response for this worker session.";

fn strip_frontmatter(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("---") else {
        return text;
    };
    let Some((head, body)) = rest.split_once('\n') else {
        return text;
    };
    if !trim(head).is_empty() {
        return text;
    }
    for (i, _) in body.match_indices("\n---") {
        let tail = &body[i + 4..];
        if let Some((end, skill)) = tail.split_once('\n')
            && end.chars().all(whitespace)
        {
            return skill;
        }
    }
    text
}
pub fn caveman_worker_policy(source: &Environment, home: &Path) -> String {
    let path = source
        .get("CYBERDECK_CAVEMAN_SKILL")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share/cyberdeck/caveman/SKILL.md"));
    let file = read_text(&path).ok();
    let policy = file
        .as_deref()
        .map(strip_frontmatter)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(FALLBACK);
    format!("{MARKER}\n\n{policy}")
}
pub fn apply_worker_mode(
    instruction: &str,
    mode: Option<&str>,
    source: &Environment,
    home: &Path,
) -> String {
    if mode != Some("caveman") || instruction.contains(MARKER) {
        return instruction.into();
    }
    format!(
        "{}\n\nWORKER TASK\n{instruction}",
        caveman_worker_policy(source, home)
    )
}
pub fn add_worker_reporting_guidance(prompt: &str, worker_id: &str, container: bool) -> String {
    const GUIDANCE: &str = "CYBERDECK WORKER REPORTING";
    if prompt.contains(GUIDANCE) {
        return prompt.into();
    }
    let (report, decision) = if container {
        (
            format!(
                "Report with the available Cyberdeck MCP tools, or send JSON on stdin to node /opt/cyberdeck/report.mjs with workerId={worker_id}, kind=PROGRESS, summary, and a stable eventId. The host cyberdeck CLI is not installed in this guest."
            ),
            "Use DECISION_REQUEST with interventionRequired=true and continuation=awaiting-response for operator boundaries. Answer delivered checkpoints with kind=CHECKPOINT and checkpointCorrelationId.",
        )
    } else {
        (
            format!(
                "Report with: cyberdeck event submit --worker {worker_id} --kind PROGRESS --summary <text> --event-id <stable-id>."
            ),
            "Use DECISION_REQUEST with --intervention --continuation awaiting-response. Answer delivered checkpoints with kind CHECKPOINT plus --checkpoint-correlation-id.",
        )
    };
    [prompt,"",GUIDANCE,&report,decision,
        "Codex/Claude workers may use cyberdeck_report_progress, cyberdeck_signal_exception, cyberdeck_signal_risk, cyberdeck_request_decision, and cyberdeck_respond_checkpoint."].join("\n")
}
