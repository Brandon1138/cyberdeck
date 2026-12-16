//! Accept only model-authored Cursor blocks and successful result snapshots.
use super::*;
use providers::cursor::stream_codec::{CursorStreamDecoder, CursorStreamFrame};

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
const REPORT: usize = 96 * 1024;
#[derive(Clone, Default)]
pub(super) struct Card {
    pub decision: Option<Value>,
    pub state: &'static str,
    pub body: String,
    pub finding: String,
    pub verdict: String,
    pub basis: String,
    pub reason: String,
    evidence: Option<String>,
}
fn normalize(raw: &str) -> String {
    raw.replace("\r\n", "\n").replace('\r', "\n")
}
fn optional(s: &str) -> &str {
    if s.is_empty()
        || matches!(
            s.trim_end_matches(['.', '!']).to_ascii_lowercase().as_str(),
            "none" | "none needed"
        )
    {
        "None"
    } else {
        s
    }
}
fn parse(raw: &str) -> Card {
    let mut headings = HashMap::new();
    let mut heading = "";
    let mut lines = vec![];
    for line in raw.split('\n').chain(["QUESTION"]) {
        if let Some(key) = HEADINGS
            .iter()
            .find(|key| line.trim().eq_ignore_ascii_case(key))
        {
            let section = lines.join("\n").trim().to_owned();
            if !section.is_empty() {
                headings.insert(heading, section);
            }
            heading = key;
            lines.clear();
        } else {
            lines.push(line)
        }
    }
    let [
        question,
        verdict,
        basis,
        finding,
        items,
        coverage,
        caveat,
        next,
    ] = HEADINGS.map(|k| headings.get(k).map_or("", String::as_str));
    let verdict = verdict
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(['-', ':', '—'])
        .to_uppercase()
        .replace('-', "_");
    let basis = basis
        .split(|c: char| c.is_whitespace() || c == '_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    let invalid = |reason: &str| Card {
        state: "invalid",
        reason: reason.into(),
        body: raw.into(),
        ..Default::default()
    };
    if [question, finding, coverage, &verdict].contains(&"")
        || !matches!(
            basis.as_str(),
            "direct-test"
                | "direct-source"
                | "history"
                | "corroborated"
                | "inference"
                | "speculation"
                | "none"
        )
    {
        return invalid("Scout decision card is missing one or more required headings");
    }
    let mut evidence = items
        .lines()
        .map(|line| {
            let line = line.trim();
            line.strip_prefix(['-', '*']).unwrap_or(line).trim()
        })
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        .collect::<Vec<_>>();
    if evidence.len() > 32
        || [question, finding, coverage]
            .into_iter()
            .chain(evidence.iter().copied())
            .any(|s| jsjson::utf16_len(s) > 16_384)
        || [caveat, next]
            .into_iter()
            .any(|s| jsjson::utf16_len(s) > 8192)
        || !matches!(
            verdict.as_str(),
            "SUPPORTED" | "REFUTED" | "MIXED" | "INCONCLUSIVE" | "BLOCKED" | "NEW_FINDING"
        )
    {
        return invalid("Scout decision card does not match the result contract: invalid card");
    }
    let mut decision = json!({"question":question,"verdict":verdict,"basis":basis,"finding":finding,"evidence":evidence,"coverage":coverage});
    for (field, item) in [("caveat", caveat), ("nextProbe", next)] {
        if optional(item) != "None" {
            decision[field] = item.into()
        }
    }
    if evidence.is_empty() {
        evidence.push("None")
    }
    let mut body = String::new();
    let bullets = format!("- {}", evidence.join("\n- "));
    for (heading, value) in HEADINGS.into_iter().zip([
        question,
        &verdict,
        &basis,
        finding,
        &bullets,
        coverage,
        optional(caveat),
        optional(next),
    ]) {
        if !body.is_empty() {
            body.push('\n')
        }
        body.push_str(heading);
        body.push('\n');
        body.push_str(value);
        body.push('\n');
    }
    if body.len() > REPORT {
        return invalid("Scout decision card exceeds 98304 bytes");
    }
    Card {
        state: "complete",
        decision: Some(decision),
        body,
        finding: finding.into(),
        verdict,
        basis,
        ..Default::default()
    }
}
pub(super) fn collect(root: &Path, id: &str) -> Result<Card> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let path = directory(root, id)?.join("card.md");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(internal("Invalid Scout report"));
    }
    let mut body = String::new();
    file.take(REPORT as u64 + 1).read_to_string(&mut body)?;
    if body.len() > REPORT {
        return Err(internal("Invalid Scout report"));
    }
    for (prefix, state) in [
        ("CYBERDECK_SCOUT_PARTIAL\n", "partial"),
        ("CYBERDECK_SCOUT_INVALID\n", "invalid"),
    ] {
        if let Some(raw) = body.strip_prefix(prefix) {
            return Ok(Card {
                state,
                body: raw.into(),
                reason: if state == "invalid" {
                    "Stored Scout result does not match the decision-card contract".into()
                } else {
                    String::new()
                },
                ..Default::default()
            });
        }
    }
    let mut card = parse(&normalize(&body));
    card.body = body;
    Ok(card)
}
pub(super) fn directory(root: &Path, id: &str) -> Result<PathBuf> {
    let scouts = root.join("scouts");
    let dir = scouts.join(id);
    if !crate::projection::sessions::valid_uuid(id)
        || !scouts.symlink_metadata()?.is_dir()
        || !dir.symlink_metadata()?.is_dir()
    {
        return Err(internal("Invalid Scout drop box"));
    }
    Ok(dir)
}
pub(super) fn capture(root: &Path, id: &str, replay: &[u8]) -> Result<Option<Card>> {
    let mut decoder = CursorStreamDecoder::default();
    let frames = decoder.push(replay)?;
    let mut result = None;
    let mut assistant = String::new();
    for frame in frames.into_iter().chain(decoder.flush()) {
        let CursorStreamFrame::Json(row) = frame else {
            continue;
        };
        if row["type"] == "result"
            && row["subtype"] == "success"
            && row["is_error"] == false
            && row["result"].is_string()
        {
            result = Some(text(&row["result"]).to_owned());
        } else if row["type"] == "assistant" && row["message"]["role"] == "assistant" {
            for block in row["message"]["content"].as_array().into_iter().flatten() {
                if block["type"] == "text" {
                    assistant.push_str(text(&block["text"]))
                }
            }
        }
    }
    let framed = normalize(result.as_ref().unwrap_or(&assistant));
    let Some((_, tail)) = framed.rsplit_once("CYBERDECK_SCOUT_CARD_BEGIN") else {
        return Ok(None);
    };
    let mut card = if let Some((body, _)) = tail.split_once("CYBERDECK_SCOUT_CARD_END") {
        parse(body.trim())
    } else if tail.trim().is_empty() {
        return Ok(None);
    } else {
        Card {
            state: "partial",
            body: tail.trim().into(),
            ..Default::default()
        }
    };
    if card.state == "complete"
        && let Some((_, tail)) = framed.rsplit_once("CYBERDECK_SCOUT_EVIDENCE_BEGIN")
        && let Some((evidence, _)) = tail.split_once("CYBERDECK_SCOUT_EVIDENCE_END")
        && !evidence.trim().is_empty()
    {
        card.evidence = Some(format!("{}\n", evidence.trim()));
    }
    if card.state != "complete"
        && let Ok(prior) = collect(root, id)
        && prior.state == "complete"
    {
        return Ok(Some(prior));
    }
    let dir = directory(root, id)?;
    let prefix = match card.state {
        "partial" => "CYBERDECK_SCOUT_PARTIAL\n",
        "invalid" => "CYBERDECK_SCOUT_INVALID\n",
        _ => "",
    };
    let body = format!("{prefix}{}", card.body);
    let write = |name: &str, s: &str, max: usize| {
        let end = s.floor_char_boundary(max.min(s.len()));
        store::files::write_atomic_private_file(&dir.join(name), &s[..end]).map_err(store_err)
    };
    write("card.md", &body, REPORT)?;
    if let Some(s) = &card.evidence {
        write("evidence.md", s, 512 * 1024)?
    }
    Ok(Some(card))
}
