use bytes::BytesMut;
use cyberdeck_broker::protocol::{ClientFrame, JsonlDecoder, RpcError, ServerFrame, encode_frame};
use serde::Deserialize;
use serde_json::json;
use tokio_util::codec::Decoder;

#[derive(Deserialize)]
struct Golden {
    line: String,
    expected: String,
}

// Each expected byte string is encodeFrame(new JsonlDecoder(ClientFrameSchema)
// .push(Buffer.from(line + "\n"))[0]) from Node 24, starting with tests/protocol/jsonl.test.ts.
#[test]
fn typescript_golden_lines_even_split_inside_utf8() {
    let goldens: Vec<Golden> =
        serde_json::from_str(include_str!("fixtures/client-frames.json")).unwrap();
    let mut decoder = JsonlDecoder::default();
    let mut pending = BytesMut::new();
    let mut differences = Vec::new();
    for Golden { line, expected } in goldens {
        for byte in line.as_bytes() {
            pending.extend_from_slice(&[*byte]);
            assert!(decoder.decode(&mut pending).unwrap().is_none());
        }
        pending.extend_from_slice(b"\n");
        let bytes = match decoder.decode(&mut pending).unwrap().unwrap() {
            Ok(frame) => encode_frame(&frame).unwrap(),
            Err(error) => encode_frame(&ServerFrame::ProtocolError(error)).unwrap(),
        };
        let actual = String::from_utf8(bytes).unwrap();
        if actual != expected {
            differences.push(format!("{line:?}: expected {expected}  actual {actual}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn ignores_empty_lines_and_incomplete_eof_recovers_after_invalid_lines() {
    let mut decoder = JsonlDecoder::default();
    let mut bytes = BytesMut::from(
        &b"\nnot-json\n\n{\"type\":\"request\",\"id\":2,\"method\":\"a\xffb\",\"params\":{}}\r\n{}"
            [..],
    );
    let first = decoder.decode(&mut bytes).unwrap().unwrap().unwrap_err();
    assert_eq!(first.code, "INVALID_FRAME");
    let second = decoder.decode_eof(&mut bytes).unwrap().unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(second).unwrap()["method"],
        "a\u{fffd}b"
    );
    assert!(decoder.decode_eof(&mut bytes).unwrap().is_none());
    assert!(bytes.is_empty());
}

#[test]
fn accepts_a_string_beyond_32_mib_and_releases_the_completed_buffer() {
    let mut decoder = JsonlDecoder::default();
    let mut pending =
        BytesMut::from(&br#"{"type":"request","id":1,"method":"broker.status","params":""#[..]);
    let size = 32 * 1024 * 1024;
    pending.resize(pending.len() + size, b'x');
    assert!(decoder.decode(&mut pending).unwrap().is_none());
    pending.extend_from_slice(
        b"\"}\n{\"type\":\"request\",\"id\":2,\"method\":\"a\",\"params\":null}\n",
    );
    let ClientFrame::Request(request) = decoder.decode(&mut pending).unwrap().unwrap().unwrap()
    else {
        panic!("missing large request");
    };
    assert_eq!(request.id, 1);
    assert_eq!(request.params.get().len(), size + 2);
    assert!(pending.capacity() <= 64 * 1024);
    assert!(decoder.decode(&mut pending).unwrap().unwrap().is_ok());
    assert!(pending.is_empty());
}

#[test]
fn response_numbers_match_node_24() {
    let expected: Vec<String> =
        serde_json::from_str(include_str!("fixtures/server-numbers.json")).unwrap();
    let values = [
        1000000000000000.2,
        123456789012345.12,
        -0.0,
        1e-7,
        1e-6,
        1e20,
        1e21,
        f64::MAX,
        f64::from_bits(1),
    ];
    assert_eq!(expected.len(), values.len());
    for (n, line) in values.into_iter().zip(expected) {
        let response = ServerFrame::Response {
            id: 1,
            outcome: Ok(json!({"n": n})),
        };
        assert_eq!(encode_frame(&response).unwrap(), line.as_bytes());
    }
}

#[test]
fn server_frames_keep_typescript_field_order_and_spelling() {
    let session_id = "a001f009-b250-497d-8891-37079cf2d65a";
    let cases = [
        (
            ServerFrame::FleetInvalidated,
            json!({"type":"fleet-invalidated"}),
        ),
        (
            ServerFrame::Response {
                id: 8,
                outcome: Ok(json!(null)),
            },
            json!({"type":"response","id":8,"ok":true,"result":null}),
        ),
        (
            ServerFrame::Response {
                id: 9,
                outcome: Err(RpcError::new(
                    "METHOD_NOT_FOUND",
                    "Unknown method constructor",
                )),
            },
            json!({"type":"response","id":9,"ok":false,"error":{"code":"METHOD_NOT_FOUND","message":"Unknown method constructor"}}),
        ),
        (
            ServerFrame::Output {
                session_id: session_id.into(),
                data: "aGVsbG8=".into(),
            },
            json!({"type":"output","sessionId":session_id,"data":"aGVsbG8="}),
        ),
        (
            ServerFrame::SessionEnded {
                session_id: session_id.into(),
                exit_code: -1,
            },
            json!({"type":"session-ended","sessionId":session_id,"exitCode":-1}),
        ),
        (
            ServerFrame::SessionFailed {
                session_id: session_id.into(),
                code: "OFFLINE".into(),
                message: "Failed".into(),
            },
            json!({"type":"session-failed","sessionId":session_id,"code":"OFFLINE","message":"Failed"}),
        ),
        (
            ServerFrame::Event {
                event: json!({"id":session_id}),
            },
            json!({"type":"event","event":{"id":session_id}}),
        ),
        (
            ServerFrame::LocalWorkerTelemetry {
                snapshot: json!({"version":1}),
            },
            json!({"type":"local-worker-telemetry","snapshot":{"version":1}}),
        ),
    ];
    for (frame, expected) in cases {
        assert_eq!(
            encode_frame(&frame).unwrap(),
            format!("{expected}\n").as_bytes()
        );
    }
}
