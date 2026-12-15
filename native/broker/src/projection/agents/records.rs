//! Zod snapshots for records outside R2's store inventory. Only committed
//! journal lines enter the projections. See schemas_match_ts for regeneration.
use super::*;
use std::sync::LazyLock;
use uuid::{Uuid, Variant};
static SCHEMAS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("records.json")).expect("compiled record schemas")
});

pub(super) fn uuid(s: &str) -> bool {
    s.len() == 36
        && Uuid::parse_str(s).is_ok_and(|id| {
            id.is_nil()
                || s == "ffffffff-ffff-ffff-ffff-ffffffffffff"
                || (id.get_variant() == Variant::RFC4122 && (1..=8).contains(&id.get_version_num()))
        })
}

pub(super) fn parse(name: &str, v: &Value) -> MethodResult {
    norm(&SCHEMAS[name], v, "", name)
        .ok_or_else(|| RpcError::new("STORE_CORRUPT", format!("Invalid {name} record")))
}

fn norm(s: &Value, v: &Value, key: &str, record: &str) -> Option<Value> {
    if let Some(alts) = s.get("oneOf").or_else(|| s.get("anyOf")) {
        return array(alts)
            .iter()
            .find_map(|schema| norm(schema, v, key, record));
    }
    if s.get("const").is_some_and(|c| c != v)
        || s.get("enum").is_some_and(|items| !array(items).contains(v))
    {
        return None;
    }
    match text(&s["type"]) {
        "object" => {
            let input = v.as_object()?;
            let props = s["properties"].as_object()?;
            if s["additionalProperties"] == false && input.keys().any(|k| !props.contains_key(k)) {
                return None;
            }
            let mut out = json!({});
            for (name, field) in props {
                if let Some(child) = v.get(name).or_else(|| field.get("default")) {
                    out[name] = norm(field, child, name, record)?;
                } else if array(&s["required"]).iter().any(|k| k == name) {
                    return None;
                }
            }
            Some(out)
        }
        "array" => {
            let a = v.as_array()?;
            if a.len() < (num(&s["minItems"]) as usize)
                || s["maxItems"].as_u64().is_some_and(|n| a.len() > n as usize)
            {
                return None;
            }
            Some(Value::Array(
                a.iter()
                    .map(|item| norm(&s["items"], item, key, record))
                    .collect::<Option<_>>()?,
            ))
        }
        "string" => {
            let mut raw = v.as_str()?;
            if matches!(record, "card" | "report")
                || matches!(record, "run" | "message") && matches!(key, "name" | "text")
            {
                raw = raw.trim()
            }
            let len = raw.encode_utf16().count() as u64;
            if len < num(&s["minLength"]) || s["maxLength"].as_u64().is_some_and(|max| len > max) {
                return None;
            }
            if record != "report" && matches!(key, "cwd" | "path") && !raw.starts_with('/')
                || key == "executor" && raw != "host"
            {
                return None;
            }
            match text(&s["format"]) {
                "uuid" if !uuid(raw) => return None,
                "date-time"
                    if !raw.ends_with('Z') || OffsetDateTime::parse(raw, &Rfc3339).is_err() =>
                {
                    return None;
                }
                _ => {}
            }
            match text(&s["pattern"]) {
                "^[a-z][a-z0-9-]*$"
                    if !raw.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                        || !raw
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') =>
                {
                    return None;
                }
                "^[a-f0-9]{64}$"
                    if raw.len() != 64
                        || !raw
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
                {
                    return None;
                }
                _ => {}
            }
            Some(json!(raw))
        }
        "integer" | "number" => {
            let n = v.as_f64()?;
            if s["minimum"].as_f64().is_some_and(|min| n < min)
                || s["exclusiveMinimum"].as_f64().is_some_and(|min| n <= min)
                || s["maximum"].as_f64().is_some_and(|max| n > max)
            {
                return None;
            }
            if s["type"] == "integer" {
                (n.fract() == 0.0).then(|| json!(n as i64))
            } else {
                Some(v.clone())
            }
        }
        "boolean" if v.is_boolean() => Some(v.clone()),
        _ => None,
    }
}

pub(super) fn replay(
    path: &Path,
    name: &str,
    mut visit: impl FnMut(Value, usize) -> Result<()>,
) -> Result<()> {
    let mut error = None;
    let read = store::complete_jsonl_lines(path, |line, n| {
        let mut process = || {
            if line.trim().is_empty() {
                return if name == "job" {
                    Err(RpcError::new(
                        "STORE_CORRUPT",
                        format!("Blank record at line {n}"),
                    ))
                } else {
                    Ok(())
                };
            }
            let raw = serde_json::from_str::<Value>(line).map_err(|e| {
                RpcError::new("STORE_CORRUPT", format!("Invalid JSON at line {n}: {e}"))
            })?;
            if name == "job" {
                version(&raw, n)?
            }
            let row = parse(name, &raw)
                .map_err(|e| RpcError::new(e.code, format!("{} at line {n}", e.message)))?;
            if name == "job" {
                versions(&row, n)?
            }
            visit(row, n)
        };
        process().map_err(|e| {
            error = Some(e);
            store::StoreError::Invalid("STORE_CORRUPT")
        })
    });
    read.map(|_| ())
        .map_err(|e| error.unwrap_or_else(|| store_error(e)))
}
fn version(v: &Value, n: usize) -> Result<()> {
    if let Some(ver) = v["schemaVersion"].as_f64()
        && ver != 1.0
    {
        return Err(RpcError::new(
            "SCHEMA_VERSION_UNSUPPORTED",
            format!("Unsupported schema version {ver} at line {n}"),
        ));
    }
    Ok(())
}
fn versions(v: &Value, n: usize) -> Result<()> {
    version(v, n)?;
    match v {
        Value::Array(a) => a.iter().try_for_each(|v| versions(v, n)),
        Value::Object(o) => o.values().try_for_each(|v| versions(v, n)),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires installed TS dependencies"]
fn schemas_match_ts() {
    let result=std::process::Command::new("node").current_dir(concat!(env!("CARGO_MANIFEST_DIR"),"/../.."))
        .args(["--import","tsx","--input-type=module","-e",r#"
import {z} from 'zod';
import {JobRecordSchema as record} from './src/domain/job.ts';
import {ReportBackRecordSchema} from './src/control-plane/job-control-plane.ts';
import {UsageReportSchema} from './src/domain/usage.ts';
import {WorkflowRunSchema as run,WorkflowMessageSchema as message} from './src/domain/workflow.ts';
import {StrigoiPacketSchema as packet,StrigoiSourceRefSchema as source,StrigoiArtifactRefSchema as ref} from './src/domain/strigoi.ts';
import {ArtifactDescriptorSchema as descriptor} from './src/domain/artifact.ts';
import {schemaVersionField as schemaVersion} from './src/domain/control-plane.ts';
const job=z.object({schemaVersion,recordType:z.literal("job.snapshot"),eventId:z.uuid(),persistedAt:z.iso.datetime(),
state:z.object({record,idempotencyKey:z.string().min(1),parentSessionId:z.uuid().optional(),usage:UsageReportSchema.optional(),reportBack:ReportBackRecordSchema.optional()})});
const page=z.object({sources:z.array(source).min(1).max(64),next:ref.optional()}).strict();
const child=z.object({ref,count:z.number().int().positive()}).strict();
const node=z.union([z.object({page:ref,offset:z.number().int().nonnegative()}).strict(),z.object({left:child,right:child}).strict()]);
import {ScoutReportSchema as report} from './src/domain/worker-profile.ts';
import {ScoutDecisionCardSchema as card} from './src/domain/scout-output.ts';
const schemas={job,run,message,packet,page,node,descriptor,source,report,card};
console.log('{\n'+Object.entries(schemas).map(([k,v])=>JSON.stringify(k)+':'+JSON.stringify(z.toJSONSchema(v,{io:'input'}),function(key,v){
if(key==='$schema'||key==='pattern'&&['date-time','uuid'].includes(this.format))return;
return v})).join(',\n')+'\n}');
"#]).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        include_str!("records.json")
    );
}
