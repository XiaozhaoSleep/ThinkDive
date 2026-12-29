//! OpenAI-compatible endpoints. Only user-configured profiles use this transport.
use crate::config::{Config, Provider, at};
use crate::key::{Key, Safe};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Response, Url, header::HeaderValue};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

pub const WAIT: Duration = Duration::from_secs(120);

pub const PROFILES: [(&str, &str); 3] = [
    ("magpie", "http://127.0.0.1:3425/v1"),
    ("cc_switch", "http://127.0.0.1:15721/v1"),
    ("qwen", "https://dashscope.aliyuncs.com/compatible-mode/v1"),
];

impl Provider {
    pub fn compatible(&self) -> bool {
        matches!(self.name.as_str(), "td_magpie" | "td_cc_switch" | "td_qwen")
    }
}

pub struct Profile {
    pub name: String,
    pub url: String,
    pub key_env: String,
    pub local: bool,
}

impl Profile {
    pub fn new(id: &str, address: &str) -> Result<Self> {
        let default = PROFILES.iter().find(|p| p.0 == id).context("未知渠道")?.1;
        let base = if id == "qwen" { default } else { address.trim().trim_end_matches('/') };
        let base = ["/models", "/chat/completions", "/responses"].into_iter().find_map(|path| base.strip_suffix(path)).unwrap_or(base);
        let mut url = Url::parse(base).context("请输入有效的网关地址")?;
        ensure!(url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none(), "请填写不含密钥、查询参数或片段的服务地址");
        ensure!(url.has_host(), "请输入网关主机名");
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        ensure!(url.scheme() == "https" || (local && url.scheme() == "http"), "非本机网关必须使用 HTTPS");
        if url.path() == "/" { url.set_path("/v1"); }
        let url = url.as_str().trim_end_matches('/').to_owned();
        // A saved key is never offered to another address, even in the same preset.
        let key_env = if id == "qwen" { "DASHSCOPE_API_KEY".into() } else {
            format!("TD_{}_{:x}", id.to_ascii_uppercase(), Sha256::digest(url.as_bytes()))
        };
        Ok(Self { name: format!("td_{id}"), url, key_env, local })
    }

    pub fn key(&self, cfg: &Config, input: &str) -> Result<Option<Key>> {
        if !input.trim().is_empty() { return Key::from(&self.key_env, input).map(Some); }
        match cfg.key(&self.key_env) {
            Ok(key) => Ok(Some(key)),
            Err(_) if self.local => Ok(None),
            Err(_) => bail!("请先填写 API Key"),
        }
    }

    pub fn store(&self, input: &str) -> Result<()> {
        if !input.trim().is_empty() {
            Safe::usual().context("未找到用户目录")?.put(&self.key_env, input)?;
        }
        Ok(())
    }

    pub async fn models(&self, key: Option<Key>) -> Result<Vec<String>> {
        let client = Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(15)).build()?;
        let mut get = client.get(at(&self.url, "models"));
        if let Some(k) = key { get = get.header("authorization", k.bearer()); }
        let mut response = get.send().await.map_err(|_| anyhow::anyhow!("连接失败，请检查代理是否运行、地址和端口是否正确"))?;
        match response.status().as_u16() {
            200 => (),
            401 | 403 => bail!("鉴权失败，请检查 API Key 或代理权限"),
            404 | 405 => bail!("此地址不支持 /models，可手动填写模型 ID"),
            s => bail!("识别失败（HTTP {s}），请检查网关地址或稍后重试"),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(bytes.len() + chunk.len() <= 8 * 1024 * 1024, "模型列表过大");
            bytes.extend_from_slice(&chunk);
        }
        let data: Value = serde_json::from_slice(&bytes).context("返回的不是模型列表，请检查地址")?;
        let list = data["data"].as_array().or_else(|| data["models"].as_array()).or_else(|| data.as_array()).context("未找到模型列表，可手动填写模型 ID")?;
        let mut models: Vec<_> = list.iter().filter_map(|v| v["id"].as_str().or_else(|| v.as_str())).filter(|s| valid_model(s)).map(String::from).collect();
        models.sort();
        models.dedup();
        ensure!(!models.is_empty(), "未返回可用模型，可手动填写模型 ID");
        Ok(models)
    }
}

pub fn valid_model(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control) && !s.contains(" #")
}

pub fn credential(cfg: &Config, p: &Provider) -> Result<Key> {
    if !p.compatible() { return cfg.key(&p.key_env); }
    let profile = Profile::new(&p.name[3..], &p.url)?;
    ensure!(profile.url == p.url && profile.key_env == p.key_env, "服务地址已改变，请在模型设置重新保存");
    // The application needs an Auth even for an unauthenticated loopback proxy.
    Ok(profile.key(cfg, "")?.unwrap_or(Key::from("local", "thinkdive-local-no-auth")?))
}

// Translate the stateless Responses history, including screenshots and completed tools.
fn chat(body: &Value, qwen: bool) -> Result<Value> {
    let mut messages = vec![];
    if let Some(system) = body["instructions"].as_str() {
        messages.push(json!({"role":"system","content":system}));
    }
    if let Some(text) = body["input"].as_str() {
        messages.push(json!({"role":"user","content":text}));
    } else {
        for item in body["input"].as_array().context("无效的输入")? {
            match item["type"].as_str() {
                Some("function_call_output") => messages.push(json!({"role":"tool","tool_call_id":item["call_id"],"content":item["output"]})),
                Some("function_call") => {
                    if !messages.last().is_some_and(|m| m["tool_calls"].is_array()) {
                        messages.push(json!({"role":"assistant","content":null,"tool_calls":[]}));
                    }
                    messages.last_mut().unwrap()["tool_calls"].as_array_mut().unwrap().push(json!({
                        "id":item["call_id"],"type":"function","function":{"name":item["name"],"arguments":item["arguments"]}
                    }));
                }
                _ if item["role"].is_string() => {
                    let content = if let Some(parts) = item["content"].as_array() {
                        Value::Array(parts.iter().map(|p| match p["type"].as_str() {
                            Some("input_image") => json!({"type":"image_url","image_url":{"url":p["image_url"]}}),
                            _ => json!({"type":"text","text":p["text"]}),
                        }).collect())
                    } else { item["content"].clone() };
                    messages.push(json!({"role":item["role"],"content":content}));
                }
                _ => (),
            }
        }
    }
    let mut out = json!({"model":body["model"],"messages":messages,"stream":false});
    if let Some(tools) = body["tools"].as_array() {
        out["tools"] = Value::Array(tools.iter().map(|t| json!({"type":"function","function":{
            "name":t["name"],"description":t["description"],"parameters":t["parameters"]
        }})).collect());
        if !qwen { out["tool_choice"] = json!("required"); }
    }
    if qwen && body["model"].as_str().is_some_and(|m| m.starts_with("qwen3")) { out["enable_thinking"] = json!(false); }
    Ok(out)
}

fn completed(reply: &Value, tools: bool) -> Result<Value> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = format!("chat_{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let choice = &reply["choices"][0];
    ensure!(!matches!(choice["finish_reason"].as_str(), Some("length" | "content_filter")), "模型回复被截断，未执行操作");
    let message = &choice["message"];
    let mut output = vec![];
    for (i, call) in message["tool_calls"].as_array().into_iter().flatten().enumerate() {
        let f = &call["function"];
        let item = format!("{id}_{i}");
        let name = f["name"].as_str().context("缺少工具名称")?;
        let args = f["arguments"].as_str().context("缺少工具参数")?;
        output.push(json!({"type":"function_call","id":item,"call_id":call["id"].as_str().unwrap_or(&item),"name":name,"arguments":args}));
    }
    if output.is_empty() {
        ensure!(!tools, "模型未返回工具调用，请选择支持视觉和工具调用的模型");
        let text = message["content"].as_str().context("未收到模型回答")?;
        output.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}));
    }
    let usage = &reply["usage"];
    Ok(json!({"id":id,"status":"completed","output":output,"usage":{"input_tokens":usage["prompt_tokens"],"output_tokens":usage["completion_tokens"],"input_tokens_details":usage["prompt_tokens_details"]}}))
}

// Wait for the whole tool call before exposing any action to the desktop executor.
fn as_events(response: &Value) -> String {
    let mut out = String::new();
    let mut event = |e: Value| out.push_str(&format!("data: {e}\n\n"));
    for item in response["output"].as_array().into_iter().flatten().filter(|i| i["type"] == "function_call") {
        event(json!({"type":"response.output_item.added","item":item}));
        event(json!({"type":"response.function_call_arguments.done","item_id":item["id"],"arguments":item["arguments"]}));
    }
    event(json!({"type":"response.completed","response":response}));
    out
}

pub async fn post(client: &Client, p: &Provider, auth: &HeaderValue, bytes: bytes::Bytes) -> Result<Response> {
    let mut body: Value = serde_json::from_slice(&bytes)?;
    let stream = body["stream"] == true;
    let tools = body["tools"].is_array();
    let path = if p.chat {
        body = chat(&body, p.name == "td_qwen")?;
        "chat/completions"
    } else {
        body.as_object_mut().context("请求格式错误")?.remove("reasoning");
        body["store"] = json!(false);
        "responses"
    };
    let mut request = client.post(p.at(path)).timeout(WAIT).json(&body);
    if auth != "Bearer thinkdive-local-no-auth" { request = request.header("authorization", auth.clone()); }
    let r = request.send().await.context("模型服务未响应，请检查网关及上游超时设置")?;
    if r.status().as_u16() == 499 {
        bail!("HTTP 499：请求已中断，请检查代理超时和上游连接。为避免重复操作，本次请求未自动重发。");
    }
    if !r.status().is_success() || !p.chat { return Ok(r); }
    let result = completed(&r.json().await.context("未收到完整的 Chat Completions 回复，请核对网关协议")?, tools)?;
    let payload = if stream { as_events(&result) } else { result.to_string() };
    Ok(http::Response::new(payload).into())
}
