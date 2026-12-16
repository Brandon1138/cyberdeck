use super::*;
use crate::jsjson;
use serde_json::json;

#[test]
fn typescript_golden_guards_keys_and_transitions() {
    let v = jsjson::parse(include_str!("../../../tests/oracles/rt-spine/input.json")).unwrap();
    let cases = v["gates"].as_array().unwrap();
    for (n, result) in cases.iter().enumerate() {
        let gate = DeliveryGate {
            active: n & 1 == 0,
            modal: n & 2 != 0,
            occupied: n & 4 != 0,
            launch: n & 8 != 0,
            rendered: n & 16 != 0,
            retiring: n & 32 != 0,
            retirement_failed: n & 64 != 0,
            ..Default::default()
        };
        assert_eq!(gate.hold(), result.as_str());
    }
    for case in v["details"].as_array().unwrap() {
        let hold = case[0].as_str().unwrap();
        assert_eq!(delivery_detail(hold), case[1]);
        assert_eq!(delivery_hold_failed(hold), case[2]);
    }
    for case in v["keys"].as_array().unwrap() {
        let key = modal_answer_key_sequence(
            case[0].as_str().unwrap(),
            case[1].as_str().unwrap(),
            case[2].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(hex::encode(key), case[3]);
    }
    assert!(modal_answer_key_sequence("codex", "hook-review", "trust-hooks").is_none());
    for case in v["matching"].as_array().unwrap() {
        let message = case["message"].as_str().unwrap();
        let content = normalized_head(case["content"].as_str().unwrap());
        let head = normalized_head(message);
        assert_eq!(head, case["head"]);
        assert_eq!(
            composer_holds_message(&content, &head, jsjson::utf16_len(message)),
            case["matches"]
        );
    }
    for case in v["transitions"].as_array().unwrap() {
        let mut r = WorkerInputRetirement::default();
        r.restore(
            "id",
            &json!({"completedTurns":1,"instructionTargets":v["restored"]}),
        );
        let name = |s: &Value| {
            [
                "rendered",
                "submitted",
                "acknowledged",
                "cancelled",
                "completed",
                "undelivered",
                "abandon",
            ]
            .into_iter()
            .find(|&x| s == x)
            .unwrap()
        };
        r.rendered[0].state = name(&case["state"]);
        assert!(r.rendered[0].message_head.is_none());
        let step = name(&case["step"]);
        let updates = if step == "abandon" {
            r.settle("id", 2, true, None)
        } else {
            r.advance("id", step, Some(2))
        };
        assert_eq!(
            json!(updates.iter().map(|u| &u.state).collect::<Vec<_>>()),
            case["got"]
        );
        assert_eq!(r.rendered.len(), case["remaining"]);
    }
}

#[test]
fn target_cap_recovery_and_cancel_identity() {
    let mut r = WorkerInputRetirement::default();
    for i in 1..=68 {
        r.remember(InstructionTurnTarget {
            expected_turn: i,
            instruction_id: i.to_string(),
            rendered_at: "t".into(),
        });
    }
    assert_eq!(r.snapshot().len(), 64);
    assert_eq!(r.snapshot()[0].expected_turn, 5);
    let cancel = r.pending(67)[0].cancellation(&json!({"id":"w","provider":"codex"}));
    assert_eq!(cancel.turns[0].transport, "broker-lifecycle");
    assert_eq!(cancel.turns[0].provider_turn_id, "broker-instruction:68");
    let ledger = json!({"completedTurns":69,"turns":[{"data":{"turnNumber":68,"outcome":"cancelled"}}],"instructionTargets":r.snapshot()});
    let updates = r.restore("w", &ledger);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].state, "cancelled");
    assert_eq!(updates[0].turn, Some(68));
    assert!(r.rendered.is_empty())
}
#[test]
fn safe_encodings_and_reserved_boundaries() {
    assert_eq!(
        encode_prompt("codex", "\x1b[200~a\x1b[201~"),
        "\x1b[200~a\x1b[201~\x1b[13u"
    );
    assert_eq!(encode_prompt("claude", "text"), "text\x1b[13u");
    assert_eq!(encode_prompt("antigravity", "text"), "text\r");
    let mut gate = DeliveryGate {
        active: true,
        native_available: true,
        starting: true,
        ..Default::default()
    };
    assert_eq!(gate.hold(), Some("native-evidence-unavailable"));
    gate.deferred = 1;
    assert_eq!(gate.hold(), Some("completion-evidence-pending"));
    gate.commit_poisoned = Some(true);
    assert_eq!(gate.hold(), Some("completion-commit-failed"));
    assert_eq!(
        InstructionDelivery::held(gate.hold().unwrap()).state,
        "undelivered"
    );
}
