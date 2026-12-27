use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::{oneshot, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, info, warn};
use url::Url;

use crate::config::{AppConfig, McpServerConfig};
use crate::tools::ToolSpec;

#[derive(Clone)]
struct RegisteredTool {
    server_name: String,
    remote_name: String,
    spec: ToolSpec,
}

enum ServerTransport {
    StreamableHttp {
        url: String,
        token: String,
        timeout: Duration,
        session_id: Mutex<Option<String>>,
    },
    LegacySse {
        post_url: String,
        token: String,
        timeout: Duration,
        pending: Arc<Mutex<HashMap<u64, oneshot::Sender<anyhow::Result<Value>>>>>,
        reader: JoinHandle<()>,
    },
}

impl Drop for ServerTransport {
    fn drop(&mut self) {
        if let ServerTransport::LegacySse { reader, .. } = self {
            reader.abort();
        }
    }
}

const BUILTIN_TOOL_NAMES: &[&str] = &[
    "get_current_time",
    "get_time",
    "end_conversation",
    "ir_send",
    "music_search",
    "music_play",
    "music_add_queue",
    "music_add_random",
    "music_next",
    "music_previous",
    "music_status",
    "speaker_control",
    "get_weather",
    "web_search",
    "request_music_login_code",
    "submit_music_login_code",
    "ha_search",
    "ha_get_state",
    "ha_call_service",
];

struct ConnectedServer {
    transport: ServerTransport,
    next_id: AtomicU64,
}

impl ConnectedServer {
    async fn send_notification(&self, http: &Client, method: &str, params: Value) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        match &self.transport {
            ServerTransport::StreamableHttp {
                url,
                token,
                timeout: to,
                session_id,
            } => {
                let mut req = http
                    .post(url)
                    .header("Accept", "application/json, text/event-stream")
                    .header("Content-Type", "application/json")
                    .header("MCP-Protocol-Version", "2025-03-26")
                    .timeout(*to);
                if !token.trim().is_empty() {
                    req = req.bearer_auth(token.trim());
                }
                if let Some(sid) = session_id.lock().await.as_deref() {
                    req = req.header("Mcp-Session-Id", sid);
                }
                let _ = req.json(&payload).send().await;
            }
            ServerTransport::LegacySse {
                post_url,
                token,
                timeout: to,
                ..
            } => {
                let mut req = http
                    .post(post_url)
                    .header("Content-Type", "application/json")
                    .timeout(*to);
                if !token.trim().is_empty() {
                    req = req.bearer_auth(token);
                }
                let _ = req.json(&payload).send().await;
            }
        }
    }

    async fn call_rpc(&self, http: &Client, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        match &self.transport {
            ServerTransport::StreamableHttp {
                url,
                token,
                timeout: to,
                session_id,
            } => {
                let mut req = http
                    .post(url)
                    .header("Accept", "application/json, text/event-stream")
                    .header("Content-Type", "application/json")
                    .header("MCP-Protocol-Version", "2025-03-26")
                    .timeout(*to);
                if !token.trim().is_empty() {
                    req = req.bearer_auth(token.trim());
                }
                let had_session = {
                    let guard = session_id.lock().await;
                    if let Some(sid) = guard.as_deref() {
                        req = req.header("Mcp-Session-Id", sid);
                        true
                    } else {
                        false
                    }
                };
                let resp = req.json(&payload).send().await?;
                let status = resp.status();
                if let Some(sid) = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                {
                    *session_id.lock().await = Some(sid.to_string());
                }
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    if had_session
                        && method != "initialize"
                        && matches!(status.as_u16(), 400 | 401 | 404)
                    {
                        *session_id.lock().await = None;
                        bail!("MCP_SESSION_EXPIRED ({status})");
                    }
                    let snippet: String = body.chars().take(200).collect();
                    bail!("MCP HTTP {status}: {snippet}");
                }
                parse_json_or_sse(&body)
            }
            ServerTransport::LegacySse {
                post_url,
                token,
                timeout: to,
                pending,
                ..
            } => {
                let (tx, rx) = oneshot::channel();
                pending.lock().await.insert(id, tx);
                let mut req = http
                    .post(post_url)
                    .header("Content-Type", "application/json")
                    .timeout(*to);
                if !token.trim().is_empty() {
                    req = req.bearer_auth(token);
                }
                if let Err(err) = req.json(&payload).send().await.and_then(|r| r.error_for_status()) {
                    pending.lock().await.remove(&id);
                    return Err(err.into());
                }
                match timeout(*to, rx).await {
                    Ok(Ok(res)) => res,
                    Ok(Err(_)) => bail!("legacy SSE response channel closed"),
                    Err(_) => {
                        pending.lock().await.remove(&id);
                        bail!("legacy SSE RPC timeout for {method}");
                    }
                }
            }
        }
    }
}

/// Manages multiple MCP servers (Streamable HTTP + Legacy `/sse`), auto-expands remote tools
/// into first-class LLM tool definitions, and supports hot-reload refresh.
pub struct McpManager {
    http: Client,
    servers: RwLock<HashMap<String, Arc<ConnectedServer>>>,
    tools: RwLock<HashMap<String, RegisteredTool>>,
}

impl McpManager {
    pub fn new(http: Client) -> Self {
        Self {
            http,
            servers: RwLock::new(HashMap::new()),
            tools: RwLock::new(HashMap::new()),
        }
    }

    pub async fn sync_from_config(&self, cfg: &AppConfig) {
        let wanted = cfg.all_mcp_servers();
        let mut new_servers = HashMap::new();
        let mut new_tools = HashMap::new();

        for sc in wanted {
            if !sc.enabled || sc.url.trim().is_empty() {
                continue;
            }
            match connect_and_discover(&self.http, &sc).await {
                Ok((conn, discovered)) => {
                    let count = discovered.len();
                    new_servers.insert(sc.name.clone(), Arc::new(conn));
                    for tool in discovered {
                        let clean_tool = sanitize_tool_identifier(&tool.spec.name);
                        let clean_srv = sanitize_tool_identifier(&sc.name);
                        let mut key = if BUILTIN_TOOL_NAMES.contains(&clean_tool.as_str())
                            || new_tools.contains_key(&clean_tool)
                        {
                            sanitize_tool_identifier(&format!("{clean_srv}__{clean_tool}"))
                        } else {
                            clean_tool
                        };
                        if key.len() > 64 {
                            key.truncate(64);
                        }
                        let mut reg = tool;
                        reg.spec.name = key.clone();
                        new_tools.insert(key, reg);
                    }
                    info!(server = %sc.name, tools = count, "MCP server connected and tools expanded");
                }
                Err(err) => {
                    warn!(server = %sc.name, url = %sc.url, "MCP connect failed: {err:#}");
                }
            }
        }

        *self.servers.write().await = new_servers;
        *self.tools.write().await = new_tools;
    }

    pub async fn expanded_tool_specs(&self) -> Vec<ToolSpec> {
        self.tools
            .read()
            .await
            .values()
            .map(|t| t.spec.clone())
            .collect()
    }

    pub async fn has_tool(&self, name: &str) -> bool {
        self.tools.read().await.contains_key(name)
    }

    pub async fn call_tool(&self, tool_name: &str, args: Value) -> anyhow::Result<String> {
        let reg = self
            .tools
            .read()
            .await
            .get(tool_name)
            .cloned()
            .ok_or_else(|| anyhow!("MCP tool not found: {tool_name}"))?;
        let srv = self
            .servers
            .read()
            .await
            .get(&reg.server_name)
            .cloned()
            .ok_or_else(|| anyhow!("MCP server disconnected: {}", reg.server_name))?;

        let params = json!({
            "name": reg.remote_name,
            "arguments": args
        });
        let result = match srv.call_rpc(&self.http, "tools/call", params.clone()).await {
            Ok(v) => v,
            Err(err) if err.to_string().contains("MCP_SESSION_EXPIRED") => {
                warn!(server = %reg.server_name, "MCP session expired; re-initializing and retrying");
                let _ = srv
                    .call_rpc(
                        &self.http,
                        "initialize",
                        json!({
                            "protocolVersion": "2025-03-26",
                            "capabilities": {},
                            "clientInfo": { "name": "xiaoai-hub", "version": "0.1.0" }
                        }),
                    )
                    .await?;
                srv.send_notification(&self.http, "notifications/initialized", json!({}))
                    .await;
                srv.call_rpc(&self.http, "tools/call", params).await?
            }
            Err(err) => return Err(err),
        };
        Ok(format_mcp_tool_result(&result))
    }
}

async fn connect_and_discover(
    http: &Client,
    sc: &McpServerConfig,
) -> anyhow::Result<(ConnectedServer, Vec<RegisteredTool>)> {
    let to = Duration::from_secs(sc.timeout_secs.max(5));
    let transport = if is_legacy_sse_url(&sc.url) {
        connect_legacy_sse(http.clone(), &sc.url, &sc.token, to).await?
    } else {
        ServerTransport::StreamableHttp {
            url: sc.url.clone(),
            token: sc.token.clone(),
            timeout: to,
            session_id: Mutex::new(None),
        }
    };

    let conn = ConnectedServer {
        transport,
        next_id: AtomicU64::new(1),
    };

    let _ = conn
        .call_rpc(
            http,
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "xiaoai-hub", "version": "0.1.0" }
            }),
        )
        .await?;
    conn.send_notification(http, "notifications/initialized", json!({}))
        .await;

    let list_res = conn.call_rpc(http, "tools/list", json!({})).await?;
    let allowlist: HashSet<String> = sc.tools.iter().cloned().collect();
    let raw_tools = list_res
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut expanded = Vec::new();
    for item in raw_tools {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !allowlist.is_empty() && !allowlist.contains(name) {
            continue;
        }
        let desc = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = item
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        expanded.push(RegisteredTool {
            server_name: sc.name.clone(),
            remote_name: name.to_string(),
            spec: ToolSpec {
                name: name.to_string(),
                description: desc,
                parameters: params,
            },
        });
    }

    Ok((conn, expanded))
}

async fn connect_legacy_sse(
    http: Client,
    sse_url: &str,
    token: &str,
    to: Duration,
) -> anyhow::Result<ServerTransport> {
    let mut req = http.get(sse_url).header("Accept", "text/event-stream");
    if !token.trim().is_empty() {
        req = req.bearer_auth(token);
    }
    let resp = timeout(to, req.send()).await??.error_for_status()?;
    let mut byte_stream = resp.bytes_stream();

    let (ep_tx, ep_rx) = oneshot::channel::<anyhow::Result<String>>();
    let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<anyhow::Result<Value>>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let pending_bg = pending.clone();
    let base_url = sse_url.to_string();

    let reader = tokio::spawn(async move {
        let mut ep_tx = Some(ep_tx);
        let mut buf = String::new();
        let mut cur_event = String::new();
        let mut cur_data = String::new();

        while let Some(chunk) = byte_stream.next().await {
            let Ok(bytes) = chunk else { break };
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].trim_end_matches('\r').to_string();
                buf.drain(..=pos);
                if line.is_empty() {
                    if !cur_data.is_empty() {
                        if cur_event == "endpoint" {
                            if let Some(tx) = ep_tx.take() {
                                let resolved = Url::parse(&base_url)
                                    .and_then(|u| u.join(cur_data.trim()))
                                    .map(|u| u.to_string())
                                    .map_err(anyhow::Error::from);
                                let _ = tx.send(resolved);
                            }
                        } else if let Ok(v) = serde_json::from_str::<Value>(cur_data.trim()) {
                            if let Some(id) = v.get("id").and_then(Value::as_u64) {
                                if let Some(tx) = pending_bg.lock().await.remove(&id) {
                                    let _ = tx.send(unwrap_jsonrpc(v));
                                }
                            }
                        }
                    }
                    cur_event.clear();
                    cur_data.clear();
                } else if let Some(ev) = line.strip_prefix("event:") {
                    cur_event = ev.trim().to_string();
                } else if let Some(d) = line.strip_prefix("data:") {
                    if !cur_data.is_empty() {
                        cur_data.push('\n');
                    }
                    cur_data.push_str(d.trim());
                }
            }
        }
        debug!("legacy SSE stream ended");
    });

    let post_url = timeout(to, ep_rx)
        .await
        .map_err(|_| anyhow!("legacy SSE endpoint event timeout"))??
        ?;

    Ok(ServerTransport::LegacySse {
        post_url,
        token: token.to_string(),
        timeout: to,
        pending,
        reader,
    })
}

fn sanitize_tool_identifier(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            s.push(ch);
        } else {
            s.push('_');
        }
    }
    let trimmed = s.trim_matches('_');
    if trimmed.is_empty() {
        "mcp_tool".to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_legacy_sse_url(url: &str) -> bool {
    url.trim_end_matches('/').ends_with("/sse")
}

fn parse_json_or_sse(body: &str) -> anyhow::Result<Value> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed)?;
        return unwrap_jsonrpc(v);
    }
    for line in trimmed.lines().rev() {
        if let Some(data) = line.strip_prefix("data:") {
            let d = data.trim();
            if d.starts_with('{') {
                let v: Value = serde_json::from_str(d)?;
                return unwrap_jsonrpc(v);
            }
        }
    }
    let snippet: String = trimmed.chars().take(200).collect();
    Err(anyhow!("unexpected MCP response: {snippet}"))
}

fn format_mcp_tool_result(result: &Value) -> String {
    if let Some(blocks) = result.get("content").and_then(Value::as_array) {
        let texts: Vec<&str> = blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect();
        if !texts.is_empty() && texts.len() == blocks.len() {
            let joined = texts.join("\n");
            if result.get("isError").and_then(Value::as_bool) == Some(true) {
                return format!("ERROR: {joined}");
            }
            return joined;
        }
    }
    result.to_string()
}

fn unwrap_jsonrpc(v: Value) -> anyhow::Result<Value> {
    if let Some(err) = v.get("error") {
        bail!("MCP error: {err}");
    }
    Ok(v.get("result").cloned().unwrap_or(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    #[test]
    fn sanitizes_mcp_tool_names() {
        assert_eq!(sanitize_tool_identifier("ha.light/turn_on"), "ha_light_turn_on");
        assert_eq!(sanitize_tool_identifier("weather-3d"), "weather-3d");
        assert_eq!(sanitize_tool_identifier("///"), "mcp_tool");
    }

    #[tokio::test]
    async fn mock_mcp_streamable_http_discover_call_and_session_recovery_work() {
        let init_count = Arc::new(AtomicUsize::new(0));
        let call_count = Arc::new(AtomicUsize::new(0));
        let ic = init_count.clone();
        let cc = call_count.clone();

        let app = Router::new().route(
            "/api/mcp",
            post(move |headers: HeaderMap, Json(req): Json<Value>| {
                let ic = ic.clone();
                let cc = cc.clone();
                async move {
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" => {
                            let n = ic.fetch_add(1, Ordering::SeqCst) + 1;
                            let mut resp = Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "protocolVersion": "2025-03-26", "capabilities": {} }
                            }))
                            .into_response();
                            resp.headers_mut().insert(
                                "mcp-session-id",
                                HeaderValue::from_str(&format!("sess-{n}")).unwrap(),
                            );
                            resp
                        }
                        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
                        "tools/list" => Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "ac.set_temp",
                                    "description": "设置空调温度",
                                    "inputSchema": {"type": "object", "properties": {"temp": {"type": "integer"}}}
                                }]
                            }
                        }))
                        .into_response(),
                        "tools/call" => {
                            let sid = headers
                                .get("mcp-session-id")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("");
                            let attempt = cc.fetch_add(1, Ordering::SeqCst);
                            if attempt == 0 && sid == "sess-1" {
                                // Simulate server restart invalidating old session
                                return (StatusCode::NOT_FOUND, "session expired").into_response();
                            }
                            assert_eq!(sid, "sess-2");
                            let temp = req.pointer("/params/arguments/temp").and_then(Value::as_i64).unwrap();
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{"type": "text", "text": format!("空调已调至 {temp} 度")}]
                                }
                            }))
                            .into_response()
                        }
                        _ => StatusCode::BAD_REQUEST.into_response(),
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut cfg: AppConfig = serde_yaml::from_str("{}").unwrap();
        cfg.mcp.servers.push(McpServerConfig {
            name: "ha".into(),
            enabled: true,
            url: format!("http://{addr}/api/mcp"),
            token: "tok-1".into(),
            timeout_secs: 5,
            tools: vec![],
        });

        let mgr = McpManager::new(Client::new());
        mgr.sync_from_config(&cfg).await;
        assert!(mgr.has_tool("ac_set_temp").await);
        let res = mgr.call_tool("ac_set_temp", json!({"temp": 24})).await.unwrap();
        assert_eq!(res, "空调已调至 24 度");
        assert_eq!(init_count.load(Ordering::SeqCst), 2);
        srv.abort();
    }
}
