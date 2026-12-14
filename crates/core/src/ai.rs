//! OpenAI-compatible AI client for model testing and in-note text expansion.
//!
//! Uses `reqwest::blocking` (with `rustls-tls` + optional HTTP/SOCKS proxy,
//! already used by WebDAV sync) so no async runtime dependency is needed.

use crate::config::AiConfig;
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const TEST_TIMEOUT: Duration = Duration::from_secs(25);
const EXPAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Built-in system prompt used when the user leaves `expand_prompt` empty.
pub const DEFAULT_EXPAND_PROMPT: &str = "你是便签写作助手。请根据用户的要求，对选中的文本进行自然、高质量的扩写。\n\
要求：\n\
1. 保持与原文一致的语言（中文原文用中文，英文原文用英文）和整体语气；\n\
2. 保留原有核心意思，补充合理的细节、说明或结构，使其更完整清晰；\n\
3. 可适当使用简洁的 Markdown 格式（加粗、列表、分段），但不要添加无意义的寒暄、前言、解释或用代码块包裹全文；\n\
4. 只输出扩写后的正文内容本身。";

/// Quick expansion directions offered in the note toolbar popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpandMode {
    Standard,
    Detail,
    Structured,
    Polish,
}

impl ExpandMode {
    pub const ALL: &[Self] = &[Self::Standard, Self::Detail, Self::Structured, Self::Polish];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Standard => "标准扩写",
            Self::Detail => "补充细节",
            Self::Structured => "条理化",
            Self::Polish => "润色丰富",
        }
    }

    pub const fn instruction(self) -> &'static str {
        match self {
            Self::Standard => "请将这段文字自然扩写，使其表达更充分、完整流畅。",
            Self::Detail => "请在保留原意的基础上补充具体细节、背景或实例，使内容更扎实。",
            Self::Structured => "请将这段文字扩写并整理为结构清晰、层次分明的表达（可使用简洁的要点列表）。",
            Self::Polish => "请对这段文字进行润色与适度扩充，提升可读性与表现力。",
        }
    }
}

/// Request parameters for expanding a selected text range.
#[derive(Debug, Clone)]
pub struct ExpandRequest {
    pub selected_text: String,
    pub note_title: String,
    pub mode: ExpandMode,
    /// Optional custom instruction typed by the user in the popover.
    pub instruction: String,
}

/// Successful result of the "测试模型" probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTestOk {
    pub model: String,
    pub latency_ms: u64,
}

/// Normalize an OpenAI-compatible base URL into its `/chat/completions` endpoint.
pub fn chat_completions_url(raw_base: &str) -> Result<String, String> {
    let trimmed = raw_base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("请先填写 API 地址（Base URL）".into());
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err("API 地址需要以 http:// 或 https:// 开头".into());
    }
    if trimmed.ends_with("/chat/completions") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}/chat/completions"))
    }
}

fn build_client(proxy: &str, timeout: Duration) -> Result<Client, String> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(12))
        .timeout(timeout);
    let proxy = proxy.trim();
    if !proxy.is_empty() {
        let p = reqwest::Proxy::all(proxy)
            .map_err(|e| format!("代理地址无效：{e}"))?;
        builder = builder.proxy(p);
    }
    builder
        .build()
        .map_err(|e| format!("创建网络客户端失败：{e}"))
}

fn format_reqwest_error(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        return "请求超时，请检查网络、代理或 API 地址".into();
    }
    if err.is_connect() {
        return format!("无法连接到服务器：{err}");
    }
    format!("网络请求失败：{err}")
}

/// Extract a readable error message from an OpenAI-compatible JSON error body.
pub fn extract_api_error(status: u16, body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|m| m.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return format!("HTTP {status}：{msg}");
        }
        if let Some(msg) = val
            .get("message")
            .and_then(|m| m.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return format!("HTTP {status}：{msg}");
        }
    }
    let snippet: String = body.trim().chars().take(180).collect();
    if snippet.is_empty() {
        format!("服务器返回 HTTP {status}")
    } else {
        format!("HTTP {status}：{snippet}")
    }
}

/// Verify that the configured OpenAI-compatible endpoint & model can actually
/// answer a minimal `chat/completions` request.
pub fn test_model(cfg: &AiConfig) -> Result<ModelTestOk, String> {
    let url = chat_completions_url(&cfg.base_url)?;
    let model = cfg.model.trim();
    if model.is_empty() {
        return Err("请先填写模型名称".into());
    }
    let client = build_client(&cfg.proxy, TEST_TIMEOUT)?;
    let body = json!({
        "model": model,
        "messages": [
            { "role": "user", "content": "Reply with OK" }
        ],
        "max_tokens": 16,
        "temperature": 0,
        "stream": false
    });

    let started = Instant::now();
    let mut req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body.to_string());
    let key = cfg.api_key.trim();
    if !key.is_empty() {
        req = req.bearer_auth(key);
    }

    let resp = req.send().map_err(|e| format_reqwest_error(&e))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| format_reqwest_error(&e))?;
    if !status.is_success() {
        return Err(extract_api_error(status.as_u16(), &text));
    }

    let val: Value =
        serde_json::from_str(&text).map_err(|_| "模型返回的响应不是有效的 JSON".to_string())?;
    let has_choice = val
        .get("choices")
        .and_then(|c| c.as_array())
        .is_some_and(|arr| !arr.is_empty());
    if !has_choice {
        return Err("模型响应缺少 choices 字段，请检查接口是否兼容 OpenAI Chat Completions".into());
    }
    let resolved_model = val
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or(model)
        .to_string();

    Ok(ModelTestOk {
        model: resolved_model,
        latency_ms: started.elapsed().as_millis() as u64,
    })
}

/// Build `(system_prompt, user_prompt)` for text expansion.
pub fn build_expand_messages(cfg: &AiConfig, req: &ExpandRequest) -> (String, String) {
    let system = if cfg.expand_prompt.trim().is_empty() {
        DEFAULT_EXPAND_PROMPT.to_string()
    } else {
        cfg.expand_prompt.trim().to_string()
    };

    let mut user = String::new();
    let custom = req.instruction.trim();
    if !custom.is_empty() {
        user.push_str("扩写要求：");
        user.push_str(custom);
    } else {
        user.push_str("扩写要求：");
        user.push_str(req.mode.instruction());
    }
    let title = req.note_title.trim();
    if !title.is_empty() {
        user.push_str("\n\n所在便签标题（仅供参考语境，不必重复输出标题）：");
        user.push_str(title);
    }
    user.push_str("\n\n需要扩写的原文：\n");
    user.push_str(&req.selected_text);
    (system, user)
}

/// Parse one OpenAI SSE `data: ...` payload and return any text delta.
pub fn parse_sse_delta(payload: &str) -> Option<String> {
    let trimmed = payload.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let choice = val.get("choices")?.as_array()?.first()?;
    if let Some(content) = choice
        .get("delta")
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str())
    {
        if !content.is_empty() {
            return Some(content.to_string());
        }
    }
    if let Some(content) = choice
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
    {
        if !content.is_empty() {
            return Some(content.to_string());
        }
    }
    None
}

/// Expand selected text via OpenAI-compatible `chat/completions` with streaming
/// SSE deltas (and graceful fallback if the server returns a non-stream JSON).
pub fn expand_text_stream(
    cfg: &AiConfig,
    req: &ExpandRequest,
    cancel: &AtomicBool,
    mut on_delta: impl FnMut(&str),
) -> Result<String, String> {
    let url = chat_completions_url(&cfg.base_url)?;
    let model = cfg.model.trim();
    if model.is_empty() {
        return Err("请先在「设置 › AI」中填写模型名称".into());
    }
    if req.selected_text.trim().is_empty() {
        return Err("未选中需要扩写的文字".into());
    }

    let (system, user) = build_expand_messages(cfg, req);
    let client = build_client(&cfg.proxy, EXPAND_TIMEOUT)?;
    let body = json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ],
        "stream": true
    });

    let mut http_req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream, application/json")
        .body(body.to_string());
    let key = cfg.api_key.trim();
    if !key.is_empty() {
        http_req = http_req.bearer_auth(key);
    }

    let resp = http_req.send().map_err(|e| format_reqwest_error(&e))?;
    let status = resp.status();
    if !status.is_success() {
        let err_body = resp.text().unwrap_or_default();
        return Err(extract_api_error(status.as_u16(), &err_body));
    }

    let is_json = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

    if is_json {
        let text = resp.text().map_err(|e| format_reqwest_error(&e))?;
        if cancel.load(Ordering::Relaxed) {
            return Err("已停止生成".into());
        }
        let Some(content) = parse_sse_delta(&text) else {
            return Err("模型未返回有效文本内容".into());
        };
        on_delta(&content);
        return Ok(content);
    }

    let mut full = String::new();
    let mut reader = BufReader::new(resp);
    let mut line = String::new();
    let mut raw_fallback = String::new();

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("已停止生成".into());
        }
        line.clear();
        let read = reader.read_line(&mut line).map_err(|e| format!("读取响应流失败：{e}"))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            continue;
        }
        if let Some(data) = trimmed.strip_prefix("data:") {
            let payload = data.trim();
            if payload == "[DONE]" {
                break;
            }
            if let Some(delta) = parse_sse_delta(payload) {
                full.push_str(&delta);
                on_delta(&delta);
            }
        } else {
            raw_fallback.push_str(trimmed);
        }
    }

    if full.is_empty() && !raw_fallback.is_empty() {
        if let Some(content) = parse_sse_delta(&raw_fallback) {
            full.push_str(&content);
            on_delta(&content);
        }
    }

    if full.trim().is_empty() {
        return Err("模型返回内容为空，请重试或检查模型配置".into());
    }
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_chat_completions_url() {
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1/").unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("http://127.0.0.1:11434/v1/chat/completions").unwrap(),
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        assert!(chat_completions_url("").is_err());
        assert!(chat_completions_url("api.openai.com/v1").is_err());
    }

    #[test]
    fn parses_sse_and_non_stream_deltas() {
        let chunk = r#"{"choices":[{"delta":{"content":"你好"}}]}"#;
        assert_eq!(parse_sse_delta(chunk).as_deref(), Some("你好"));

        let done = "[DONE]";
        assert_eq!(parse_sse_delta(done), None);

        let full = r#"{"choices":[{"message":{"content":"完整输出"}}]}"#;
        assert_eq!(parse_sse_delta(full).as_deref(), Some("完整输出"));
    }

    #[test]
    fn extracts_openai_error_message() {
        let body = r#"{"error":{"message":"Incorrect API key provided"}}"#;
        assert_eq!(
            extract_api_error(401, body),
            "HTTP 401：Incorrect API key provided"
        );
        assert_eq!(extract_api_error(502, ""), "服务器返回 HTTP 502");
    }

    #[test]
    fn builds_expand_prompt_with_custom_override() {
        let mut cfg = AiConfig::default();
        let req = ExpandRequest {
            selected_text: "周五上线".into(),
            note_title: "发布计划".into(),
            mode: ExpandMode::Detail,
            instruction: "补充检查清单".into(),
        };
        let (sys, usr) = build_expand_messages(&cfg, &req);
        assert_eq!(sys, DEFAULT_EXPAND_PROMPT);
        assert!(usr.contains("补充检查清单"));
        assert!(usr.contains("发布计划"));
        assert!(usr.contains("周五上线"));

        cfg.expand_prompt = "自定义系统提示".into();
        let (sys2, _) = build_expand_messages(&cfg, &req);
        assert_eq!(sys2, "自定义系统提示");
    }
}
