//! Recover only from the copy's own Scout drop boxes. A stored absolute
//! path may still name the operator's original state after a copy.
use super::{number, text};
use crate::jsjson;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const MAX_REPORT: usize = 96 * 1024;

fn stored(root: &Path, r: &Value) -> Option<String> {
    let scout = &r["scout"];
    let recorded = Path::new(text(&scout["dropBoxPath"]));
    let report = Path::new(text(&scout["reportPath"]));
    if !recorded.is_absolute() || report.parent() != Some(recorded) {
        return None;
    }
    let name = report.file_name()?.to_str()?;
    if !matches!(name, "card.md" | "report.json") {
        return None;
    }
    let id = text(&r["id"]);
    let scouts = root.join("scouts");
    let dir = scouts.join(id);
    if recorded.file_name()?.to_str()? != id
        || !fs::symlink_metadata(&scouts).ok()?.is_dir()
        || !fs::symlink_metadata(&dir).ok()?.is_dir()
    {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut body = String::new();
    file.take(MAX_REPORT as u64 + 1)
        .read_to_string(&mut body)
        .ok()?;
    (body.len() <= MAX_REPORT).then_some(body)
}

fn finding(body: &str) -> Option<String> {
    let mut sections: HashMap<String, String> = HashMap::new();
    let mut heading = String::new();
    let mut buffer = vec![];
    let normalized = jsjson::from_utf16(body.encode_utf16())
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    for line in normalized.lines().chain(["QUESTION"]) {
        let key = line.trim().to_ascii_uppercase();
        if matches!(
            key.as_str(),
            "QUESTION"
                | "VERDICT"
                | "BASIS"
                | "FINDING"
                | "EVIDENCE"
                | "COVERAGE"
                | "CAVEAT"
                | "NEXT PROBE"
        ) {
            let value = buffer.join("\n").trim().to_owned();
            if !value.is_empty() {
                sections.insert(heading, value);
            }
            heading = key;
            buffer.clear();
        } else {
            buffer.push(line)
        }
    }
    let verdict = sections
        .get("VERDICT")?
        .split_whitespace()
        .next()?
        .trim_end_matches(['-', '—', ':'])
        .to_ascii_uppercase()
        .replace('-', "_");
    let basis = sections
        .get("BASIS")?
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || c == '_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if !matches!(
        verdict.as_str(),
        "SUPPORTED" | "REFUTED" | "MIXED" | "INCONCLUSIVE" | "BLOCKED" | "NEW_FINDING"
    ) || !matches!(
        basis.as_str(),
        "direct-test"
            | "direct-source"
            | "history"
            | "corroborated"
            | "inference"
            | "speculation"
            | "none"
    ) {
        return None;
    }
    for key in ["QUESTION", "COVERAGE", "FINDING"] {
        if jsjson::utf16_len(sections.get(key)?) > 16_384 {
            return None;
        }
    }
    for key in ["CAVEAT", "NEXT PROBE"] {
        if sections
            .get(key)
            .is_some_and(|s| jsjson::utf16_len(s) > 8192)
        {
            return None;
        }
    }
    if let Some(evidence) = sections.get("EVIDENCE") {
        let mut count = 0;
        for line in evidence.lines() {
            let line = line.trim().trim_start_matches(['-', '*']).trim();
            if line.is_empty() || line.eq_ignore_ascii_case("none") {
                continue;
            }
            count += 1;
            if count > 32 || jsjson::utf16_len(line) > 16_384 {
                return None;
            }
        }
    }
    sections.remove("FINDING")
}

fn bounded(v: &Value) -> bool {
    (1..=4096).contains(&jsjson::utf16_len(text(v).trim()))
}
fn items(v: &Value, min: usize, valid: impl Fn(&Value) -> bool) -> bool {
    v.as_array()
        .is_some_and(|a| (min..=256).contains(&a.len()) && a.iter().all(valid))
}

fn legacy(body: &str) -> bool {
    let raw = body
        .strip_prefix("```json")
        .or_else(|| body.strip_prefix("```"))
        .unwrap_or(body)
        .trim_end_matches("```")
        .trim();
    let Ok(v) = jsjson::document(raw) else {
        return false;
    };
    items(&v["findings"], 1, |f| {
        bounded(&f["finding"])
            && items(&f["evidence"], 1, |e| {
                bounded(&e["path"])
                    && e.get("symbol").is_none_or(bounded)
                    && (e.get("symbol").is_some() || e.get("lineRange").is_some())
                    && e.get("lineRange").is_none_or(|l| {
                        number(&l["start"]) > 0 && number(&l["end"]) >= number(&l["start"])
                    })
            })
    }) && items(&v["coverage"]["searched"], 1, bounded)
        && items(&v["coverage"]["methods"], 1, bounded)
        && items(&v["uncertainties"], 0, bounded)
        && items(&v["suggestedFollowUpProbes"], 0, bounded)
        && crate::projection::shared::report_fits(&v, MAX_REPORT)
}

pub(super) fn recover_report(root: &Path, r: &mut Value, now: &str) -> (bool, bool) {
    if r["profile"] != "scout" || !r["scout"].is_object() {
        return (false, false);
    }
    let Some(body) = stored(root, r) else {
        return (false, false);
    };
    let card = finding(&body);
    let status = if body.starts_with("CYBERDECK_SCOUT_PARTIAL\n") {
        "partial"
    } else if body.starts_with("CYBERDECK_SCOUT_INVALID\n") {
        "invalid"
    } else if card.is_some() || legacy(&body) {
        "complete"
    } else if r["scout"]["reportState"] == "invalid" {
        "invalid"
    } else {
        "partial"
    };
    let mut changed = r["scout"]["reportState"] != status;
    r["scout"]["reportState"] = status.into();
    let terminal = text(&r["scout"]["terminalState"]);
    let complete = status == "complete"
        && if r["scout"]["transport"] == "headless-stream-json" {
            terminal == "complete"
        } else {
            !matches!(terminal, "failed" | "budget_exhausted")
        };
    if complete {
        changed |= terminal != "complete"
            || r["executionState"] != "exited"
            || r["attentionState"] != "done";
        if let Some(finding) = card {
            let preview = jsjson::utf16_slice(&finding, 0, Some(600));
            changed |= r["latestPreview"] != preview || r["latestPreviewKind"] != "assistant";
            r["latestPreview"] = preview.into();
            r["latestPreviewKind"] = "assistant".into();
        }
        r["scout"]["terminalState"] = "complete".into();
        r["executionState"] = "exited".into();
        r["attentionState"] = "done".into();
        if r["exitCode"].is_null() {
            r["exitCode"] = 0.into()
        }
    }
    if changed {
        r["updatedAt"] = now.into();
        r["meaningfulUpdatedAt"] = now.into()
    }
    (complete, changed)
}
