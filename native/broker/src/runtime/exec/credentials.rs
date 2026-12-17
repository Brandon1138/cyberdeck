//! Explicit, operator-selected sources only. Never copy refresh material or
//! propagate provider input, parser diagnostics or command output in errors.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
};
const UNAVAILABLE: &str = "CONTAINER_SUBSCRIPTION_CREDENTIAL_UNAVAILABLE";

pub fn read_private_credential(path: &Path) -> Result<String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file()
        || m.len() > 65536
        || m.mode() & 0o077 != 0
        || m.uid() != nix::unistd::getuid().as_raw()
    {
        return Err(err("CONTAINER_CREDENTIAL_FILE_NOT_PRIVATE"));
    }
    let mut body = Vec::new();
    f.take(65537).read_to_end(&mut body)?;
    if body.len() > 65536 {
        return Err(err("CONTAINER_CREDENTIAL_FILE_NOT_PRIVATE"));
    }
    Ok(String::from_utf8_lossy(&body).trim().to_owned())
}
fn token(s: &str) -> Result<&str> {
    if s.is_empty() || jsjson::utf16_len(s) > 32768 {
        return Err(err(UNAVAILABLE));
    }
    Ok(s)
}
pub fn resolve_container_credential(
    runner: &dyn CommandRunner,
    provider: &str,
    auth: &Value,
    lifetime: i64,
    clock: i64,
) -> Result<Value> {
    let kind = text(&auth["kind"]);
    if kind != "api-key" && kind != format!("{provider}-subscription") {
        return Err(err("CONTAINER_AUTH_PROVIDER_MISMATCH"));
    }
    let file = |k: &str| {
        let path = Path::new(text(&auth[k]));
        if !path.is_absolute() {
            return Err(err(UNAVAILABLE));
        }
        read_private_credential(path).map_err(|e| {
            if e.code.starts_with("CONTAINER_") {
                e
            } else {
                err(UNAVAILABLE)
            }
        })
    };
    let fresh = |expires: f64| {
        if !expires.is_finite() || expires <= (clock + lifetime + 60000) as f64 {
            return Err(err("CONTAINER_SUBSCRIPTION_LOGIN_EXPIRED"));
        }
        Ok(())
    };
    let login = |s: &str| parse(s).map_err(|_| err(UNAVAILABLE));
    match kind {
        "api-key" => Ok(json!({"provider":provider,"kind":kind,"apiKey":token(&file("file")?)?})),
        "claude-subscription" => {
            if auth.get("tokenFile").is_some() == auth.get("keychainService").is_some() {
                return Err(err(UNAVAILABLE));
            }
            if auth.get("tokenFile").is_some() {
                let key = file("tokenFile")?;
                if !token(&key)?.starts_with("sk-ant-oat") {
                    return Err(err("CONTAINER_SUBSCRIPTION_CREDENTIAL_INVALID"));
                }
                return Ok(json!({"provider":provider,"kind":kind,"oauthToken":key}));
            }
            if !cfg!(target_os = "macos") {
                return Err(err("CONTAINER_KEYCHAIN_UNAVAILABLE"));
            }
            let service = text(&auth["keychainService"]);
            if service.is_empty() {
                return Err(err(UNAVAILABLE));
            }
            let raw = runner
                .run(CommandRequest {
                    executable: "/usr/bin/security",
                    args: &["find-generic-password", "-s", service, "-w"],
                    cwd: ".",
                    env: None,
                    timeout_ms: 5000,
                    max_buffer: 65536,
                })
                .map_err(|_| err(UNAVAILABLE))?;
            let login = login(&raw)?;
            let info = &login["claudeAiOauth"];
            let access = token(text(&info["accessToken"]))?;
            let expires = info["expiresAt"]
                .as_f64()
                .filter(|n| *n > 0.)
                .ok_or_else(|| err(UNAVAILABLE))?;
            let scopes = info["scopes"]
                .as_array()
                .filter(|a| a.iter().all(Value::is_string))
                .ok_or_else(|| err(UNAVAILABLE))?;
            if text(&info["subscriptionType"]).is_empty() {
                return Err(err(UNAVAILABLE));
            }
            if !scopes.iter().any(|s| s == "user:inference") {
                return Err(err("CONTAINER_SUBSCRIPTION_CREDENTIAL_INVALID"));
            }
            fresh(expires)?;
            Ok(
                json!({"provider":provider,"kind":kind,"oauthToken":access,"expiresAt":info["expiresAt"]}),
            )
        }
        "codex-subscription" => {
            let login = login(&file("authFile")?)?;
            if !matches!(text(&login["auth_mode"]), "chatgpt" | "chatgptAuthTokens")
                || !login["OPENAI_API_KEY"].is_null()
            {
                return Err(err(UNAVAILABLE));
            }
            let t = &login["tokens"];
            let access = token(text(&t["access_token"]))?;
            let body = access.split('.').nth(1).ok_or_else(|| err(UNAVAILABLE))?;
            let data = URL_SAFE_NO_PAD
                .decode(body.trim_end_matches('='))
                .map_err(|_| err(UNAVAILABLE))?;
            let claims = jsjson::parse_slice(&data).map_err(|_| err(UNAVAILABLE))?;
            let expires = claims["exp"]
                .as_f64()
                .filter(|n| *n > 0.)
                .ok_or_else(|| err(UNAVAILABLE))?
                * 1000.;
            fresh(expires)?;
            Ok(
                json!({"provider":provider,"kind":kind,"expiresAt":jsjson::number(expires),"auth":{"auth_mode":"chatgptAuthTokens","OPENAI_API_KEY":null,
                "tokens":{"id_token":token(text(&t["id_token"]))?,"access_token":access,"account_id":token(text(&t["account_id"]))?,"refresh_token":""},"last_refresh":iso(clock)}}),
            )
        }
        _ => Err(err(UNAVAILABLE)),
    }
}
pub fn stage_container_credentials(
    root: &Path,
    id: &str,
    provider: &str,
    api_key: &str,
    reporting_token: &str,
) -> Result<PathBuf> {
    uuid(id)?;
    if api_key.is_empty() || !hex_id(reporting_token, 64) {
        return Err(err("CONTAINER_CREDENTIALS_UNAVAILABLE"));
    }
    mkdir(root)?;
    let dir = root.join(id);
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let result = (|| {
        let body = encode(&json!({"provider":provider,"apiKey":api_key}))?;
        for (name, data) in [
            ("provider.json", body.as_str()),
            ("reporting-token", reporting_token),
        ] {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join(name))?;
            f.write_all(data.as_bytes())?;
            files::sync_and_close(f).map_err(store_err)?;
        }
        Ok(dir.clone())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(dir);
    }
    result
}
