use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct Channel {
    inactive: AtomicBool,
    count: AtomicUsize,
}
impl ReportChannel for Channel {
    fn active(&self, b: &GatewayBinding) -> bool {
        b.generation == 7 && !self.inactive.load(Ordering::SeqCst)
    }
    fn submit(&self, v: Value) -> Task<'_, Value> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(json!({"code":"accepted","eventId":v["eventId"]})) })
    }
}
fn fixture() -> (Arc<WorkerGateway>, Arc<Channel>, String, String) {
    let gateway = Arc::new(WorkerGateway::default());
    let channel = Arc::new(Channel::default());
    let id = uuid::Uuid::new_v4().to_string();
    let token = gateway
        .issue(GatewayBinding {
            worker_id: id.clone(),
            execution_id: "fixture".into(),
            generation: 7,
        })
        .unwrap();
    let body =
        jsjson::to_vec(&json!({"workerId":id,"eventId":" test ","kind":"PROGRESS","summary":"ok"}))
            .unwrap();
    (gateway, channel, token, String::from_utf8(body).unwrap())
}
fn header(token: &str) -> String {
    format!(
        "POST /v1/report HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\n"
    )
}
fn ready(token: &str) -> String {
    format!("GET /v1/ready HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\r\n")
}
async fn ask(gateway: &WorkerGateway, channel: &Channel, request: &str) -> (u16, Value) {
    // All transport tests except the explicitly host-only check use memory streams.
    let (mut client, server) = tokio::io::duplex(8192);
    let talk = async {
        client.write_all(request.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.contains(&format!("Content-Length: {}", body.len())));
        let code = head.split(' ').nth(1).unwrap().parse().unwrap();
        (code, jsjson::parse(body).unwrap())
    };
    let (result, response) = tokio::join!(serve(server, gateway, channel), talk);
    result.unwrap();
    response
}

#[tokio::test]
async fn bounded_http_reports_ready_and_revoke() {
    let (gateway, channel, token, body) = fixture();
    let send = async |req: &str| ask(&gateway, &channel, req).await;
    assert_eq!(send(&ready(&token)).await, response(200, "GATEWAY_READY"));
    let headers = header(&token);
    let report = format!("{headers}Content-Length: {}\r\n\r\n{body}", body.len());
    let accepted = (200, json!({"code":"accepted","eventId":"test"}));
    assert_eq!(send(&report).await, accepted);
    let (a, b) = body.split_at(7);
    let chunked = format!(
        "{headers}Transfer-Encoding: chunked\r\n\r\n7\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
        b.len()
    );
    assert_eq!(send(&chunked).await, accepted);
    assert_eq!(
        send(&format!("{headers}Content-Length: 65537\r\n\r\n"))
            .await
            .0,
        413
    );
    assert_eq!(
        send(&format!(
            "{headers}Transfer-Encoding: chunked\r\n\r\n10001\r\n"
        ))
        .await
        .0,
        413
    );
    assert_eq!(
        send(&format!(
            "{headers}Content-Length: 8\r\nTransfer-Encoding: chunked\r\n\r\n"
        ))
        .await
        .0,
        400
    );
    assert_eq!(
        send(&format!("{headers}Authorization: Bearer bad\r\n\r\n"))
            .await
            .0,
        400
    );
    assert_eq!(
        send(&format!("{headers}Origin: https://example.invalid\r\n\r\n"))
            .await
            .0,
        404
    );
    assert_eq!(
        send(&report.replace("/v1/report", "/operator/handoff"))
            .await
            .0,
        404
    );
    channel.inactive.store(true, Ordering::SeqCst);
    assert_eq!(
        send(&ready(&token)).await,
        response(409, "GATEWAY_NOT_READY")
    );
    assert_eq!(send(&report).await.0, 401);
    channel.inactive.store(false, Ordering::SeqCst);
    gateway.revoke("fixture");
    assert_eq!(send(&report).await.0, 401);
    assert_eq!(channel.count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn revoked_while_reading_body_cannot_submit() {
    let (gateway, channel, token, body) = fixture();
    let headers = format!(
        "{}Expect: 100-continue\r\nContent-Length: {}\r\n\r\n",
        header(&token),
        body.len()
    );
    let (mut client, server) = tokio::io::duplex(2048);
    let talk = async {
        client.write_all(headers.as_bytes()).await.unwrap();
        let mut interim = [0u8; 25];
        client.read_exact(&mut interim).await.unwrap();
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
        gateway.revoke("fixture");
        client.write_all(body.as_bytes()).await.unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 403"));
    };
    let (result, ()) = tokio::join!(serve(server, &gateway, channel.as_ref()), talk);
    result.unwrap();
    assert_eq!(channel.count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn socket_worker_gateway_loopback() {
    let (gateway, channel, token, body) = fixture();
    let port = gateway.listen(channel.clone()).await.unwrap();
    let mut client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let report = format!(
        "{}Content-Length: {}\r\n\r\n{body}",
        header(&token),
        body.len()
    );
    client.write_all(report.as_bytes()).await.unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"));
    assert_eq!(channel.count.load(Ordering::SeqCst), 1);
    gateway.close().await;
    assert_eq!(ask(&gateway, &channel, &ready(&token)).await.0, 401);
}
