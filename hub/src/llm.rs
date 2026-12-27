use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::config::{AppConfig, LlmProtocol, SpeakerConfig, ThinkingMode};
use crate::tools::{ToolContext, ToolSpec, TurnSideEffects};

#[derive(Debug, Clone)]
pub struct ChatReply {
    pub text: String,
    pub should_end: bool,
    pub started_new_music: bool,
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

    pub async fn chat(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        user_text: &str,
    ) -> anyhow::Result<ChatReply> {
        if !cfg.llm.enabled {
            return Ok(ChatReply {
                text: format!(
                    "已收到你的指令：{}。当前尚未在配置文件中启用大模型。",
                    user_text
                ),
                should_end: true,
                started_new_music: false,
            });
        }

        let history = self.load_history(cfg, &speaker.id).await;
        let specs = self.tools.tool_specs(cfg).await;
        let system = format!(
            "{}\n当前说话的音箱：{}（房间：{}）。",
            cfg.llm.system_prompt.trim(),
            speaker.name,
            if speaker.room.is_empty() {
                "未指定"
            } else {
                &speaker.room
            }
        );

        let mut side_effects = TurnSideEffects::default();
        let text = match cfg.llm.protocol {
            LlmProtocol::Openai => {
                self.run_openai(
                    cfg,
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

        if side_effects.should_end_conversation {
            self.reset_session(&speaker.id).await;
        } else {
            self.save_turn(cfg, &speaker.id, user_text, &text).await;
        }

        Ok(ChatReply {
            text,
            should_end: side_effects.should_end_conversation,
            started_new_music: side_effects.started_new_music,
        })
    }

    async fn load_history(&self, cfg: &AppConfig, speaker_id: &str) -> Vec<(String, String)> {
        let mut map = self.sessions.lock().await;
        let idle = Duration::from_secs(cfg.llm.session_idle_secs.max(30));
        if let Some(st) = map.get(speaker_id) {
            if st.last_active.elapsed() <= idle {
                return st.turns.clone();
            }
            map.remove(speaker_id);
        }
        Vec::new()
    }

    async fn save_turn(&self, cfg: &AppConfig, speaker_id: &str, user: &str, assistant: &str) {
        let mut map = self.sessions.lock().await;
        let st = map
            .entry(speaker_id.to_string())
            .or_insert_with(|| ConversationState {
                turns: Vec::new(),
                last_active: Instant::now(),
            });
        st.turns.push((user.to_string(), assistant.to_string()));
        let max = cfg.llm.max_history_turns.max(1);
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

        let url = format!("{}/chat/completions", cfg.llm.base_url.trim_end_matches('/'));
        let timeout = Duration::from_secs(cfg.llm.timeout_secs.max(5));
        let is_official_openai = cfg.llm.base_url.contains("api.openai.com");
        let model_lower = cfg.llm.model.to_ascii_lowercase();
        let is_openai_reasoning = model_lower.starts_with("o1")
            || model_lower.starts_with("o3")
            || model_lower.starts_with("o4")
            || model_lower.starts_with("gpt-5");
        let mut allow_vendor_thinking_flag = !is_official_openai && !is_openai_reasoning;

        for round in 0..4 {
            let mut body = json!({
                "model": cfg.llm.model,
                "messages": messages,
                "max_tokens": cfg.llm.max_tokens
            });
            if !is_openai_reasoning {
                body["temperature"] = json!(cfg.llm.temperature);
            }
            match cfg.llm.thinking.mode {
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

            let resp = self
                .http
                .post(&url)
                .bearer_auth(&cfg.llm.api_key)
                .timeout(timeout)
                .json(&body)
                .send()
                .await?;
            let mut status = resp.status();
            let mut raw: Value = resp.json().await?;

            // Auto-fallback if an OpenAI-compatible gateway rejects `enable_thinking`
            if !status.is_success()
                && body.get("enable_thinking").is_some()
                && raw.to_string().contains("enable_thinking")
            {
                warn!("LLM gateway rejected `enable_thinking`; retrying without vendor field");
                allow_vendor_thinking_flag = false;
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("enable_thinking");
                }
                let retry = self
                    .http
                    .post(&url)
                    .bearer_auth(&cfg.llm.api_key)
                    .timeout(timeout)
                    .json(&body)
                    .send()
                    .await?;
                status = retry.status();
                raw = retry.json().await?;
            }

            if !status.is_success() {
                bail!("OpenAI API error ({status}): {raw}");
            }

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
                        info!(speaker = %speaker.id, tool = fname, round, "executing OpenAI tool call");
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

            let text = msg
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            return Ok(text);
        }

        warn!(speaker = %speaker.id, "exceeded max tool-call rounds");
        Ok("操作已处理完成。".to_string())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_anthropic(
        &self,
        cfg: &AppConfig,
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

        let url = format!("{}/messages", cfg.llm.base_url.trim_end_matches('/'));
        let timeout = Duration::from_secs(cfg.llm.timeout_secs.max(5));

        for round in 0..4 {
            let mut body = json!({
                "model": cfg.llm.model,
                "system": system,
                "messages": messages,
                "max_tokens": cfg.llm.max_tokens
            });
            match cfg.llm.thinking.mode {
                ThinkingMode::Disabled => {
                    body["temperature"] = json!(cfg.llm.temperature);
                    body["thinking"] = json!({ "type": "disabled" });
                }
                ThinkingMode::Enabled => {
                    let budget = cfg
                        .llm
                        .thinking
                        .budget_tokens
                        .min(cfg.llm.max_tokens.saturating_sub(64).max(128));
                    body["thinking"] = json!({
                        "type": "enabled",
                        "budget_tokens": budget
                    });
                }
                ThinkingMode::Auto => {
                    body["temperature"] = json!(cfg.llm.temperature);
                }
            }
            if !tools_json.is_empty() {
                body["tools"] = Value::Array(tools_json.clone());
            }

            let resp = self
                .http
                .post(&url)
                .header("x-api-key", &cfg.llm.api_key)
                .header("anthropic-version", "2023-06-01")
                .timeout(timeout)
                .json(&body)
                .send()
                .await?;
            let status = resp.status();
            let raw: Value = resp.json().await?;
            if !status.is_success() {
                bail!("Anthropic API error ({status}): {raw}");
            }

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
                        info!(speaker = %speaker.id, tool = name, round, "executing Anthropic tool call");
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
