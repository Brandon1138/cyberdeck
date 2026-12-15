use super::*;

fn bounded(s: &str, n: usize) -> String {
    let len = jsjson::utf16_len(s);
    if len <= n {
        return s.to_owned();
    }
    let marker = format!("\n\n[elided; original length: {len} characters]");
    prefix(s, n.saturating_sub(marker.len())) + &marker
}

fn preview(s: &str) -> String {
    let mut lines = Vec::new();
    let mut plain = String::new();
    let mut chars = s.rsplit("\x1b[2J").next().unwrap_or_default().chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    if let Some('C' | 'G') = chars.find(|ch| ('@'..='~').contains(ch)) {
                        plain.push(' ');
                    }
                }
                Some(']') => {
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' || ch == '\x1b' && chars.next() == Some('\\') {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c == '\r' {
            plain.push('\n')
        } else if !c.is_control() || matches!(c, '\n' | '\t') {
            plain.push(c)
        }
    }
    for raw in plain.lines() {
        let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        let content = line
            .trim_matches(|c: char| c.is_whitespace() || "─━═╭╰│┌└┐┘▀▄".contains(c))
            .to_lowercase();
        if matches!(
            content.as_str(),
            "" | "›" | "❯" | ">" | "working" | "working…" | "working..." | "tab to queue message"
        ) || [
            "cyberdeck",
            "claude code",
            "openai codex",
            "tips for getting",
            "tip: use",
            "tip: try the desktop app",
            "tip: paste an image with ctrl+v",
            "what's new",
            "use /skills",
            "try \"",
            "← for agents",
            "starting mcp",
            "no output yet",
            "model: ",
            "directory: ",
            "? for shortcuts",
            "worked for ",
            "cogitated for ",
            "reasoned for ",
        ]
        .iter()
        .any(|k| content.starts_with(k))
            || [
                "esc to interrupt",
                "ctrl+g to edit",
                "ctrl+c to stop",
                "permission mode",
                "plan mode on",
                "shift+tab to cycle",
                "add a follow-up",
                "cursor is waiting for you",
            ]
            .iter()
            .any(|k| content.contains(k))
            || content.ends_with("% context left")
            || content.ends_with("composing")
            || content.starts_with("running ") && content.contains(" hook")
            || lines.last() == Some(&line)
        {
            continue;
        }
        if ["› ", "❯ ", "> "].iter().any(|k| line.starts_with(k))
            && !content.starts_with("> plan mode:")
        {
            lines.clear();
        } else {
            lines.push(line);
        }
    }
    if lines.is_empty() {
        "No useful provider output yet".into()
    } else {
        lines.join("\n")
    }
}

impl Feed {
    pub(super) fn result(&self, model: &Agents, id: &str, turn: u64, limit: usize) -> MethodResult {
        let r = model.feed_session(id)?;
        if let Some(snapshot) = self.runtime.wait_snapshot(id, turn, limit) {
            return Ok(snapshot);
        }
        let truth = self.observed_truth(r)?;
        let ledger = self.ledger(id)?;
        let turns = rows(&ledger["turns"]);
        let receipt = turns.iter().find(|t| t["data"]["turnNumber"] == turn);
        let done = num(&truth["completedTurns"]);
        let terminal = text(&r["scout"]["terminalState"]);
        let scout = r["profile"] == "scout";
        let recovered = scout
            && terminal == "complete"
            && turn == 1
            && done > 0
            && receipt.is_none()
            && turns.len() < 64;
        let cancelled = receipt.is_some_and(|t| t["data"]["outcome"] == "cancelled");
        let status = if terminal == "budget_exhausted" {
            if r["exitCode"].is_null() {
                "waiting"
            } else {
                "budget_exhausted"
            }
        } else if cancelled {
            "stopped"
        } else if (receipt.is_some() || recovered) && turn <= done {
            "completed"
        } else {
            match text(&truth["state"]) {
                "errored" | "failed" => "failed",
                "blocked-modal" | "blocked-composer" => "needs-input",
                s @ ("provider-limit" | "stopped" | "interrupted" | "exited" | "working"
                | "stalled") => s,
                _ => "waiting",
            }
        };
        let latest = turns.last().and_then(|t| t["text"].as_str());
        let body = if let Some(t) = receipt {
            text(&t["text"]).to_owned()
        } else if recovered {
            model.feed_scout(id)?.unwrap_or_default().trim().to_owned()
        } else if done >= turn {
            "Requested turn receipt is no longer retained; its outcome is unknown".into()
        } else if scout {
            if matches!(terminal, "failed" | "budget_exhausted") {
                latest
                    .or_else(|| r["latestPreview"].as_str())
                    .map_or_else(|| format!("Scout {terminal}"), str::to_owned)
            } else if matches!(text(&r["executionState"]), "active" | "starting") {
                format!(
                    "Scout running · result {} · raw provider stream retained in trace artifact",
                    r["scout"]["reportState"].as_str().unwrap_or("missing")
                )
            } else {
                format!(
                    "Scout {} without a verified decision card",
                    text(&r["executionState"])
                )
            }
        } else {
            latest.map_or_else(|| preview(text(&r["latestPreview"])), str::to_owned)
        };
        let mut out = json!({"sessionId":id});
        extend(
            &mut out,
            r,
            &[
                "name",
                "provider",
                "model",
                "effort",
                "profile",
                "effectiveState",
            ],
        );
        extend(
            &mut out,
            &r["scout"],
            &["reportPath", "reportState", "terminalState"],
        );
        out["completedTurns"] = json!(done);
        out["text"] = json!(bounded(&body, limit));
        let status = status.to_owned();
        out["truth"] = truth;
        if receipt.is_some() || recovered {
            let provenance = match receipt.map(|t| text(&t["data"]["transport"])) {
                Some("provider-native") => "provider-transcript",
                Some("broker-lifecycle") => "broker-lifecycle",
                _ => "terminal-replay",
            };
            out["provenance"] = json!(provenance);
        }
        if cancelled {
            out["turnOutcome"] = json!("cancelled");
        }
        if out["truth"].get("providerLimit").is_some() {
            out["providerLimit"] = out["truth"]["providerLimit"].clone();
        }
        out["status"] = json!(status);
        if status == "completed" {
            out["completedAt"] = json!(Agents::feed_time(self.shared.started));
        } else if status == "stalled" {
            out["stalledForSeconds"] = out["truth"]["stalledForSeconds"].clone();
            out["stallReason"] = json!("no-observed-progress-while-turn-in-flight");
            if let Some(tokens) = out["truth"].get("tokenCount") {
                out["tokenCount"] = tokens.clone();
            }
        }
        Ok(out)
    }

    pub(super) fn deliver(&self, result: &mut Value, turn: u64, first: &str) {
        if result["status"] == "completed" {
            let mut delivered = self.delivered.lock();
            let turns = delivered
                .entry(text(&result["sessionId"]).to_owned())
                .or_default();
            let fresh = turns.insert(turn);
            // The completion ledger retains the highest 64 ordinals per session.
            if turns.len() > 64 {
                turns.pop_first();
            }
            result["retrieval"] = json!(if fresh { first } else { "replay" });
        }
    }
}

fn compact(s: &str, n: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if jsjson::utf16_len(&s) <= n {
        s
    } else {
        prefix(&s, n - 1) + "…"
    }
}
fn card(body: &str) -> Option<Value> {
    let mut sections = HashMap::new();
    let mut key = "";
    let mut lines = vec![];
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    let raw = normalized
        .rsplit("CYBERDECK_SCOUT_CARD_BEGIN")
        .next()?
        .split("CYBERDECK_SCOUT_CARD_END")
        .next()?;
    for line in raw.lines().chain(["QUESTION"]) {
        if let Some(heading) = [
            "QUESTION",
            "VERDICT",
            "BASIS",
            "FINDING",
            "EVIDENCE",
            "COVERAGE",
            "CAVEAT",
            "NEXT PROBE",
        ]
        .into_iter()
        .find(|h| h.eq_ignore_ascii_case(line.trim()))
        {
            let value = lines.join("\n").trim().to_owned();
            if !value.is_empty() {
                sections.insert(key, value);
            }
            key = heading;
            lines.clear();
        } else {
            lines.push(line);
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
        .map(|s| s.trim().trim_start_matches(['-', '*']).trim())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        .collect();
    let mut v = json!({"verdict":verdict,"basis":basis,"question":sections.get("QUESTION")?,"finding":sections.get("FINDING")?,"coverage":sections.get("COVERAGE")?,"evidence":evidence});
    for (field, heading) in [("caveat", "CAVEAT"), ("nextProbe", "NEXT PROBE")] {
        if let Some(val) = sections.get(heading) {
            v[field] = json!(val)
        }
    }
    Agents::feed_card(&v).ok()
}

impl Feed {
    pub(super) fn scout_wave(&self, results: &mut [Value]) -> Option<Value> {
        if results.len() < 2 || results.iter().any(|r| r["profile"] != "scout") {
            return None;
        }
        let sources = self.sources();
        let mut groups = indexmap::IndexMap::<String, Vec<usize>>::new();
        let mut cards = Vec::new();
        let mut titles = Vec::new();
        let mut handles = Vec::new();
        for (i, r) in results.iter().enumerate() {
            let id = text(&r["sessionId"]);
            let session = sources.model.feed_session(id).ok()?;
            let parsed = sources
                .model
                .feed_scout(id)
                .ok()
                .flatten()
                .as_deref()
                .and_then(card)
                .or_else(|| {
                    if r["status"] == "completed" {
                        card(text(&r["text"]))
                    } else {
                        None
                    }
                });
            let title = session["brief"]["hypothesisId"]
                .as_str()
                .or_else(|| parsed.as_ref()?.get("question")?.as_str())
                .or_else(|| r["name"].as_str())
                .unwrap_or(id)
                .to_owned();
            groups
                .entry(compact(&title, usize::MAX).to_lowercase())
                .or_default()
                .push(i);
            cards.push(parsed);
            titles.push(title);
            handles.push(json!({"sessionId":id,"card":format!("scout://{id}/card"),"evidence":format!("scout://{id}/evidence"),"trace":format!("scout://{id}/trace")}));
        }
        if cards.iter().all(Option::is_none) {
            return None;
        }
        let mut lines = vec!["SCOUT WAVE DIGEST".to_owned()];
        let mut conflicts = vec![];
        let mut surprises = vec![];
        for members in groups.values() {
            let mut verdicts = HashSet::new();
            let mut findings = vec![];
            for &i in members {
                let Some(c) = &cards[i] else { continue };
                let id = prefix(text(&results[i]["sessionId"]), 8);
                let verdict = text(&c["verdict"]);
                verdicts.insert(verdict);
                findings.push(format!(
                    "{verdict} {} [{id}]",
                    compact(text(&c["finding"]), 180)
                ));
                if verdict == "NEW_FINDING" {
                    surprises.push(format!("{} [{id}]", compact(text(&c["finding"]), 220)));
                }
            }
            let title = &titles[members[0]];
            let label = if verdicts.contains("SUPPORTED") && verdicts.contains("REFUTED") {
                conflicts.push(compact(title, 220));
                "CONFLICT".to_owned()
            } else if verdicts.len() == 1 {
                verdicts.into_iter().next()?.to_owned()
            } else if !verdicts.is_empty() {
                "MIXED".into()
            } else {
                text(&results[members[0]]["status"]).to_uppercase()
            };
            let details = if findings.is_empty() {
                members
                    .iter()
                    .map(|&i| text(&results[i]["status"]))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                findings.join(" | ")
            };
            lines.push(format!("- {} · {label} · {details}", compact(title, 140)));
        }
        for (heading, items, fallback) in [
            ("CONTRADICTIONS", &conflicts, "None observed"),
            ("SURPRISES", &surprises, "None"),
        ] {
            lines.extend(["".into(), heading.into()]);
            if items.is_empty() {
                lines.push(format!("- {fallback}"));
            }
            lines.extend(items.iter().map(|item| format!("- {item}")));
        }
        lines.extend(["".into(), "DRILL-DOWN".into()]);
        for (i, r) in results.iter_mut().enumerate() {
            lines.push(format!(
                "- {} {} (swap /card for /evidence or /trace)",
                prefix(text(&r["sessionId"]), 8),
                text(&handles[i]["card"])
            ));
            r["text"] = json!(if let Some(c) = &cards[i] {
                format!(
                    "{} · {} · {}",
                    text(&c["verdict"]),
                    text(&c["basis"]),
                    text(&c["finding"])
                )
            } else if matches!(text(&r["status"]), "failed" | "budget_exhausted") {
                compact(text(&r["text"]), 320)
            } else {
                format!(
                    "{} · decision card unavailable; use Scout artifact handle",
                    text(&r["status"]).to_uppercase()
                )
            });
        }
        let mut rendered = lines.join("\n");
        if jsjson::utf16_len(&rendered) > 16000 {
            rendered = prefix(&rendered, 15928)
                + "…\n[Digest truncated; use structured artifact handles for drill-down]";
        }
        Some(
            json!({"text":rendered,"scoutCount":results.len(),"hypothesisCount":groups.len(),"contradictionCount":conflicts.len(),"surpriseCount":surprises.len(),"handles":handles}),
        )
    }
}
