//! Report-only worker gateway. The host listener is opt-in. The same admission
//! and dispatch functions serve memory fixtures and the loopback transport.
mod http;
use super::contract::{RegistryError, Result, Task};
use crate::jsjson;
use indexmap::IndexMap;
use parking_lot::RwLock;
use rand::{TryRngCore, rngs::OsRng};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const REQUEST_TIMEOUT_MS: u64 = 10_000;
pub const HEADERS_TIMEOUT_MS: u64 = 5_000;
pub const MAX_CONNECTIONS: usize = 16;
pub const BODY_LIMIT: usize = 64 * 1024;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayBinding {
    pub worker_id: String,
    pub execution_id: String,
    pub generation: u64,
}
struct Grant {
    binding: GatewayBinding,
    digest: [u8; 32],
}
#[derive(Default)]
pub struct WorkerGateway {
    grants: RwLock<IndexMap<String, Grant>>,
    listener: tokio::sync::Mutex<Option<http::Running>>,
}
struct Permit {
    binding: GatewayBinding,
    digest: [u8; 32],
}
type Response = (u16, Value);
pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub origin: Option<&'a str>,
    pub content_type: Option<&'a str>,
    pub authorization: Option<&'a str>,
    pub body: &'a [u8],
}
pub trait ReportChannel: Send + Sync {
    fn active(&self, binding: &GatewayBinding) -> bool;
    fn submit(&self, input: Value) -> Task<'_, Value>;
}
fn response(status: u16, code: &str) -> (u16, Value) {
    (status, json!({"code":code}))
}
fn equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter()
        .zip(b)
        .fold(0u8, |d, (a, b)| d | std::hint::black_box(a ^ b))
        == 0
}
impl WorkerGateway {
    pub fn issue(&self, binding: GatewayBinding) -> Result<String> {
        let mut bytes = [0; 32];
        OsRng
            .try_fill_bytes(&mut bytes)
            .map_err(|e| RegistryError::new("GATEWAY_REQUEST_FAILED", e.to_string()))?;
        let token = hex::encode(bytes);
        let digest = Sha256::digest(token.as_bytes()).into();
        self.grants
            .write()
            .insert(binding.execution_id.clone(), Grant { binding, digest });
        Ok(token)
    }
    pub fn revoke(&self, execution_id: &str) {
        self.grants.write().shift_remove(execution_id);
    }
    pub async fn handle(&self, request: Request<'_>, events: &dyn ReportChannel) -> Response {
        let permit = match self.authorize(&request, events) {
            Ok(permit) => permit,
            Err(reply) => return reply,
        };
        self.dispatch(permit, request.body, events).await
    }
    fn authorize(
        &self,
        request: &Request<'_>,
        events: &dyn ReportChannel,
    ) -> std::result::Result<Permit, Response> {
        let ready = request.method == "GET" && request.url == "/v1/ready";
        if request.origin.is_some()
            || !ready
                && (request.method != "POST"
                    || request.url != "/v1/report"
                    || request.content_type != Some("application/json"))
        {
            return Err(response(404, "GATEWAY_METHOD_REFUSED"));
        }
        let bearer = request
            .authorization
            .and_then(|s| s.strip_prefix("Bearer "))
            .filter(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
            .unwrap_or("");
        let digest = Sha256::digest(bearer.as_bytes()).into();
        let binding = self
            .grants
            .read()
            .values()
            .find(|g| equal(&g.digest, &digest))
            .map(|g| g.binding.clone());
        let Some(binding) = binding else {
            return Err(response(401, "GATEWAY_UNAUTHORIZED"));
        };
        let active = events.active(&binding);
        if ready {
            return Err(if active {
                response(200, "GATEWAY_READY")
            } else {
                response(409, "GATEWAY_NOT_READY")
            });
        }
        if !active {
            return Err(response(401, "GATEWAY_UNAUTHORIZED"));
        }
        Ok(Permit { binding, digest })
    }
    async fn dispatch(&self, permit: Permit, body: &[u8], events: &dyn ReportChannel) -> Response {
        let Permit { binding, digest } = permit;
        if body.len() > BODY_LIMIT {
            return response(413, "GATEWAY_BODY_LIMIT");
        }
        let failed = || response(400, "GATEWAY_REQUEST_FAILED");
        let Some(input) = jsjson::parse(&String::from_utf8_lossy(body))
            .ok()
            .and_then(validate)
        else {
            return failed();
        };
        if input["workerId"] != binding.worker_id
            || input.get("eventId").is_none()
            || !events.active(&binding)
            || !self
                .grants
                .read()
                .get(&binding.execution_id)
                .is_some_and(|g| equal(&g.digest, &digest))
        {
            return response(403, "GATEWAY_SCOPE_REFUSED");
        }
        // The channel verifies current execution ownership. The submit facade authenticates the lease.
        match events.submit(input).await {
            Ok(result) => (200, result),
            Err(_) => failed(),
        }
    }
}
impl super::exec::RuntimeOptions {
    /// Bind the executor report channel before opening its listener. A dropped
    /// registry cannot authorize reports through a retained executor callback.
    pub fn bind_worker_reports(&mut self, methods: &mut crate::server::MethodRegistry) {
        use crate::{methods::leases::workers, projection::context::ReadContext, server::writers};
        use std::sync::Arc;
        let shared = methods.reads(Arc::new(ReadContext {
            state_dir: self.state_directory.clone(),
        }));
        let weak = Arc::downgrade(&shared);
        self.submit = Some(Arc::new(move |request| {
            let weak = weak.clone();
            Box::pin(async move {
                writers::spawn(move || {
                    let shared = weak.upgrade().ok_or_else(|| {
                        RegistryError::new("GATEWAY_SCOPE_REFUSED", "Broker unavailable")
                    })?;
                    workers::submit(shared, request)
                        .map_err(|e| RegistryError::new("GATEWAY_SCOPE_REFUSED", e.message))
                })
                .await
                .map_err(|e| RegistryError::new("INTERNAL_ERROR", e.to_string()))?
            })
        }));
    }
}
impl super::exec::BrokerExecutionRuntime {
    /// Compose the existing executor, report facade and attempt renewals.
    pub async fn open_with_workers(
        mut options: super::exec::RuntimeOptions,
        methods: &mut crate::server::MethodRegistry,
    ) -> Result<std::sync::Arc<Self>> {
        let feed = methods
            .feed
            .clone()
            .ok_or_else(|| RegistryError::new("INTERNAL_ERROR", "Worker feed unavailable"))?;
        options.bind_worker_reports(methods);
        let runtime = Self::open(options).await?;
        crate::methods::leases::workers::bind_execution(&feed, &runtime);
        Ok(runtime)
    }
}
fn validate(mut v: Value) -> Option<Value> {
    let obj = v.as_object_mut()?;
    let fields = [
        "workerId",
        "eventId",
        "kind",
        "severity",
        "interventionRequired",
        "summary",
        "structuredFacts",
        "evidenceRefs",
        "changedAssumptions",
        "recommendedAction",
        "continuation",
        "checkpointCorrelationId",
    ];
    if obj.keys().any(|key| !fields.contains(&key.as_str())) {
        return None;
    }
    let mut result = json!({});
    for field in fields {
        let val = obj.remove(field).or_else(|| match field {
            "severity" => Some(json!("info")),
            "continuation" => Some(json!("continuing")),
            "interventionRequired" => Some(json!(false)),
            "evidenceRefs" | "changedAssumptions" => Some(json!([])),
            _ => None,
        });
        let Some(val) = val else {
            if matches!(field, "workerId" | "kind" | "summary") {
                return None;
            }
            continue;
        };
        let ok = match field {
            "workerId" => {
                let s = val.as_str()?;
                let u = uuid::Uuid::try_parse(s).ok()?;
                s.len() == 36
                    && (u.is_nil()
                        || u.is_max()
                        || ((1..=8).contains(&u.get_version_num())
                            && u.get_variant() == uuid::Variant::RFC4122))
            }
            "kind" => matches!(
                val.as_str()?,
                "EXCEPTION" | "PROGRESS" | "CHECKPOINT" | "RISK" | "DECISION_REQUEST"
            ),
            "severity" => matches!(val.as_str()?, "info" | "warning" | "error" | "critical"),
            "continuation" => matches!(
                val.as_str()?,
                "continuing" | "blocked" | "paused" | "awaiting-response"
            ),
            "interventionRequired" => val.is_boolean(),
            "structuredFacts" => val.is_object(),
            "evidenceRefs" | "changedAssumptions" => val.as_array()?.iter().all(Value::is_string),
            "recommendedAction" => val.is_string(),
            "summary" => !val.as_str()?.is_empty(),
            "checkpointCorrelationId" | "eventId" => {
                let text = if field == "eventId" {
                    val.as_str()?.trim()
                } else {
                    val.as_str()?
                };
                if !(1..=256).contains(&jsjson::utf16_len(text)) {
                    return None;
                }
                result[field] = text.into();
                continue;
            }
            _ => false,
        };
        if !ok {
            return None;
        }
        result[field] = val;
    }
    Some(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Reports;
    impl ReportChannel for Reports {
        fn active(&self, b: &GatewayBinding) -> bool {
            b.generation == 4
        }
        fn submit(&self, v: Value) -> Task<'_, Value> {
            Box::pin(async move { Ok(v) })
        }
    }
    #[tokio::test]
    async fn scoped_reports_revoke_and_limits() {
        let g = WorkerGateway::default();
        let id = uuid::Uuid::new_v4().to_string();
        let binding = GatewayBinding {
            worker_id: id.clone(),
            execution_id: "execution".into(),
            generation: 4,
        };
        let auth = format!("Bearer {}", g.issue(binding.clone()).unwrap());
        let body = jsjson::to_vec(
            &json!({"workerId":id,"eventId":" a ","kind":"PROGRESS","summary":"ok"}),
        )
        .unwrap();
        let req = || Request {
            method: "POST",
            url: "/v1/report",
            origin: None,
            content_type: Some("application/json"),
            authorization: Some(&auth),
            body: &body,
        };
        assert_eq!(g.handle(req(), &Reports).await.1["eventId"], "a");
        assert_eq!(
            g.handle(
                Request {
                    origin: Some("x"),
                    ..req()
                },
                &Reports
            )
            .await
            .0,
            404
        );
        assert_eq!(
            g.handle(
                Request {
                    body: &vec![0; 65537],
                    ..req()
                },
                &Reports
            )
            .await
            .0,
            413
        );
        assert_eq!(
            g.handle(
                Request {
                    body: b"{}",
                    ..req()
                },
                &Reports
            )
            .await
            .0,
            400
        );
        let other = jsjson::to_vec(&json!({
            "workerId":uuid::Uuid::new_v4().to_string(),
            "eventId":"a","kind":"PROGRESS","summary":"ok"
        }))
        .unwrap();
        assert_eq!(
            g.handle(
                Request {
                    body: &other,
                    ..req()
                },
                &Reports
            )
            .await
            .0,
            403
        );
        g.revoke(&binding.execution_id);
        assert_eq!(g.handle(req(), &Reports).await.0, 401);
    }
}
