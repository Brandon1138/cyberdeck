//! Recover only the broker's canonical drop-box result. A file alone can
//! never promote a failed, exhausted or unverified headless run.
use super::*;
use std::io::Read;

const REPORT_BYTES: usize = 96 * 1024;

pub(super) fn recover(root: &Path, row: &mut Value, at: i64) -> bool {
    if row["profile"] != "scout" || !row["scout"].is_object() {
        return false;
    }
    let id = text(&row["id"]);
    let Ok(Some(name)) = pages::scout_file(&row["scout"], id, "card") else {
        return false;
    };
    let Ok(Some(file)) = pages::open_copy(root, &["scouts", id, name]) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file
        .take(REPORT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > REPORT_BYTES
    {
        return false;
    }
    let body = String::from_utf8_lossy(&bytes);
    let s = &mut row["scout"];
    let mut preview = None;
    let state = if body.starts_with("CYBERDECK_SCOUT_PARTIAL\n") {
        "partial"
    } else if body.starts_with("CYBERDECK_SCOUT_INVALID\n") {
        "invalid"
    } else if let Some(finding) = card(&body) {
        preview = Some(prefix(&finding, 600));
        "complete"
    } else if legacy(&body).is_some() {
        "complete"
    } else if s["reportState"] == "invalid" {
        "invalid"
    } else {
        "partial"
    };
    let mut changed = s["reportState"] != state;
    s["reportState"] = json!(state);
    let completed = state == "complete"
        && if s["transport"] == "headless-stream-json" {
            s["terminalState"] == "complete"
        } else {
            !matches!(text(&s["terminalState"]), "budget_exhausted" | "failed")
        };
    if completed {
        changed |= s["terminalState"] != "complete";
        s["terminalState"] = json!("complete");
        changed |= row["executionState"] != "exited" || row["attentionState"] != "done";
        row["executionState"] = json!("exited");
        row["attentionState"] = json!("done");
        if row["exitCode"].is_null() {
            row["exitCode"] = json!(0)
        }
        if let Some(preview) = preview {
            changed |= row["latestPreview"] != preview || row["latestPreviewKind"] != "assistant";
            row["latestPreview"] = json!(preview);
            row["latestPreviewKind"] = json!("assistant");
        }
    }
    if changed {
        row["updatedAt"] = json!(iso(at));
        row["meaningfulUpdatedAt"] = row["updatedAt"].clone();
    }
    completed
}

fn card(body: &str) -> Option<String> {
    const HEADINGS: [&str; 8] = [
        "QUESTION",
        "VERDICT",
        "BASIS",
        "FINDING",
        "EVIDENCE",
        "COVERAGE",
        "CAVEAT",
        "NEXT PROBE",
    ];
    let normalized = jsjson::from_utf16(body.encode_utf16())
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let last = normalized.rsplit("CYBERDECK_SCOUT_CARD_BEGIN").next()?;
    let content = last.split("CYBERDECK_SCOUT_CARD_END").next()?;
    let mut sections = HashMap::new();
    let mut active = None;
    let mut lines = Vec::new();
    // A final heading flushes the last section just like an intervening one.
    for line in content.lines().chain(["QUESTION"]) {
        if let Some(&heading) = HEADINGS
            .iter()
            .find(|h| h.eq_ignore_ascii_case(line.trim()))
        {
            let value = lines.join("\n");
            if let Some(key) = active
                && !value.trim().is_empty()
            {
                sections.insert(key, value.trim().to_owned());
            }
            lines.clear();
            active = Some(heading);
        } else if active.is_some() {
            lines.push(line)
        }
    }
    let verdict = sections
        .get("VERDICT")?
        .split_whitespace()
        .next()?
        .trim_end_matches(['-', '—', ':'])
        .to_uppercase()
        .replace('-', "_");
    let basis = sections
        .get("BASIS")?
        .replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    let evidence: Vec<_> = sections
        .get("EVIDENCE")
        .into_iter()
        .flat_map(|s| s.lines())
        .map(|s| s.trim().strip_prefix(['-', '*']).unwrap_or(s).trim())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        .collect();
    let mut v = json!({"question":sections.get("QUESTION")?,"verdict":verdict,"basis":basis,
        "finding":sections.get("FINDING")?,"coverage":sections.get("COVERAGE")?,"evidence":evidence});
    for (field, key) in [("caveat", "CAVEAT"), ("nextProbe", "NEXT PROBE")] {
        if let Some(s) = sections.get(key) {
            v[field] = json!(s)
        }
    }
    let validated = records::parse("card", &v).ok()?;
    Some(text(&validated["finding"]).to_owned())
}

fn legacy(body: &str) -> Option<()> {
    let json = if let Some(inner) = body.strip_prefix("```") {
        if inner
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case("json"))
        {
            &inner[4..]
        } else {
            inner
        }
    } else {
        body
    };
    let json = json.trim_end();
    let json = json.strip_suffix("```").unwrap_or(json).trim();
    let report = records::parse("report", &*jsjson::document(json).ok()?).ok()?;
    for finding in array(&report["findings"]) {
        for e in array(&finding["evidence"]) {
            if let Some(range) = e.get("lineRange") {
                if num(&range["start"]) > num(&range["end"]) {
                    return None;
                }
            } else if e.get("symbol").is_none() {
                return None;
            }
        }
    }
    crate::projection::shared::report_fits(&report, REPORT_BYTES).then_some(())
}
