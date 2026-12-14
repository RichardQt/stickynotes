//! Built-in local Streamable HTTP MCP server (`127.0.0.1:<port>/mcp`).
//!
//! Runs on a dedicated lightweight thread using `std::net::TcpListener` (no
//! heavy async runtime needed) and forwards note tool calls through a callback
//! so the GUI process stays the single writer to SQLite, in-memory caches, and
//! WebDAV sync state.

use crate::config::McpConfig;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Structured MCP tool calls dispatched to the app state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpToolCall {
    ListNotes {
        query: Option<String>,
        tag: Option<String>,
        limit: usize,
    },
    GetNote {
        id: String,
        include_images: bool,
    },
    CreateNote {
        markdown: String,
        theme: Option<String>,
        tags: Vec<String>,
        pinned: bool,
    },
    UpdateNote {
        id: String,
        markdown: Option<String>,
        append: bool,
        theme: Option<String>,
        tags: Option<Vec<String>>,
        pinned: Option<bool>,
    },
    DeleteNote {
        id: String,
    },
}

/// Outcome returned by the app state for a single MCP tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolResult {
    pub text: String,
    pub is_error: bool,
}

impl McpToolResult {
    pub fn ok_json(value: &Value) -> Self {
        Self {
            text: serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into()),
            is_error: false,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            text: message.into(),
            is_error: true,
        }
    }
}

/// Running handle for the background MCP HTTP server.
pub struct McpServerHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl McpServerHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn endpoint_url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.addr.port())
    }

    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        // Poke the blocking accept() loop on loopback so it wakes up immediately.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(120));
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Start the loopback MCP Streamable HTTP server on `127.0.0.1:<port>`.
pub fn start_server<F>(cfg: McpConfig, dispatch: F) -> Result<McpServerHandle, String>
where
    F: Fn(McpToolCall) -> McpToolResult + Send + Sync + 'static,
{
    start_server_on_port(cfg.resolved_port(), cfg, dispatch)
}

/// Start the server bound to an explicit port (port `0` is useful in tests).
pub fn start_server_on_port<F>(
    port: u16,
    cfg: McpConfig,
    dispatch: F,
) -> Result<McpServerHandle, String>
where
    F: Fn(McpToolCall) -> McpToolResult + Send + Sync + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            format!("端口 {port} 已被其他程序占用，请更换端口后重试")
        } else {
            format!("无法监听 127.0.0.1:{port}：{e}")
        }
    })?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("读取本地监听地址失败：{e}"))?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let dispatch = Arc::new(dispatch);
    let token = cfg.token.trim().to_string();
    let allow_delete = cfg.allow_delete;

    let join = thread::Builder::new()
        .name("stickynotes-mcp".into())
        .spawn(move || {
            for incoming in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    continue;
                };
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let dispatch = Arc::clone(&dispatch);
                let token = token.clone();
                let _ = thread::Builder::new()
                    .name("stickynotes-mcp-conn".into())
                    .spawn(move || {
                        handle_connection(stream, &token, allow_delete, dispatch.as_ref());
                    });
            }
        })
        .map_err(|e| format!("启动 MCP 服务线程失败：{e}"))?;

    Ok(McpServerHandle {
        addr,
        stop,
        join: Some(join),
    })
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_http_request(stream: &TcpStream) -> Result<HttpRequest, (u16, &'static str)> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .map_err(|_| (400, "Bad Request"))?;
    if n == 0 {
        return Err((400, "Bad Request"));
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or((400, "Bad Request"))?.to_string();
    let target = parts.next().ok_or((400, "Bad Request"))?;
    let path = target.split('?').next().unwrap_or(target).to_string();

    let mut headers = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|_| (400, "Bad Request"))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
        if headers.len() > 128 {
            return Err((431, "Request Header Fields Too Large"));
        }
    }

    let is_chunked = headers.iter().any(|(k, v)| {
        k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked")
    });

    let body = if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(len_str) = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .map(|(_, v)| v.as_str())
    {
        let len: usize = len_str.parse().map_err(|_| (400, "Bad Request"))?;
        if len > MAX_BODY_BYTES {
            return Err((413, "Payload Too Large"));
        }
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .map_err(|_| (400, "Bad Request"))?;
        buf
    } else {
        Vec::new()
    };

    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, (u16, &'static str)> {
    let mut out = Vec::new();
    let mut size_line = String::new();
    loop {
        size_line.clear();
        let n = reader
            .read_line(&mut size_line)
            .map_err(|_| (400, "Bad Request"))?;
        if n == 0 {
            return Err((400, "Bad Request"));
        }
        let hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex, 16).map_err(|_| (400, "Bad Request"))?;
        if chunk_len == 0 {
            // Drain trailing CRLF / trailer headers.
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err((413, "Payload Too Large"));
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader
            .read_exact(&mut out[start..])
            .map_err(|_| (400, "Bad Request"))?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|_| (400, "Bad Request"))?;
    }
    Ok(out)
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    let bare = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    matches!(bare, "127.0.0.1" | "localhost" | "::1")
}

fn is_allowed_origin(origin: &str) -> bool {
    let origin = origin.trim();
    if origin.is_empty() {
        return true;
    }
    let after_scheme = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .unwrap_or("");
    let host = after_scheme.split('/').next().unwrap_or("");
    is_loopback_host(host)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn write_json(stream: &mut TcpStream, status: u16, reason: &str, value: &Value) {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_http_response(
        stream,
        status,
        reason,
        &[("Content-Type", "application/json; charset=utf-8")],
        &bytes,
    );
}

fn handle_connection<F>(mut stream: TcpStream, token: &str, allow_delete: bool, dispatch: &F)
where
    F: Fn(McpToolCall) -> McpToolResult,
{
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let req = match read_http_request(&stream) {
        Ok(r) => r,
        Err((status, reason)) => {
            write_http_response(&mut stream, status, reason, &[], b"");
            return;
        }
    };

    // Guard against DNS rebinding and cross-origin browser requests.
    if let Some(host) = req.header("host") {
        if !is_loopback_host(host) {
            write_json(
                &mut stream,
                403,
                "Forbidden",
                &json!({ "error": "Forbidden host" }),
            );
            return;
        }
    }
    if let Some(origin) = req.header("origin") {
        if !is_allowed_origin(origin) {
            write_json(
                &mut stream,
                403,
                "Forbidden",
                &json!({ "error": "Forbidden origin" }),
            );
            return;
        }
    }

    if req.path != "/mcp" && req.path != "/" {
        write_json(
            &mut stream,
            404,
            "Not Found",
            &json!({ "error": "Use /mcp endpoint" }),
        );
        return;
    }

    if !token.is_empty() {
        let provided = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
            .map(str::trim)
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), token.as_bytes()) {
            write_http_response(
                &mut stream,
                401,
                "Unauthorized",
                &[
                    ("Content-Type", "application/json; charset=utf-8"),
                    ("WWW-Authenticate", "Bearer"),
                ],
                br#"{"error":"Unauthorized"}"#,
            );
            return;
        }
    }

    match req.method.as_str() {
        "POST" => {}
        "DELETE" => {
            write_http_response(&mut stream, 204, "No Content", &[], b"");
            return;
        }
        "GET" => {
            write_http_response(
                &mut stream,
                405,
                "Method Not Allowed",
                &[("Allow", "POST, DELETE")],
                b"",
            );
            return;
        }
        _ => {
            write_http_response(
                &mut stream,
                405,
                "Method Not Allowed",
                &[("Allow", "POST, DELETE")],
                b"",
            );
            return;
        }
    }

    let payload: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(e) => {
            write_json(
                &mut stream,
                400,
                "Bad Request",
                &jsonrpc_error(Value::Null, -32700, &format!("Parse error: {e}")),
            );
            return;
        }
    };

    if let Some(reply) = handle_jsonrpc(&payload, allow_delete, dispatch) {
        write_json(&mut stream, 200, "OK", &reply);
    } else {
        // JSON-RPC notification (no id): HTTP 202 Accepted with empty body.
        write_http_response(&mut stream, 202, "Accepted", &[], b"");
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

/// Process a single JSON-RPC 2.0 MCP message (returns `None` for notifications).
pub fn handle_jsonrpc<F>(msg: &Value, allow_delete: bool, dispatch: &F) -> Option<Value>
where
    F: Fn(McpToolCall) -> McpToolResult,
{
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications carry no `id` and expect no JSON-RPC response object.
    let Some(id) = id else {
        return None;
    };

    match method {
        "initialize" => Some(jsonrpc_ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": "stickynotes",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )),
        "ping" => Some(jsonrpc_ok(id, json!({}))),
        "tools/list" => Some(jsonrpc_ok(id, json!({ "tools": tool_definitions(allow_delete) }))),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let res = match parse_tool_call(name, &args, allow_delete) {
                Ok(call) => dispatch(call),
                Err(err_msg) => McpToolResult::err(err_msg),
            };
            Some(jsonrpc_ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": res.text }],
                    "isError": res.is_error
                }),
            ))
        }
        _ => Some(jsonrpc_error(id, -32601, &format!("Method not found: {method}"))),
    }
}

fn tool_definitions(allow_delete: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "list_notes",
            "description": "列出或搜索便签摘要（返回 id、标题、摘要、主题颜色、标签、置顶状态与更新时间）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "可选关键词，按标题与正文全文过滤" },
                    "tag": { "type": "string", "description": "可选标签名，仅返回包含该标签的便签" },
                    "limit": { "type": "integer", "description": "返回数量上限，默认 50，最大 200", "minimum": 1, "maximum": 200 }
                }
            }
        }),
        json!({
            "name": "get_note",
            "description": "按 id 读取单条便签的完整 Markdown 内容与元数据。",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "便签 ID（可先通过 list_notes 获取）" },
                    "include_images": { "type": "boolean", "description": "是否保留内嵌 base64 图片原文，默认 false（折叠占位以节省 token）" }
                }
            }
        }),
        json!({
            "name": "create_note",
            "description": "新建一条 Markdown 便签并返回新便签 ID。支持直接传 markdown，或分传 title 与 body。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "markdown": { "type": "string", "description": "完整 Markdown 内容（第一行作为标题）" },
                    "title": { "type": "string", "description": "便签标题（未传 markdown 时与 body 组合）" },
                    "body": { "type": "string", "description": "便签正文 Markdown（未传 markdown 时与 title 组合）" },
                    "theme": { "type": "string", "description": "便签纸主题色：White / Yellow / Green / Blue / Pink / Purple / Gray，默认 White" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "要关联的标签名列表（不存在时自动创建）" },
                    "pinned": { "type": "boolean", "description": "是否置顶，默认 false" }
                }
            }
        }),
        json!({
            "name": "update_note",
            "description": "更新指定便签的内容（覆盖或追加）或元数据（颜色、标签、置顶）。",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "要修改的便签 ID" },
                    "markdown": { "type": "string", "description": "新的 Markdown 内容（当 mode 为 append 时追加到末尾）" },
                    "mode": { "type": "string", "enum": ["replace", "append"], "description": "replace 覆盖全文（默认），append 追加到末尾" },
                    "theme": { "type": "string", "description": "可选：修改便签纸颜色" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "可选：替换该便签的标签列表" },
                    "pinned": { "type": "boolean", "description": "可选：设置置顶状态" }
                }
            }
        }),
    ];

    if allow_delete {
        tools.push(json!({
            "name": "delete_note",
            "description": "按 id 删除指定便签（软删除，并同步记录到 WebDAV 删除账本）。",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "要删除的便签 ID" }
                }
            }
        }));
    }
    tools
}

fn string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_tool_call(name: &str, args: &Value, allow_delete: bool) -> Result<McpToolCall, String> {
    match name {
        "list_notes" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let tag = args
                .get("tag")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| (n as usize).clamp(1, 200))
                .unwrap_or(50);
            Ok(McpToolCall::ListNotes { query, tag, limit })
        }
        "get_note" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "缺少必需参数 id".to_string())?
                .to_string();
            let include_images = args
                .get("include_images")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Ok(McpToolCall::GetNote { id, include_images })
        }
        "create_note" => {
            let markdown = if let Some(md) = args.get("markdown").and_then(|v| v.as_str()) {
                md.to_string()
            } else {
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let body = args.get("body").and_then(|v| v.as_str()).unwrap_or("");
                match (title.is_empty(), body.is_empty()) {
                    (true, true) => String::new(),
                    (false, true) => title.to_string(),
                    (true, false) => body.to_string(),
                    (false, false) => format!("{title}\n\n{body}"),
                }
            };
            let theme = args
                .get("theme")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let tags = string_vec(args.get("tags"));
            let pinned = args
                .get("pinned")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Ok(McpToolCall::CreateNote {
                markdown,
                theme,
                tags,
                pinned,
            })
        }
        "update_note" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "缺少必需参数 id".to_string())?
                .to_string();
            let markdown = args
                .get("markdown")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let append = args
                .get("mode")
                .and_then(|v| v.as_str())
                .is_some_and(|m| m.eq_ignore_ascii_case("append"));
            let theme = args
                .get("theme")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let tags = args.get("tags").map(|v| string_vec(Some(v)));
            let pinned = args.get("pinned").and_then(|v| v.as_bool());
            if markdown.is_none() && theme.is_none() && tags.is_none() && pinned.is_none() {
                return Err("至少提供 markdown、theme、tags 或 pinned 中的一项".into());
            }
            Ok(McpToolCall::UpdateNote {
                id,
                markdown,
                append,
                theme,
                tags,
                pinned,
            })
        }
        "delete_note" => {
            if !allow_delete {
                return Err("已在「设置 › AI」中禁止外部 Agent 删除便签".into());
            }
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "缺少必需参数 id".to_string())?
                .to_string();
            Ok(McpToolCall::DeleteNote { id })
        }
        _ => Err(format!("未知工具：{name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_origin_guards_reject_non_loopback() {
        assert!(is_loopback_host("127.0.0.1:27124"));
        assert!(is_loopback_host("localhost:27124"));
        assert!(is_loopback_host("[::1]:27124"));
        assert!(!is_loopback_host("evil.example:27124"));
        assert!(!is_loopback_host("192.168.1.10:27124"));

        assert!(is_allowed_origin("http://localhost:3000"));
        assert!(is_allowed_origin("http://127.0.0.1:8080"));
        assert!(!is_allowed_origin("https://evil.example"));
    }

    #[test]
    fn jsonrpc_initialize_tools_and_delete_guard() {
        let dispatch = |call: McpToolCall| match call {
            McpToolCall::DeleteNote { id } => McpToolResult::ok_json(&json!({ "deleted": id })),
            _ => McpToolResult::ok_json(&json!({ "ok": true })),
        };

        let init = handle_jsonrpc(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            true,
            &dispatch,
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "stickynotes");

        // When allow_delete is false, delete_note is hidden and rejected.
        let list_no_del = handle_jsonrpc(
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            false,
            &dispatch,
        )
        .unwrap();
        let names: Vec<&str> = list_no_del["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(!names.contains(&"delete_note"));

        let del_blocked = handle_jsonrpc(
            &json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"delete_note","arguments":{"id":"n1"}}
            }),
            false,
            &dispatch,
        )
        .unwrap();
        assert_eq!(del_blocked["result"]["isError"], true);

        // Notifications return None.
        let notif = handle_jsonrpc(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            true,
            &dispatch,
        );
        assert!(notif.is_none());
    }

    #[test]
    fn http_server_enforces_bearer_and_serves_tools() {
        let mut cfg = McpConfig::default();
        cfg.enabled = true;
        cfg.token = "sn_test_token".into();
        cfg.allow_delete = true;

        let handle = start_server_on_port(0, cfg, |call| match call {
            McpToolCall::CreateNote { markdown, .. } => {
                McpToolResult::ok_json(&json!({ "id": "created-1", "markdown": markdown }))
            }
            _ => McpToolResult::err("unexpected"),
        })
        .unwrap();

        let client = reqwest::blocking::Client::new();
        let url = handle.endpoint_url();

        // Missing token -> 401
        let unauth = client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(json!({"jsonrpc":"2.0","id":1,"method":"ping"}).to_string())
            .send()
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        // Valid token -> create_note succeeds
        let ok = client
            .post(&url)
            .bearer_auth("sn_test_token")
            .header("Content-Type", "application/json")
            .body(
                json!({
                    "jsonrpc": "2.0",
                    "id": 9,
                    "method": "tools/call",
                    "params": {
                        "name": "create_note",
                        "arguments": { "title": "测试", "body": "内容" }
                    }
                })
                .to_string(),
            )
            .send()
            .unwrap();
        assert_eq!(ok.status().as_u16(), 200);
        let body: Value = serde_json::from_str(&ok.text().unwrap()).unwrap();
        assert_eq!(body["result"]["isError"], false);
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("created-1"), "{text}");

        handle.stop();
    }
}
