//! Pure bounded dialog inspection called while the runtime owns a session.
//! The evidence determines which static answer IDs can be offered.
use super::live::*;
use crate::runtime::{
    contract::RuntimeSession,
    terminal::{antigravity_review, folder_dialog, plain_terminal_lines, plain_terminal_text},
};
use sha2::{Digest, Sha256};

pub(super) fn describe(r: &RuntimeSession) -> Option<Value> {
    let provider = r.provider();
    if matches!(provider, "claude" | "codex") {
        // Frame history can contain the *previous* cursor position, or even
        // the previous dialog. A lost screen projection confers no authority.
        let screen = r.replay.current_screen()?;
        let mut d = descriptor(provider, &screen.text);
        if d["kind"] == "workspace-trust" {
            let cwd = text(&r.record["cwd"]);
            let current = folder_dialog(provider, &screen.text);
            let exact = match &current {
                Some(dialog) => dialog.path == cwd && dialog.selected_trust.is_some(),
                None => verified_legacy_target(provider, &screen.text, cwd),
            };
            if !exact
                || r.trust_answered
                || r.completed_turns != 0
                || !r.readiness.pending()
                || r.gate.observed_working
                || r.stop_requested
                || r.outgoing
                || r.deleting
            {
                d["answers"] = json!([]);
            }
            // Same folder on a different worker, or after resume, is a
            // different decision even if the provider drew identical rows.
            let identity = format!(
                "{}\0{}\0{}\0{}",
                r.id(),
                r.record["generation"].as_u64().unwrap_or(1),
                cwd,
                text(&d["fingerprint"])
            );
            d["fingerprint"] = hex::encode(Sha256::digest(identity))[..16].into();
        }
        return Some(d);
    }
    let frame = r.replay.frame_text();
    let tail = r.replay.stripped_tail(4096);
    Some(descriptor(
        text(&r.record["provider"]),
        if frame.trim().is_empty() {
            &tail.text
        } else {
            &frame
        },
    ))
}

fn verified_legacy_target(provider: &str, screen: &str, cwd: &str) -> bool {
    let rows = screen
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>();
    if !cwd.starts_with('/') || rows.len() < 5 {
        return false;
    }
    let label = |s: &str| {
        s.trim_start_matches(['❯', '›', '>'])
            .trim_start()
            .to_owned()
    };
    let n = rows.len();
    let selected = |row: &str| row.starts_with(['❯', '›', '>']);
    if selected(rows[n - 3]) == selected(rows[n - 2]) {
        return false;
    }
    match provider {
        "claude" => {
            let Some(start) = rows.iter().rposition(|s| *s == "Accessing workspace:") else {
                return false;
            };
            start + 3 <= n - 3
                && rows.get(start + 1) == Some(&cwd)
                && !rows[start + 3..n - 3].iter().any(|row| {
                    row.starts_with('/') || row.starts_with("Quick safety check:") || selected(row)
                })
                && rows
                    .get(start + 2)
                    .is_some_and(|s| s.starts_with("Quick safety check: Is this a project"))
                && matches!(
                    label(rows[n - 3]).as_str(),
                    "No, exit" | "No, continue without these permissions"
                )
                && label(rows[n - 2]) == "Yes, I trust this folder"
                && matches!(
                    rows[n - 1],
                    "Enter to confirm" | "Enter to confirm · Esc to cancel"
                )
        }
        "codex" => {
            let Some(start) = rows
                .iter()
                .rposition(|s| label(s).starts_with("You are in "))
            else {
                return false;
            };
            start < n - 3
                && label(rows[start]).strip_prefix("You are in ") == Some(cwd)
                && rows[start + 1..n - 3].join(" ")
                    == "Do you trust the contents of this directory? Working with untrusted contents comes with higher risk of prompt injection. Trusting the directory allows project-local config, hooks, and exec policies to load."
                && label(rows[n - 3]) == "1. Yes, continue"
                && label(rows[n - 2]) == "2. No, quit"
                && rows[n - 1].eq_ignore_ascii_case("Press enter to continue")
        }
        _ => false,
    }
}

fn squeeze(s: &str) -> String {
    s.split_whitespace().collect::<String>().to_lowercase()
}
fn option(id: &str, label: &str) -> Value {
    json!({"id":id,"label":label})
}
fn answers(provider: &str, kind: &str, dialog: &str) -> Vec<Value> {
    let e = squeeze(dialog);
    let rows = dialog
        .lines()
        .map(|l| squeeze(l.trim().trim_start_matches(['❯', '›', '>'])))
        .collect::<Vec<_>>();
    let mut a = vec![];
    match (provider, kind) {
        ("grok", "permission-approval" | "mcp-approval")
            if rows.len() == 4
                && rows[2] == "1.allowonce2.deny"
                && rows[3] == "grokbuildpermission" =>
        {
            a.push(option("approve", "Allow once"));
            a.push(option("deny", "Deny"));
        }
        ("claude", "workspace-trust")
            if e.starts_with("quicksafetycheck:isthisaproject") && !e.contains("entery/n:") =>
        {
            let Some(trust) = e.find("yes,itrustthisfolder") else {
                return a;
            };
            if e[..trust].contains("no,continuewithoutthesepermissions") {
                a.push(option(
                    "continue-without-permissions",
                    "No, continue without these permissions",
                ))
            } else if e[..trust].contains("no,exit") {
                if ![
                    "preapproves",
                    "pre-approves",
                    "headershelper",
                    "thesewillapplywithoutasking",
                    "director",
                ]
                .iter()
                .any(|k| e.contains(k))
                {
                    a.push(option("trust", "Yes, I trust this folder"));
                }
                a.push(option("exit", "No, exit"));
            }
        }
        ("claude", "plan-confirm") => {
            let numbered = rows
                .iter()
                .filter(|l| {
                    l.split_once('.')
                        .is_some_and(|(n, _)| n.parse::<u32>().is_ok())
                })
                .map(String::as_str)
                .collect::<Vec<_>>();
            if numbered
                == [
                    "1.yes,andauto-acceptedits",
                    "2.yes,andmanuallyapproveedits",
                    "3.no,keepplanning",
                ]
            {
                a = vec![
                    option("proceed-auto", "Yes, and auto-accept edits"),
                    option("proceed-manual", "Yes, and manually approve edits"),
                    option("keep-planning", "No, keep planning"),
                ];
            }
        }
        ("codex", "workspace-trust") if e.starts_with("folderaccess") => {
            if e.contains("openrestricted")
                || e.contains("openexistingtask")
                || !e.contains("trustthisfolder?")
                || !rows.iter().any(|l| l == "1.trustandcontinue")
            {
                return a;
            }
            a.push(option("trust", "Trust and continue"));
            for label in [
                "Quit",
                "Back to Agent Command Center",
                "Keep current directory",
            ] {
                if rows.contains(&format!("2.{}", squeeze(label))) {
                    a.push(option("decline", label));
                    break;
                }
            }
        }
        ("codex", "workspace-trust") => {
            if e.contains("doyoutrustthecontentsofthisdirectory?") {
                a = vec![
                    option("trust", "Yes, continue"),
                    option("decline", "No, quit"),
                ];
            } else {
                a = vec![
                    option("trust", "Yes, allow Codex to work in this folder"),
                    option("ask-every-time", "No, ask for approval every time"),
                ];
            }
        }
        ("codex", "hook-review")
            if !e.contains("trustinghooks...")
                && rows
                    .iter()
                    .any(|l| l.starts_with("3.continuewithouttrusting")) =>
        {
            a.push(option(
                "continue-without-hooks",
                "Continue without trusting (hooks won't run)",
            ))
        }
        ("cursor", "workspace-trust") => {
            a = vec![
                option("trust", "Trust this workspace and continue"),
                option("dismiss", "Dismiss without trusting"),
            ]
        }
        ("cursor", "mcp-approval") => {
            a = vec![
                option("approve", "Approve the MCP server"),
                option("dismiss", "Dismiss without approving"),
            ]
        }
        ("antigravity", "workspace-trust") => {
            a = vec![
                option("trust", "Trust this workspace"),
                option("dismiss", "Dismiss without trusting"),
            ]
        }
        ("claude", "permission-approval" | "mcp-approval") => {
            a = vec![
                option("approve", "Yes, proceed once"),
                option("deny", "Dismiss the request"),
            ]
        }
        ("codex", "permission-approval" | "mcp-approval") => {
            a = vec![
                option("approve", "Confirm the highlighted default (Yes, proceed)"),
                option("deny", "Dismiss the request"),
            ]
        }
        _ => (),
    }
    a
}

fn heading(provider: &str, line: &str) -> Option<&'static str> {
    let l = squeeze(line);
    let any = |words: &[&str]| words.iter().any(|s| l.contains(s));
    match provider {
        "grok"
            if line
                .trim()
                .strip_prefix("Grok Build approval ")
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()) =>
        {
            Some("permission-approval")
        }
        "claude"
            if any(&[
                "quicksafetycheck:isthisaproject",
                "doyoutrustthefilesinthisfolder?",
            ]) =>
        {
            Some("workspace-trust")
        }
        "claude" if l == "wouldyouliketoproceed?" => Some("plan-confirm"),
        "claude" if any(&["claudeneedsyourpermission", "doyouwanttoproceed?"]) => {
            Some("permission-approval")
        }
        "codex"
            if l == "folderaccess"
                || any(&[
                    "doyoutrustthecontentsofthisdirectory?",
                    "doyoutrustthecontentsofthisproject?",
                    "allowcodextoworkinthisfolder",
                    "allowcodextoworkinthisdirectory",
                ]) =>
        {
            Some("workspace-trust")
        }
        "codex" if l.contains("hooksneedreview") => Some("hook-review"),
        "codex"
            if any(&[
                "wouldyouliketorunthefollowingcommand?",
                "wouldyouliketoapplythefollowingchanges?",
                "codexneedsapproval",
                "codexneedspermission",
                "codexneedsyourapproval",
                "codexneedsyourpermission",
            ]) =>
        {
            Some("permission-approval")
        }
        "cursor" if any(&["workspacetrustrequired", "workspace-trust"]) => Some("workspace-trust"),
        "cursor" | "antigravity" if any(&["doyoutrustthefiles", "doyoutrustthecontents"]) => {
            Some("workspace-trust")
        }
        "cursor" if l.contains("mcpserverapprovalrequired") => Some("mcp-approval"),
        "cursor" if l.contains("buildthisplan") => Some("plan-confirm"),
        _ if any(&[
            "needsauthentication",
            "authenticationrequired",
            "pleaselogin",
            "pleasesignin",
            "notloggedin",
            "notsignedin",
        ]) =>
        {
            Some("login")
        }
        _ => None,
    }
}

pub(super) fn descriptor(provider: &str, tail: &str) -> Value {
    let plain = plain_terminal_text(tail);
    if let Some(dialog) = folder_dialog(provider, &plain) {
        let options = if dialog.selected_trust.is_none() {
            vec![]
        } else if provider == "claude" {
            vec![
                option("trust", "Yes, I trust this folder"),
                option("exit", dialog.decline),
            ]
        } else {
            vec![
                option("trust", "Trust and continue"),
                option("decline", dialog.decline),
            ]
        };
        return descriptor_value(provider, "workspace-trust", &dialog.evidence, options);
    }
    if provider == "antigravity"
        && let Some((_, dialog, yes, no)) = antigravity_review(&plain)
    {
        let evidence = plain_terminal_lines(dialog).join("\n");
        return descriptor_value(
            provider,
            "permission-approval",
            &evidence,
            vec![option("approve", yes), option("deny", no)],
        );
    }
    let mut kind = "unknown";
    let mut evidence = plain_terminal_lines(&jsjson::utf16_slice(&plain, -900, None)).join("\n");
    let mut options = vec![];
    let mut rank = 0;
    for (offset, _) in
        std::iter::once((0, "")).chain(plain.match_indices('\n').map(|(i, s)| (i + 1, s)))
    {
        if offset < rank {
            continue;
        }
        let rest = &plain[offset..];
        let line = rest.lines().next().unwrap_or_default();
        let Some(k) = heading(provider, line) else {
            continue;
        };
        let folder = provider == "codex" && squeeze(line) == "folderaccess";
        let bounded = folder
            || k == "hook-review"
            || k == "workspace-trust" && matches!(provider, "claude" | "codex");
        let window = jsjson::utf16_slice(rest, 0, Some(if bounded { 1600 } else { 900 }));
        let mut end = None;
        let mut pos = 0;
        if bounded {
            for l in window.split_inclusive('\n') {
                pos += l.len();
                let s = squeeze(l);
                if (folder
                    && s.starts_with("entercontinue")
                    && ["escquit", "escback", "esccancel"]
                        .iter()
                        .any(|v| s.ends_with(v)))
                    || (!folder
                        && (s.starts_with("entertoconfirm")
                            || s.ends_with("againtoexit")
                            || s.starts_with("pressentertocontinue")
                            || s.contains("enterconfirm") && s.contains("escskip")
                            || s.contains("pressentertoconfirmoresctogoback")))
                {
                    end = Some(pos);
                    if !folder {
                        break;
                    }
                }
            }
        }
        if folder && end.is_none() {
            continue;
        }
        rank = offset + end.unwrap_or_default();
        let dialog = &window[..end.unwrap_or(window.len())];
        let before = jsjson::utf16_slice(&plain[..offset], -600, None);
        let prefix = if k == "workspace-trust" {
            before
                .lines()
                .rev()
                .find(|line| match provider {
                    "claude" => squeeze(line).contains("accessingworkspace"),
                    "codex" if !folder => squeeze(line).contains("youarein"),
                    _ => false,
                })
                .and_then(|line| before.rfind(line))
                .map(|at| &before[at..])
                .unwrap_or_default()
        } else {
            ""
        };
        evidence = plain_terminal_lines(&format!("{prefix}{dialog}")).join("\n");
        kind = if k == "permission-approval"
            && (evidence
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|w| w.eq_ignore_ascii_case("mcp"))
                || evidence.to_ascii_lowercase().contains("cyberdeck_"))
        {
            "mcp-approval"
        } else {
            k
        };
        options = answers(provider, kind, dialog);
    }
    descriptor_value(provider, kind, &evidence, options)
}

fn descriptor_value(provider: &str, kind: &str, evidence: &str, options: Vec<Value>) -> Value {
    let hash = hex::encode(Sha256::digest(format!("{provider}\0{kind}\0{evidence}")));
    json!({"provider":provider,"kind":kind,"fingerprint":&hash[..16],"evidence":jsjson::utf16_slice(evidence,0,Some(1000)),"answers":options})
}
