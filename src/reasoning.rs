//! Negotiate on explicit model selection, never by replaying a desktop operation.
use crate::auth::Auth;
use crate::config::{Api, OPENAI_URL, Provider};
use crate::key::Safe;
use crate::trouble::Trouble;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode { None, Minimal, Low, Medium, High, Xhigh, Max, Server }

const LEVELS: [Mode; 7] = [Mode::None, Mode::Minimal, Mode::Low, Mode::Medium, Mode::High, Mode::Xhigh, Mode::Max];

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none", Self::Minimal => "minimal", Self::Low => "low", Self::Medium => "medium",
            Self::High => "high", Self::Xhigh => "xhigh", Self::Max => "max", Self::Server => "server",
        }
    }

    fn apply(self, body: &mut Value) {
        if self == Self::Server {
            if let Some(map) = body.as_object_mut() { map.remove("reasoning"); }
        } else {
            body["reasoning"] = json!({"effort":self});
        }
    }
}

impl Provider {
    pub fn use_mode(&mut self, mode: Mode) {
        self.automatic = Some(mode);
        self.effort = mode.name().into();
        self.think = "none".into();
        // A delayed plain retry would use the same effort. Keep the independent twin requests.
        self.plain_after_ms = 0;
    }

    pub fn fit_reasoning(&self, body: &mut Value) {
        if let Some(mode) = self.automatic {
            mode.apply(body);
        } else if self.compatible() && self.name != "td_qwen" {
            Mode::Server.apply(body);
        }
    }
}

fn cache_id(p: &Provider, auth: &Auth) -> String {
    let mut hash = Sha256::new();
    hash.update(json!([p.name, p.url.trim_end_matches('/'), p.chat, p.model, auth.plan().is_some()]).to_string());
    match auth {
        Auth::Key(k) => hash.update(k.bearer().as_bytes()),
        Auth::Plan(plan) => hash.update(plan.account_fingerprint()),
    }
    format!("reasoning_v1_{:x}", hash.finalize())
}

fn recent(value: &str, now: i64) -> Option<Mode> {
    let (time, mode): (i64, Mode) = serde_json::from_str(value).ok()?;
    (0..86400).contains(&now.checked_sub(time)?).then_some(mode)
}

pub fn cached(p: &Provider, auth: &Auth) -> Option<Mode> {
    // A saved selection survives restarts; refresh its capabilities on the next switch, not during a task.
    let value = Safe::usual()?.get(&cache_id(p, auth))?;
    serde_json::from_str::<(i64, Mode)>(&value).ok().map(|(_, mode)| mode)
}

pub fn fresh(p: &Provider, auth: &Auth) -> Option<Mode> {
    recent(&Safe::usual()?.get(&cache_id(p, auth))?, chrono::Utc::now().timestamp())
}

pub fn invalidate(p: &Provider, auth: &Auth) {
    if cached(p, auth) == p.automatic && let Some(safe) = Safe::usual() { let _ = safe.put(&cache_id(p, auth), ""); }
}

pub async fn verify(p: &Provider, auth: &Auth, refresh: bool) -> Result<Mode> {
    if !refresh && let Some(mode) = fresh(p, auth) { return Ok(mode); }
    let mode = tokio::time::timeout(Duration::from_secs(25), probe(p, auth)).await.context("验证超时，请稍后重试")??;
    let value = json!([chrono::Utc::now().timestamp(), mode]);
    Safe::usual().context("未找到用户目录")?.put(&cache_id(p, auth), &value.to_string()).context("无法保存模型推理设置")?;
    Ok(mode)
}

/// Only parameter rejections qualify. The rejected value before the list is not an option.
pub fn fallback(error: &str, current: Mode, gateway: bool) -> Option<Mode> {
    let low = error.to_ascii_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|s| low.contains(s));
    if current == Mode::Server || !has(&["reasoning.effort", "reasoning_effort", "enable_thinking", "'reasoning'", "\"reasoning\"", "parameter: reasoning"])
        || !has(&["unsupported", "not supported", "does not support", "unknown parameter", "unrecognized", "invalid value", "invalid_parameter", "must be one of", "不支持"])
        || has(&["insufficient_quota", "rate_limit", "invalid_api_key", "not_eligible", "model_not_found", "http 401", "http 403", "http 429"])
    { return None; }
    let mut levels = LEVELS.iter().copied().skip_while(|m| *m != current).skip(1);
    if let Some(list) = ["supported values", "allowed values", "must be one of", "supported efforts", "可选值"]
        .iter().find_map(|tag| low.split_once(tag).map(|(_, tail)| tail))
    {
        let list = list.split(['.', '\n', '}']).next().unwrap_or_default();
        return Some(levels.find(|m| list.split(|c: char| !c.is_ascii_alphanumeric()).any(|s| s == m.name())).unwrap_or(Mode::Server));
    }
    if gateway || has(&["unsupported_parameter", "unsupported parameter", "unknown parameter", "unrecognized", "enable_thinking"]) {
        return Some(Mode::Server);
    }
    if has(&["unsupported_value", "unsupported value", "invalid value", "'none'", "'minimal'", "'low'"]) {
        return Some(levels.next().unwrap_or(Mode::Server));
    }
    Some(Mode::Server)
}

pub async fn probe(p: &Provider, auth: &Auth) -> Result<Mode> {
    ensure!(auth.plan().is_none() || (p.api == Api::OpenAi && p.url.trim_end_matches('/') == OPENAI_URL && !p.compatible()), "订阅仅支持官方 OpenAI 地址");
    let client = crate::vision::client_for(p.compatible())?;
    let mut mode = Mode::None;
    let mut body = json!({
        "model": p.model, "stream": true, "tool_choice": "required", "instructions":"Only call check_connection.",
        "input": [{"role":"user", "content":"Call check_connection once with no arguments."}],
        "tools": [{"type":"function", "name":"check_connection", "description":"Confirm connectivity.",
            "parameters":{"type":"object", "properties":{}, "additionalProperties":false}, "strict":true}]
    });
    if p.api == Api::OpenAi {
        body["store"] = json!(false);
        body["service_tier"] = json!(p.tier);
    }
    if let Some(plan) = auth.plan() { plan.fit(&mut body)?; }
    let mut renewed = false;
    for _ in 0..LEVELS.len()+3 {
        mode.apply(&mut body);
        let header = auth.header().await?;
        let response = crate::conversation::post(&client, p, &header, body.to_string().into()).await?;
        let status = response.status();
        let error = if status.is_success() {
            let event = crate::vision::check_gateway_reply(response).await?;
            if event["type"] == "response.completed" {
                let reply = &event["response"];
                if let Some(actual) = reply["reasoning"]["effort"].as_str() && actual != mode.name() {
                    return Ok(Mode::Server);
                }
                return Ok(mode);
            }
            if let Some(plan) = auth.plan() {
                plan.told(if event["response"]["error"].is_object() { &event["response"]["error"] } else { &event })?;
            }
            event.to_string()
        } else {
            let text = response.text().await.unwrap_or_default();
            if let Some(plan) = auth.plan() && plan.refused(status, &text, &mut body, &header, &mut renewed).await? { continue; }
            text
        };
        if let Some(problem) = Trouble::gateway(&format!("HTTP {status}: {error}")) { bail!(problem.text()); }
        if (status.is_success() || matches!(status.as_u16(), 400 | 422)) && let Some(next) = fallback(&error, mode, p.compatible()) {
            mode = next;
            continue;
        }
        match status.as_u16() {
            401 | 403 => bail!("鉴权失败，请检查密钥和账号权限"),
            429 => bail!("模型服务暂时限流，请稍后重试"),
            200..=299 => bail!("模型验证失败，请检查接口协议和账号权限"),
            _ => bail!("验证失败（HTTP {status}），请检查模型和接口协议"),
        }
    }
    bail!("未找到可用的推理档位")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chatgpt::tests::server;
    use crate::key::Key;
    use std::sync::{Arc, Mutex};

    const REJECTED: &str = r#"{"type":"error","error":{"message":"Unsupported value: 'none' is not supported with this model. Supported values are: 'low', 'medium', 'high', 'xhigh', and 'max'.","param":"reasoning.effort","code":"unsupported_value"},"status":400}"#;
    const SUCCESS: &str = r#"{"type":"response.completed","response":{"output":[{"type":"function_call","name":"check_connection","arguments":"{}"}]}}"#;

    #[test]
    fn only_reasoning_rejections_change_the_setting() {
        assert_eq!(fallback(REJECTED, Mode::None, false), Some(Mode::Low));
        assert_eq!(fallback("Unsupported value: reasoning.effort. Supported values: 'high', 'minimal'", Mode::None, false), Some(Mode::Minimal));
        assert_eq!(fallback("Unsupported parameter: 'reasoning'", Mode::None, false), Some(Mode::Server));
        assert_eq!(fallback("Invalid value for reasoning.effort", Mode::None, false), Some(Mode::Minimal));
        for error in ["subscription_sharing_user_not_eligible", "Unsupported parameter: 'stream_id'", "invalid_api_key", "HTTP 429: unsupported reasoning.effort", "Unsupported value for tool_choice"] {
            assert_eq!(fallback(error, Mode::None, false), None);
        }
    }

    #[test]
    fn cached_efforts_are_isolated_and_expire() {
        let p = Provider::default();
        let auth = Auth::Key(Key::fake("first"));
        let id = cache_id(&p, &auth);
        assert!(!id.contains("first"));
        assert_ne!(id, cache_id(&p, &Auth::Key(Key::fake("other"))));
        for other in [Provider { name:"different".into(), ..p.clone() }, Provider { url:"https://other".into(), ..p.clone() },
            Provider { chat:true, ..p.clone() }, Provider { model:"new".into(), ..p.clone() }] {
            assert_ne!(id, cache_id(&other, &auth));
        }
        let entry = json!([20, Mode::Low]).to_string();
        assert_eq!(recent(&entry, 21), Some(Mode::Low));
        for time in [19, 86420] { assert_eq!(recent(&entry, time), None); }
        assert_eq!(recent("[20,\"bad\"]", 21), None);
    }

    #[tokio::test]
    async fn direct_responses_take_the_lowest_advertised_level_over_http_or_sse() {
        for (api, status) in [(Api::OpenAi, 400), (Api::DeepSeek, 200)] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let got = seen.clone();
            let url = server(move |request| {
                let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(body["model"], "selected");
                assert_eq!(body["tools"][0]["name"], "check_connection");
                assert!(!body.to_string().contains("image"));
                got.lock().unwrap().push(body["reasoning"]["effort"].clone());
                if body["reasoning"]["effort"] == "none" {
                    (status, if status == 400 { REJECTED.into() } else { format!("data: {REJECTED}\n\n") })
                } else { (200, format!("data: {SUCCESS}\n\n")) }
            }).await;
            let mut p = Provider { url, api, model:"selected".into(), twice:true, ..Provider::default() };
            let mode = probe(&p, &Auth::Key(Key::fake("test-only"))).await.unwrap();
            assert_eq!(mode, Mode::Low);
            assert_eq!(*seen.lock().unwrap(), [json!("none"),json!("low")]);
            p.use_mode(mode);
            let mut body = json!({"reasoning":{"effort":"none"}});
            p.fit_reasoning(&mut body);
            assert!(p.twice && body["reasoning"]["effort"] == "low" && p.think == "none");
        }
    }

    #[tokio::test]
    async fn unsupported_gateway_field_is_omitted_and_verified_only_once() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let got = seen.clone();
        let url = server(move |request| {
            let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            got.lock().unwrap().push(body["reasoning_effort"].clone());
            if body.get("reasoning_effort").is_some() {
                (200, r#"{"error":{"message":"Unsupported parameter: reasoning_effort"}}"#.into())
            } else {
                (200, r#"{"choices":[{"message":{"tool_calls":[{"function":{"name":"check_connection","arguments":"{}"}}]}}]}"#.into())
            }
        }).await;
        let (p, auth) = crate::compatible::Profile::new("magpie", &url).unwrap().candidate("group/model", true, None).unwrap();
        assert_eq!(probe(&p, &auth).await.unwrap(), Mode::Server);
        assert_eq!(*seen.lock().unwrap(), [json!("none"),Value::Null]);
    }

    #[tokio::test]
    async fn subscription_cannot_probe_a_custom_address() {
        let (plan, dir) = crate::chatgpt::tests::signed_in("reasoning", 3600, "");
        let p = Provider { url:"http://127.0.0.1:1".into(), ..Provider::default() };
        assert!(probe(&p, &Auth::Plan(plan)).await.unwrap_err().to_string().contains("官方"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
