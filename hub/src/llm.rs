use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::{info, warn};
use url::Url;

use crate::config::{AppConfig, LlmConfig, LlmProtocol, SpeakerConfig, ThinkingMode};
use crate::tools::{ToolContext, ToolSpec, TurnSideEffects};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ChatReply {
    pub text: String,
    pub model: String,
    pub profile_name: Option<String>,
    pub should_end: bool,
    pub started_new_music: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectionTestResult {
    pub model: String,
    pub protocol: String,
    pub reply: String,
    pub latency_ms: u64,
}

struct ConversationState {
    turns: Vec<(String, String)>,
    last_active: Instant,
}

pub struct LlmEngine {
    http: Client,
    tools: Arc<ToolContext>,
    sessions: Mutex<HashMap<String, ConversationState>>,
}

impl LlmEngine {
    pub fn new(http: Client, tools: Arc<ToolContext>) -> Self {
        Self {
            http,
            tools,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub async fn reset_session(&self, speaker_id: &str) {
        self.sessions.lock().await.remove(speaker_id);
    }

    pub async fn reset_all_sessions(&self) {
        self.sessions.lock().await.clear();
    }

    pub async fn fetch_models(
        &self,
        protocol: LlmProtocol,
        base_url: &str,
        api_key: &str,
        timeout_secs: u64,
    ) -> anyhow::Result<Vec<ModelOption>> {
        let trimmed = base_url.trim();
        if trimmed.is_empty() {
            bail!("请先填写 Base URL");
        }
        let parsed = Url::parse(trimmed).map_err(|e| anyhow!("Base URL 格式无效: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("Base URL 仅支持 http:// 或 https://");
        }

        let timeout = Duration::from_secs(timeout_secs.clamp(5, 30));
        let has_key = !api_key.trim().is_empty() && api_key.trim() != "EMPTY";

        match protocol {
            LlmProtocol::Openai => {
                let norm = normalize_openai_base(trimmed);
                let primary_url = format!("{norm}/models");
                let mut req = self.http.get(&primary_url).timeout(timeout);
                if has_key {
                    req = req.bearer_auth(api_key.trim());
                }
                let resp = req.send().await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();

                if status.is_success() {
                    let raw = parse_json_body(status, &body, "OpenAI /models")?;
                    let models = parse_model_list(&raw);
                    if !models.is_empty() {
                        return Ok(models);
                    }
                    bail!("接口返回成功，但模型列表为空");
                }

                // Fallback 1: Ollama native /api/tags when /v1/models returns 404
                if status == StatusCode::NOT_FOUND {
                    let origin = parsed.origin().ascii_serialization();
                    if !origin.is_empty() && origin != "null" {
                        let ollama_url = format!("{origin}/api/tags");
                        let mut oreq = self.http.get(&ollama_url).timeout(timeout);
                        if has_key {
                            oreq = oreq.bearer_auth(api_key.trim());
                        }
                        if let Ok(oresp) = oreq.send().await {
                            if oresp.status().is_success() {
                                let obody = oresp.text().await.unwrap_or_default();
                                if let Ok(oraw) = serde_json::from_str::<Value>(&obody) {
                                    let models = parse_model_list(&oraw);
                                    if !models.is_empty() {
                                        return Ok(models);
                                    }
                                }
                            }
                        }
                    }
                    // Fallback 2: custom prefix missing /v1 (e.g. https://proxy.example.com/custom -> /custom/v1/models)
                    if !norm.ends_with("/v1") {
                        let v1_url = format!("{norm}/v1/models");
                        let mut vreq = self.http.get(&v1_url).timeout(timeout);
                        if has_key {
                            vreq = vreq.bearer_auth(api_key.trim());
                        }
                        if let Ok(vresp) = vreq.send().await {
                            if vresp.status().is_success() {
                                let vbody = vresp.text().await.unwrap_or_default();
                                if let Ok(vraw) = serde_json::from_str::<Value>(&vbody) {
                                    let models = parse_model_list(&vraw);
                                    if !models.is_empty() {
                                        return Ok(models);
                                    }
                                }
                            }
                        }
                    }
                }

                bail!(
                    "获取模型失败 ({status}): {}",
                    summarize_error_body(&body)
                );
            }
            LlmProtocol::Anthropic => {
                let norm = normalize_anthropic_base(trimmed);
                let url = format!("{norm}/models?limit=100");
                let mut req = self
                    .http
                    .get(&url)
                    .header("anthropic-version", "2023-06-01")
                    .timeout(timeout);
                if has_key {
                    req = req.header("x-api-key", api_key.trim());
                }
                let resp = req.send().await?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    bail!(
                        "获取 Anthropic 模型失败 ({status}): {}",
                        summarize_error_body(&body)
                    );
                }
                let raw = parse_json_body(status, &body, "Anthropic /models")?;
                let models = parse_model_list(&raw);
                if models.is_empty() {
                    bail!("Anthropic 接口返回成功，但模型列表为空");
                }
                Ok(models)
            }
        }
    }

    #[cfg(test)]
    pub async fn test_connection(
        &self,
        cfg: &AppConfig,
        prompt: Option<&str>,
    ) -> anyhow::Result<ConnectionTestResult> {
        self.test_connection_with(cfg, &cfg.llm, prompt).await
    }

    pub async fn test_connection_with(
        &self,
        cfg: &AppConfig,
        llm_cfg: &LlmConfig,
        prompt: Option<&str>,
    ) -> anyhow::Result<ConnectionTestResult> {
        if llm_cfg.base_url.trim().is_empty() {
            bail!("请先填写 Base URL");
        }
        if llm_cfg.model.trim().is_empty() {
            bail!("请先填写或获取模型名称");
        }

        let probe_speaker = SpeakerConfig {
            id: "test".to_string(),
            name: "测试控制台".to_string(),
            partial_hijack: false,
            llm_bypass: false,
            ..Default::default()
        };
        let user_prompt = prompt
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("请仅回复四个字：连接正常");
        let system = "你是一个连通性测试助手，请简短直接回复。";
        let mut side_effects = TurnSideEffects::default();
        let started = Instant::now();
        let reply = match llm_cfg.protocol {
            LlmProtocol::Openai => {
                self.run_openai(
                    cfg,
                    llm_cfg,
                    &probe_speaker,
                    system,
                    &[],
                    user_prompt,
                    &[],
                    &mut side_effects,
                )
                .await?
            }
            LlmProtocol::Anthropic => {
                self.run_anthropic(
                    cfg,
                    llm_cfg,
                    &probe_speaker,
                    system,
                    &[],
                    user_prompt,
                    &[],
                    &mut side_effects,
                )
                .await?
            }
        };
        let latency_ms = started.elapsed().as_millis() as u64;
        let protocol = match llm_cfg.protocol {
            LlmProtocol::Openai => "openai",
            LlmProtocol::Anthropic => "anthropic",
        };
        Ok(ConnectionTestResult {
            model: llm_cfg.model.clone(),
            protocol: protocol.to_string(),
            reply,
            latency_ms,
        })
    }

    #[cfg(test)]
    pub async fn chat(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        user_text: &str,
    ) -> anyhow::Result<ChatReply> {
        self.chat_with_profile(cfg, speaker, user_text, None).await
    }

    pub async fn chat_with_profile(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        user_text: &str,
        override_profile: Option<&str>,
    ) -> anyhow::Result<ChatReply> {
        let (profile_id, profile_name, llm_cfg) = cfg.llm_config_for_turn(speaker, override_profile);
        if !llm_cfg.enabled {
            return Ok(ChatReply {
                text: format!(
                    "已收到你的指令：{}。当前尚未在配置文件中启用大模型。",
                    user_text
                ),
                model: String::new(),
                profile_name,
                should_end: true,
                started_new_music: false,
            });
        }

        let history = self.load_history(&llm_cfg, &speaker.id).await;
        let specs = self.tools.tool_specs(cfg).await;
        let ha_hint = if cfg.home_assistant.rest.enabled {
            "\nHome Assistant 已启用：控制全屋灯、开关、空调、窗帘、插座等智能家居设备时，必须优先调用 ha_search 搜索实体（不建议限制 domain，因墙壁开关灯常属于 switch 域），拿到 entity_id 后直接调用 ha_call_service 执行，不要多调一次 ha_get_state，也不要因当前 state 与目标相同而跳过执行；仅已配置的传统红外遥控设备才调用 ir_send。"
        } else {
            ""
        };
        let system = format!(
            "{}\n当前说话的音箱：{}（房间：{}）。{}",
            llm_cfg.system_prompt.trim(),
            speaker.name,
            if speaker.room.is_empty() {
                "未指定"
            } else {
                &speaker.room
            },
            ha_hint
        );

        let mut side_effects = TurnSideEffects::default();
        let started = Instant::now();
        let text = match llm_cfg.protocol {
            LlmProtocol::Openai => {
                self.run_openai(
                    cfg,
                    &llm_cfg,
                    speaker,
                    &system,
                    &history,
                    user_text,
                    &specs,
                    &mut side_effects,
                )
                .await?
            }
            LlmProtocol::Anthropic => {
                self.run_anthropic(
                    cfg,
                    &llm_cfg,
                    speaker,
                    &system,
                    &history,
                    user_text,
                    &specs,
                    &mut side_effects,
                )
                .await?
            }
        };
        let latency_ms = started.elapsed().as_millis() as u64;
        info!(
            speaker = %speaker.id,
            profile = profile_id.as_deref().unwrap_or("default"),
            model = %llm_cfg.model,
            base_url = %llm_cfg.base_url,
            latency_ms,
            reply_chars = text.chars().count(),
            "[LLM_OK]"
        );

        if side_effects.should_end_conversation {
            self.reset_session(&speaker.id).await;
        } else {
            self.save_turn(&llm_cfg, &speaker.id, user_text, &text).await;
        }

        Ok(ChatReply {
            text,
            model: llm_cfg.model.clone(),
            profile_name,
            should_end: side_effects.should_end_conversation,
            started_new_music: side_effects.started_new_music,
        })
    }

    async fn load_history(&self, llm_cfg: &LlmConfig, speaker_id: &str) -> Vec<(String, String)> {
        let mut map = self.sessions.lock().await;
        let idle = Duration::from_secs(llm_cfg.session_idle_secs.max(30));
        if let Some(st) = map.get(speaker_id) {
            if st.last_active.elapsed() <= idle {
                return st.turns.clone();
            }
            map.remove(speaker_id);
        }
        Vec::new()
    }

    async fn save_turn(
        &self,
        llm_cfg: &LlmConfig,
        speaker_id: &str,
        user: &str,
        assistant: &str,
    ) {
        let mut map = self.sessions.lock().await;
        let st = map
            .entry(speaker_id.to_string())
            .or_insert_with(|| ConversationState {
                turns: Vec::new(),
                last_active: Instant::now(),
            });
        st.turns.push((user.to_string(), assistant.to_string()));
        let max = llm_cfg.max_history_turns.max(1);
        if st.turns.len() > max {
            let excess = st.turns.len() - max;
            st.turns.drain(0..excess);
        }
        st.last_active = Instant::now();
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_openai(
        &self,
        cfg: &AppConfig,
        llm_cfg: &LlmConfig,
        speaker: &SpeakerConfig,
        system: &str,
        history: &[(String, String)],
        user_text: &str,
        specs: &[ToolSpec],
        side_effects: &mut TurnSideEffects,
    ) -> anyhow::Result<String> {
        let mut messages = vec![json!({ "role": "system", "content": system })];
        for (u, a) in history {
            messages.push(json!({ "role": "user", "content": u }));
            messages.push(json!({ "role": "assistant", "content": a }));
        }
        messages.push(json!({ "role": "user", "content": user_text }));

        let tools_json: Vec<Value> = specs
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters
                    }
                })
            })
            .collect();

        let url = format!("{}/chat/completions", normalize_openai_base(&llm_cfg.base_url));
        let timeout = Duration::from_secs(llm_cfg.timeout_secs.max(5));
        let is_official_openai = llm_cfg.base_url.contains("api.openai.com");
        let model_lower = llm_cfg.model.to_ascii_lowercase();
        let is_openai_reasoning = model_lower.starts_with("o1")
            || model_lower.starts_with("o3")
            || model_lower.starts_with("o4")
            || model_lower.starts_with("gpt-5");
        let mut allow_vendor_thinking_flag = !is_official_openai && !is_openai_reasoning;
        let has_key = !llm_cfg.api_key.trim().is_empty() && llm_cfg.api_key.trim() != "EMPTY";

        for round in 0..4 {
            let mut body = json!({
                "model": llm_cfg.model,
                "messages": messages,
            });
            if is_openai_reasoning {
                body["max_completion_tokens"] = json!(llm_cfg.max_tokens);
            } else {
                body["max_tokens"] = json!(llm_cfg.max_tokens);
                body["temperature"] = json!(llm_cfg.temperature);
            }
            match llm_cfg.thinking.mode {
                ThinkingMode::Disabled => {
                    if is_openai_reasoning {
                        body["reasoning_effort"] = json!("low");
                    } else if allow_vendor_thinking_flag {
                        body["enable_thinking"] = Value::Bool(false);
                    }
                }
                ThinkingMode::Enabled => {
                    if is_openai_reasoning {
                        body["reasoning_effort"] = json!("medium");
                    } else if allow_vendor_thinking_flag {
                        body["enable_thinking"] = Value::Bool(true);
                    }
                }
                ThinkingMode::Auto => {}
            }
            if !tools_json.is_empty() {
                body["tools"] = Value::Array(tools_json.clone());
            }

            let mut req = self.http.post(&url).timeout(timeout).json(&body);
            if has_key {
                req = req.bearer_auth(llm_cfg.api_key.trim());
            }
            let resp = req.send().await?;
            let mut status = resp.status();
            let mut body_text = resp.text().await.unwrap_or_default();

            // Auto-fallback if an OpenAI-compatible gateway rejects `enable_thinking`
            if !status.is_success()
                && body.get("enable_thinking").is_some()
                && body_text.contains("enable_thinking")
            {
                warn!("LLM gateway rejected `enable_thinking`; retrying without vendor field");
                allow_vendor_thinking_flag = false;
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("enable_thinking");
                }
                let mut retry_req = self.http.post(&url).timeout(timeout).json(&body);
                if has_key {
                    retry_req = retry_req.bearer_auth(llm_cfg.api_key.trim());
                }
                let retry = retry_req.send().await?;
                status = retry.status();
                body_text = retry.text().await.unwrap_or_default();
            }

            if !status.is_success() {
                bail!(
                    "OpenAI API error ({status}): {}",
                    summarize_error_body(&body_text)
                );
            }
            let raw = parse_json_body(status, &body_text, "OpenAI")?;

            let msg = raw
                .pointer("/choices/0/message")
                .cloned()
                .ok_or_else(|| anyhow!("OpenAI response missing choices[0].message"))?;

            if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                if !calls.is_empty() {
                    messages.push(msg.clone());
                    for call in calls {
                        let call_id = call.get("id").and_then(Value::as_str).unwrap_or("call_0");
                        let fname = call
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let fargs_str = call
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}");
                        let fargs: Value =
                            serde_json::from_str(fargs_str).unwrap_or_else(|_| json!({}));
                        info!(speaker = %speaker.id, tool = fname, args = %fargs, round, "executing OpenAI tool call");
                        let output = self
                            .tools
                            .execute(cfg, speaker, fname, fargs, side_effects)
                            .await;
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": output
                        }));
                    }
                    continue;
                }
            }

            return Ok(extract_openai_text(&msg));
        }

        warn!(speaker = %speaker.id, "exceeded max tool-call rounds");
        Ok("操作已处理完成。".to_string())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_anthropic(
        &self,
        cfg: &AppConfig,
        llm_cfg: &LlmConfig,
        speaker: &SpeakerConfig,
        system: &str,
        history: &[(String, String)],
        user_text: &str,
        specs: &[ToolSpec],
        side_effects: &mut TurnSideEffects,
    ) -> anyhow::Result<String> {
        let mut messages = Vec::new();
        for (u, a) in history {
            messages.push(json!({ "role": "user", "content": u }));
            messages.push(json!({ "role": "assistant", "content": a }));
        }
        messages.push(json!({ "role": "user", "content": user_text }));

        let tools_json: Vec<Value> = specs
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters
                })
            })
            .collect();

        let url = format!("{}/messages", normalize_anthropic_base(&llm_cfg.base_url));
        let timeout = Duration::from_secs(llm_cfg.timeout_secs.max(5));
        let mut allow_anthropic_thinking_disabled = true;

        for round in 0..4 {
            let mut body = json!({
                "model": llm_cfg.model,
                "system": system,
                "messages": messages,
                "max_tokens": llm_cfg.max_tokens
            });
            match llm_cfg.thinking.mode {
                ThinkingMode::Disabled => {
                    body["temperature"] = json!(llm_cfg.temperature);
                    if allow_anthropic_thinking_disabled {
                        body["thinking"] = json!({ "type": "disabled" });
                    }
                }
                ThinkingMode::Enabled => {
                    // Anthropic requires budget_tokens >= 1024 and max_tokens > budget_tokens.
                    let budget = llm_cfg.thinking.budget_tokens.max(1024);
                    let effective_max_tokens = llm_cfg.max_tokens.max(budget + 256);
                    body["max_tokens"] = json!(effective_max_tokens);
                    body["thinking"] = json!({
                        "type": "enabled",
                        "budget_tokens": budget
                    });
                }
                ThinkingMode::Auto => {
                    body["temperature"] = json!(llm_cfg.temperature);
                }
            }
            if !tools_json.is_empty() {
                body["tools"] = Value::Array(tools_json.clone());
            }

            let resp = self
                .http
                .post(&url)
                .header("x-api-key", llm_cfg.api_key.trim())
                .header("anthropic-version", "2023-06-01")
                .timeout(timeout)
                .json(&body)
                .send()
                .await?;
            let mut status = resp.status();
            let mut body_text = resp.text().await.unwrap_or_default();

            if !status.is_success()
                && llm_cfg.thinking.mode == ThinkingMode::Disabled
                && body.get("thinking").is_some()
                && body_text.contains("thinking")
            {
                warn!("Anthropic gateway rejected `thinking.disabled`; retrying without field");
                allow_anthropic_thinking_disabled = false;
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("thinking");
                }
                let retry = self
                    .http
                    .post(&url)
                    .header("x-api-key", llm_cfg.api_key.trim())
                    .header("anthropic-version", "2023-06-01")
                    .timeout(timeout)
                    .json(&body)
                    .send()
                    .await?;
                status = retry.status();
                body_text = retry.text().await.unwrap_or_default();
            }

            if !status.is_success() {
                bail!(
                    "Anthropic API error ({status}): {}",
                    summarize_error_body(&body_text)
                );
            }
            let raw = parse_json_body(status, &body_text, "Anthropic")?;

            let content = raw
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut tool_results = Vec::new();
            let mut text_parts = Vec::new();

            for block in &content {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            text_parts.push(t.to_string());
                        }
                    }
                    Some("tool_use") => {
                        let id = block.get("id").and_then(Value::as_str).unwrap_or("tu_0");
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        info!(speaker = %speaker.id, tool = name, args = %input, round, "executing Anthropic tool call");
                        let output = self
                            .tools
                            .execute(cfg, speaker, name, input, side_effects)
                            .await;
                        tool_results.push(json!({
                            "type": "tool_result",
                            "tool_use_id": id,
                            "content": output
                        }));
                    }
                    _ => {}
                }
            }

            if !tool_results.is_empty() {
                messages.push(json!({ "role": "assistant", "content": content }));
                messages.push(json!({ "role": "user", "content": tool_results }));
                continue;
            }

            return Ok(text_parts.join("").trim().to_string());
        }

        Ok("操作已处理完成。".to_string())
    }
}

pub fn normalize_openai_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let stripped = trimmed
        .strip_suffix("/chat/completions")
        .or_else(|| trimmed.strip_suffix("/models"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if let Ok(parsed) = Url::parse(stripped) {
        if parsed.path().is_empty() || parsed.path() == "/" {
            return format!("{stripped}/v1");
        }
    }
    stripped.to_string()
}

pub fn normalize_anthropic_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let stripped = trimmed
        .strip_suffix("/messages")
        .or_else(|| trimmed.strip_suffix("/models"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if let Ok(parsed) = Url::parse(stripped) {
        if parsed.path().is_empty() || parsed.path() == "/" {
            return format!("{stripped}/v1");
        }
    }
    stripped.to_string()
}

fn parse_json_body(status: StatusCode, body: &str, provider: &str) -> anyhow::Result<Value> {
    serde_json::from_str::<Value>(body).map_err(|err| {
        anyhow!(
            "{provider} 返回非 JSON 响应 ({status}): {} ({err})",
            summarize_error_body(body)
        )
    })
}

fn summarize_error_body(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = v
            .pointer("/error/message")
            .or_else(|| v.get("message"))
            .or_else(|| v.get("detail"))
            .and_then(Value::as_str)
        {
            let trimmed = msg.trim();
            if !trimmed.is_empty() {
                return truncate_chars(trimmed, 240);
            }
        }
    }
    let compact: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        "empty response body".to_string()
    } else {
        truncate_chars(&compact, 240)
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars).collect();
    format!("{prefix}...")
}

fn extract_openai_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for blk in blocks {
                if let Some(s) = blk.as_str() {
                    parts.push(s);
                } else if let Some(s) = blk.get("text").and_then(Value::as_str) {
                    parts.push(s);
                }
            }
            parts.join("").trim().to_string()
        }
        _ => String::new(),
    }
}

fn parse_model_list(raw: &Value) -> Vec<ModelOption> {
    let mut items = Vec::new();
    let arr = raw
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| raw.get("models").and_then(Value::as_array))
        .or_else(|| raw.as_array());

    let Some(arr) = arr else {
        return items;
    };

    let mut seen = HashSet::new();
    for entry in arr {
        let (id_opt, label_opt) = if let Some(s) = entry.as_str() {
            (Some(s), None)
        } else {
            let id = entry
                .get("id")
                .or_else(|| entry.get("name"))
                .or_else(|| entry.get("model"))
                .and_then(Value::as_str);
            let label = entry
                .get("display_name")
                .or_else(|| entry.get("displayName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            (id, label)
        };

        let Some(raw_id) = id_opt else { continue };
        let clean_id = raw_id.trim().strip_prefix("models/").unwrap_or(raw_id.trim());
        if clean_id.is_empty() || !seen.insert(clean_id.to_string()) {
            continue;
        }
        let label = label_opt
            .filter(|l| *l != clean_id)
            .map(ToString::to_string);
        items.push(ModelOption {
            id: clean_id.to_string(),
            label,
        });
    }

    items.sort_by(|a, b| a.id.to_ascii_lowercase().cmp(&b.id.to_ascii_lowercase()));
    items
}

pub fn sort_models_for_asr(mut models: Vec<ModelOption>) -> Vec<ModelOption> {
    fn is_audio_model(id: &str) -> bool {
        let lower = id.to_ascii_lowercase();
        [
            "whisper",
            "transcribe",
            "realtime",
            "asr",
            "paraformer",
            "sensevoice",
            "funasr",
            "speech",
            "stt",
            "audio",
        ]
        .iter()
        .any(|kw| lower.contains(kw))
    }
    models.sort_by(|a, b| {
        let pa = !is_audio_model(&a.id);
        let pb = !is_audio_model(&b.id);
        pa.cmp(&pb)
            .then_with(|| a.id.to_ascii_lowercase().cmp(&b.id.to_ascii_lowercase()))
    });
    models
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::net::TcpListener;
    use tokio::sync::RwLock;

    use crate::config::ThinkingConfig;
    use crate::protocol::SpeakerClient;
    use crate::tools::ha::HaClient;
    use crate::tools::mcp::McpManager;
    use crate::tools::music::MusicManager;
    use crate::tools::weather::WeatherService;
    use crate::tools::web_search::WebSearchService;

    fn test_config() -> AppConfig {
        serde_yaml::from_str("{}").unwrap()
    }

    fn make_test_engine(cfg: AppConfig) -> LlmEngine {
        let http = Client::new();
        let speaker_client = SpeakerClient::new();
        let music = Arc::new(MusicManager::new(http.clone(), speaker_client.clone()));
        let mcp = Arc::new(McpManager::new(http.clone()));
        let ha = Arc::new(HaClient::new(http.clone()));
        let weather = Arc::new(WeatherService::new(http.clone()));
        let web_search = Arc::new(WebSearchService::new(http.clone()));
        let tools = Arc::new(ToolContext {
            config: Arc::new(RwLock::new(cfg)),
            config_path: PathBuf::from("/tmp/xiaoai_hub_test_unused.yaml"),
            suppress_reload_until_ms: Arc::new(AtomicU64::new(0)),
            speaker_client,
            music,
            ha,
            mcp,
            weather,
            web_search,
        });
        LlmEngine::new(http, tools)
    }

    fn dummy_speaker() -> SpeakerConfig {
        SpeakerConfig {
            id: "lx06".to_string(),
            name: "小爱音箱Pro".to_string(),
            room: "客厅".to_string(),
            ip: "127.0.0.1".to_string(),
            model: "LX06".to_string(),
            mode: "llm".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn base_url_normalization_and_asr_sorting_work() {
        assert_eq!(
            normalize_openai_base("https://api.deepseek.com"),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            normalize_openai_base("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_openai_base("https://dashscope.aliyuncs.com/compatible-mode/v1/"),
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(
            normalize_anthropic_base("https://api.anthropic.com"),
            "https://api.anthropic.com/v1"
        );
        assert_eq!(
            normalize_anthropic_base("https://api.anthropic.com/v1/messages"),
            "https://api.anthropic.com/v1"
        );

        let sorted = sort_models_for_asr(vec![
            ModelOption { id: "gpt-4o".into(), label: None },
            ModelOption { id: "whisper-1".into(), label: None },
            ModelOption { id: "gpt-4o-mini-transcribe".into(), label: None },
        ]);
        assert_eq!(sorted[0].id, "gpt-4o-mini-transcribe");
        assert_eq!(sorted[1].id, "whisper-1");
        assert_eq!(sorted[2].id, "gpt-4o");
    }

    #[tokio::test]
    async fn mock_openai_models_and_ollama_fallback_work() {
        let app = Router::new().route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                assert_eq!(
                    headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer sk-test-123")
                );
                Json(json!({
                    "object": "list",
                    "data": [
                        { "id": "gpt-4o-mini" },
                        { "id": "deepseek-chat" },
                        { "id": "deepseek-chat" }
                    ]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let engine = make_test_engine(test_config());
        let models = engine
            .fetch_models(LlmProtocol::Openai, &format!("http://{addr}"), "sk-test-123", 10)
            .await
            .unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["deepseek-chat", "gpt-4o-mini"]
        );
        srv.abort();

        // Ollama /api/tags fallback when /v1/models returns 404
        let ollama_app = Router::new().route(
            "/api/tags",
            get(|| async {
                Json(json!({
                    "models": [
                        { "name": "qwen2.5:7b" },
                        { "name": "llama3.2:3b" }
                    ]
                }))
            }),
        );
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let _ = axum::serve(listener2, ollama_app).await;
        });
        let ollama_models = engine
            .fetch_models(LlmProtocol::Openai, &format!("http://{addr2}"), "", 10)
            .await
            .unwrap();
        assert_eq!(
            ollama_models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["llama3.2:3b", "qwen2.5:7b"]
        );
        srv2.abort();
    }

    #[tokio::test]
    async fn mock_openai_tool_call_array_content_and_reasoning_work() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                let c = calls_ref.clone();
                async move {
                    let model = req.get("model").and_then(Value::as_str).unwrap_or("");
                    if model == "o3-mini" {
                        assert!(req.get("max_completion_tokens").is_some());
                        assert!(req.get("max_tokens").is_none());
                        assert!(req.get("temperature").is_none());
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{
                                    "message": { "role": "assistant", "content": "连接正常" }
                                }]
                            })),
                        );
                    }
                    // Simulate gateway rejecting `enable_thinking` on first try
                    if req.get("enable_thinking").is_some() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error": { "message": "unknown parameter: enable_thinking" }
                            })),
                        );
                    }
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Round 0: invoke built-in get_current_time tool
                        (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": null,
                                        "tool_calls": [{
                                            "id": "call_time_1",
                                            "type": "function",
                                            "function": {
                                                "name": "get_current_time",
                                                "arguments": "{}"
                                            }
                                        }]
                                    }
                                }]
                            })),
                        )
                    } else {
                        // Verify tool output arrived in messages, return array content blocks
                        let msgs = req["messages"].as_array().unwrap();
                        assert!(msgs.iter().any(|m| m["role"] == "tool"));
                        (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": [
                                            { "type": "text", "text": "现在时间已查询完毕，" },
                                            { "type": "text", "text": "一切正常。" }
                                        ]
                                    }
                                }]
                            })),
                        )
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut cfg = test_config();
        cfg.llm.enabled = true;
        cfg.llm.protocol = LlmProtocol::Openai;
        cfg.llm.base_url = format!("http://{addr}");
        cfg.llm.api_key = "sk-mock".to_string();
        cfg.llm.model = "deepseek-chat".to_string();
        cfg.llm.thinking = ThinkingConfig {
            mode: ThinkingMode::Disabled,
            budget_tokens: 1024,
        };

        let engine = make_test_engine(cfg.clone());
        let reply = engine.chat(&cfg, &dummy_speaker(), "现在几点了").await.unwrap();
        assert_eq!(reply.text, "现在时间已查询完毕，一切正常。");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Reasoning model connectivity test
        cfg.llm.model = "o3-mini".to_string();
        let probe = engine.test_connection(&cfg, None).await.unwrap();
        assert_eq!(probe.reply, "连接正常");
        srv.abort();
    }

    #[tokio::test]
    async fn mock_anthropic_models_thinking_tool_call_and_non_json_error_work() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let app = Router::new()
            .route(
                "/v1/models",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("x-api-key").and_then(|v| v.to_str().ok()),
                        Some("sk-ant-mock")
                    );
                    assert_eq!(
                        headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
                        Some("2023-06-01")
                    );
                    Json(json!({
                        "data": [
                            { "id": "claude-sonnet-4-20250514", "display_name": "Claude Sonnet 4" }
                        ]
                    }))
                }),
            )
            .route(
                "/v1/messages",
                post(move |Json(req): Json<Value>| {
                    let c = calls_ref.clone();
                    async move {
                        let model = req.get("model").and_then(Value::as_str).unwrap_or("");
                        if model == "trigger-502" {
                            return (
                                StatusCode::BAD_GATEWAY,
                                "<html><body>502 Bad Gateway</body></html>".to_string(),
                            );
                        }
                        // Verify thinking budget >= 1024 and max_tokens > budget_tokens
                        let budget = req.pointer("/thinking/budget_tokens").and_then(Value::as_u64).unwrap();
                        let max_tok = req.get("max_tokens").and_then(Value::as_u64).unwrap();
                        assert!(budget >= 1024);
                        assert!(max_tok > budget);

                        let n = c.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            (
                                StatusCode::OK,
                                json!({
                                    "content": [
                                        { "type": "thinking", "thinking": "check time" },
                                        {
                                            "type": "tool_use",
                                            "id": "tu_1",
                                            "name": "get_current_time",
                                            "input": {}
                                        }
                                    ]
                                })
                                .to_string(),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                json!({
                                    "content": [
                                        { "type": "text", "text": "已通过 Claude 查到当前时间。" }
                                    ]
                                })
                                .to_string(),
                            )
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut cfg = test_config();
        cfg.llm.enabled = true;
        cfg.llm.protocol = LlmProtocol::Anthropic;
        cfg.llm.base_url = format!("http://{addr}");
        cfg.llm.api_key = "sk-ant-mock".to_string();
        cfg.llm.model = "claude-sonnet-4-20250514".to_string();
        cfg.llm.max_tokens = 512; // deliberately smaller than 1024 to test auto-bump
        cfg.llm.thinking = ThinkingConfig {
            mode: ThinkingMode::Enabled,
            budget_tokens: 512, // deliberately < 1024 to test clamping
        };

        let engine = make_test_engine(cfg.clone());
        let models = engine
            .fetch_models(LlmProtocol::Anthropic, &cfg.llm.base_url, &cfg.llm.api_key, 10)
            .await
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "claude-sonnet-4-20250514");
        assert_eq!(models[0].label.as_deref(), Some("Claude Sonnet 4"));

        let reply = engine.chat(&cfg, &dummy_speaker(), "现在几点").await.unwrap();
        assert_eq!(reply.text, "已通过 Claude 查到当前时间。");

        // Verify HTML 502 error message stays readable
        cfg.llm.model = "trigger-502".to_string();
        let err = engine.test_connection(&cfg, None).await.unwrap_err().to_string();
        assert!(err.contains("502"));
        assert!(err.contains("Bad Gateway"));
        srv.abort();
    }

    #[tokio::test]
    async fn per_speaker_llm_profiles_route_to_distinct_apis_and_prompts() {
        use crate::config::LlmProfileConfig;

        let app_global = Router::new().route(
            "/v1/chat/completions",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(
                    headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer sk-global")
                );
                let model = body["model"].as_str().unwrap_or("");
                let sys = body["messages"][0]["content"].as_str().unwrap_or("");
                assert!(sys.contains("全局人设"));
                Json(json!({
                    "choices": [{ "message": { "role": "assistant", "content": format!("global:{model}") } }]
                }))
            }),
        );

        let app_custom = Router::new().route(
            "/v1/chat/completions",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(
                    headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer sk-bedroom")
                );
                let model = body["model"].as_str().unwrap_or("");
                let sys = body["messages"][0]["content"].as_str().unwrap_or("");
                assert!(sys.contains("卧室人设"));
                Json(json!({
                    "choices": [{ "message": { "role": "assistant", "content": format!("bedroom:{model}") } }]
                }))
            }),
        );

        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = l1.local_addr().unwrap();
        let s1 = tokio::spawn(async move {
            let _ = axum::serve(l1, app_global).await;
        });

        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = l2.local_addr().unwrap();
        let s2 = tokio::spawn(async move {
            let _ = axum::serve(l2, app_custom).await;
        });

        let mut cfg = test_config();
        cfg.llm.enabled = true;
        cfg.llm.protocol = LlmProtocol::Openai;
        cfg.llm.base_url = format!("http://{addr1}/v1");
        cfg.llm.api_key = "sk-global".into();
        cfg.llm.model = "global-model".into();
        cfg.llm.system_prompt = "全局人设".into();

        cfg.llm_profiles = vec![LlmProfileConfig {
            id: "bedroom_ai".into(),
            name: "卧室AI".into(),
            enabled: true,
            protocol: Some(LlmProtocol::Openai),
            base_url: format!("http://{addr2}/v1"),
            api_key: "sk-bedroom".into(),
            model: "bedroom-fast".into(),
            temperature: 0.4,
            max_tokens: 256,
            timeout_secs: 15,
            max_history_turns: 4,
            session_idle_secs: 120,
            thinking: ThinkingConfig::default(),
            system_prompt: "卧室人设".into(),
        }];

        let engine = make_test_engine(cfg.clone());
        let sp_living = SpeakerConfig {
            id: "lx06".into(),
            name: "客厅音箱".into(),
            room: "客厅".into(),
            ..Default::default()
        };
        let sp_bedroom = SpeakerConfig {
            id: "oh2p".into(),
            name: "卧室音箱".into(),
            room: "卧室".into(),
            llm_profile: "bedroom_ai".into(),
            ..Default::default()
        };

        let r1 = engine.chat(&cfg, &sp_living, "你好").await.unwrap();
        assert_eq!(r1.text, "global:global-model");
        assert_eq!(r1.model, "global-model");
        assert!(r1.profile_name.is_none());

        let r2 = engine.chat(&cfg, &sp_bedroom, "你好").await.unwrap();
        assert_eq!(r2.text, "bedroom:bedroom-fast");
        assert_eq!(r2.model, "bedroom-fast");
        assert_eq!(r2.profile_name.as_deref(), Some("卧室AI"));

        // Per-keyword override routes sp_living (normally global) to bedroom_ai for that turn
        let r3 = engine
            .chat_with_profile(&cfg, &sp_living, "你好", Some("bedroom_ai"))
            .await
            .unwrap();
        assert_eq!(r3.text, "bedroom:bedroom-fast");
        assert_eq!(r3.profile_name.as_deref(), Some("卧室AI"));

        s1.abort();
        s2.abort();
    }
}
