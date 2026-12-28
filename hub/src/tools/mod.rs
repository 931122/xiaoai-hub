pub mod ha;
pub mod ir;
pub mod mcp;
pub mod music;
pub mod speaker;
pub mod weather;
pub mod web_search;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::config::{now_millis, AppConfig, SharedConfig, SpeakerConfig};
use crate::protocol::SpeakerClient;

use self::ha::HaClient;
use self::ir::{describe_ir_devices, send_ir_command};
use self::mcp::McpManager;
use self::music::MusicManager;
use self::speaker::{control_speaker, current_local_time};
use self::weather::WeatherService;
use self::web_search::WebSearchService;

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Default)]
pub struct TurnSideEffects {
    pub should_end_conversation: bool,
    pub end_reason: String,
    pub started_new_music: bool,
}

pub struct ToolContext {
    pub config: SharedConfig,
    pub config_path: PathBuf,
    pub suppress_reload_until_ms: Arc<AtomicU64>,
    pub speaker_client: SpeakerClient,
    pub music: Arc<MusicManager>,
    pub ha: Arc<HaClient>,
    pub mcp: Arc<McpManager>,
    pub weather: Arc<WeatherService>,
    pub web_search: Arc<WebSearchService>,
}

impl ToolContext {
    pub async fn tool_specs(&self, cfg: &AppConfig) -> Vec<ToolSpec> {
        let mut specs = vec![
            ToolSpec {
                name: "get_current_time".into(),
                description: "获取当前日期、时间和星期，可传 IANA 时区名如 Asia/Shanghai".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "timezone": { "type": "string", "description": "可选 IANA 时区名" }
                    },
                    "required": []
                }),
            },
            ToolSpec {
                name: "end_conversation".into(),
                description: "当用户表达结束或停止对话意图（如闭嘴、别说了、不用了、不用你、退下、没事了、算了、再见、拜拜、先这样、不聊了），或已完成单次任务无需继续追问时调用".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "reason": { "type": "string", "description": "结束原因" }
                    },
                    "required": []
                }),
            },
            ToolSpec {
                name: "ir_send".into(),
                description: format!(
                    "通过音箱本地红外发射器控制传统红外家电。当前已配置设备与按键：{}",
                    describe_ir_devices(cfg)
                ),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "device": { "type": "string", "description": "红外设备名称，例如 厨房灯" },
                        "command": { "type": "string", "description": "按键名，例如 开 或 关" }
                    },
                    "required": ["device", "command"]
                }),
            },
            ToolSpec {
                name: "music_search".into(),
                description: if crate::config::detect_host_capabilities().local_music {
                    "搜索本地曲库、Navidrome 或网易云中的歌曲列表".into()
                } else {
                    "搜索 Navidrome 或网易云中的歌曲列表".into()
                },
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "歌名或歌手关键词" },
                        "limit": { "type": "integer", "description": "最多返回条数，默认 5" }
                    },
                    "required": ["query"]
                }),
            },
            ToolSpec {
                name: "music_play".into(),
                description: "在当前音箱搜索并播放音乐（替换当前队列）；可传自然语言 query，也可直接传 music_search 返回的 song_id 精确播放；都留空则随机播放".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "歌名、歌手或关键词" },
                        "song_id": { "type": "string", "description": "music_search 返回的精确歌曲 id" }
                    },
                    "required": []
                }),
            },
            ToolSpec {
                name: "music_add_queue".into(),
                description: "将一个或多个歌曲加入当前播放队列稍后播放，不打断当前播放。支持一次传入多首（queries 或 song_ids 用换行/分号/逗号分隔）".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "单首或逗号分隔的歌名/歌手" },
                        "queries": { "type": "string", "description": "多首歌名/歌手（换行或分号分隔）" },
                        "song_ids": { "type": "string", "description": "music_search 返回的一个或多个 song_id（换行或分号分隔）" }
                    },
                    "required": []
                }),
            },
            ToolSpec {
                name: "music_add_random".into(),
                description: "随机挑选若干首歌曲加入当前播放队列".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "count": { "type": "integer", "description": "随机添加首数，默认 5" }
                    },
                    "required": []
                }),
            },
            ToolSpec {
                name: "music_next".into(),
                description: "切到播放队列的下一首歌曲".into(),
                parameters: json!({ "type": "object", "properties": {}, "required": [] }),
            },
            ToolSpec {
                name: "music_previous".into(),
                description: "回到播放历史的上一首歌曲".into(),
                parameters: json!({ "type": "object", "properties": {}, "required": [] }),
            },
            ToolSpec {
                name: "music_status".into(),
                description: "查看当前音箱正在播放的歌曲与播放队列状态".into(),
                parameters: json!({ "type": "object", "properties": {}, "required": [] }),
            },
            ToolSpec {
                name: "speaker_control".into(),
                description: "控制当前音箱音量，或暂停/继续/停止播放".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["pause", "play", "stop", "volume"]
                        },
                        "value": { "type": "integer", "description": "音量值 0-100（仅 action=volume 时使用）" }
                    },
                    "required": ["action"]
                }),
            },
        ];

        specs.push(ToolSpec {
            name: "get_weather".into(),
            description: "查询未来三天天气预报（已配和风天气优先走和风，否则走免费 Open-Meteo）；location 可传城市名或坐标，留空自动定位".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "location": { "type": "string", "description": "城市名（如北京、上海、杭州）或经纬度" }
                },
                "required": []
            }),
        });

        if cfg.agent.web_search.enabled {
            specs.push(ToolSpec {
                name: "web_search".into(),
                description: "联网实时搜索新闻、事实和最新资料".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "搜索关键词" },
                        "topic": { "type": "string", "description": "可选 general 或 news" },
                        "time_range": { "type": "string", "description": "可选 day / week / month / year" },
                        "max_results": { "type": "integer", "description": "结果数 1-5" }
                    },
                    "required": ["query"]
                }),
            });
        }

        if cfg.music.netease.enabled {
            specs.push(ToolSpec {
                name: "request_music_login_code".into(),
                description: "向配置的网易云手机号发送短信登录验证码".into(),
                parameters: json!({ "type": "object", "properties": {}, "required": [] }),
            });
            specs.push(ToolSpec {
                name: "submit_music_login_code".into(),
                description: "提交用户报出的网易云短信验证码完成登录".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "code": { "type": "string", "description": "短信数字验证码" }
                    },
                    "required": ["code"]
                }),
            });
        }

        if cfg.home_assistant.rest.enabled {
            specs.push(ToolSpec {
                name: "ha_search".into(),
                description: "搜索 Home Assistant 中的设备实体（同时按房间区域和设备名匹配），返回结果已包含 entity_id、friendly_name、area 与当前 state。注意：墙面智能开关控制的灯常为 switch 域，搜索时建议不传 domain；拿到 entity_id 后如需控制设备，直接调用 ha_call_service，无需再调用 ha_get_state".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "房间或设备名称关键词，例如 北卧室灯、北卧室空调、南卧室窗帘" },
                        "domain": { "type": "string", "description": "可选 domain（不确定时请留空）" }
                    },
                    "required": ["query"]
                }),
            });
            specs.push(ToolSpec {
                name: "ha_get_state".into(),
                description: "仅在用户明确询问设备当前状态/数值且尚未获取时使用；执行开关或调节控制时不要额外调用此工具".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "entity_id": { "type": "string" }
                    },
                    "required": ["entity_id"]
                }),
            });
            specs.push(ToolSpec {
                name: "ha_call_service".into(),
                description: "调用 Home Assistant 服务控制设备（先用 ha_search 获取准确 entity_id，domain 应与 entity_id 前缀一致如 switch/light/climate/cover）。收到开关/调节指令后应直接调用服务执行，不要因当前 state 与目标相同而跳过调用".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "domain": { "type": "string" },
                        "service": { "type": "string" },
                        "entity_id": { "type": "string" },
                        "data": { "type": "object" }
                    },
                    "required": ["domain", "service", "entity_id"]
                }),
            });
        }

        // Auto-expanded native tools from all connected MCP servers (Streamable HTTP + Legacy SSE)
        specs.extend(self.mcp.expanded_tool_specs().await);
        specs
    }

    pub async fn execute(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        name: &str,
        args: Value,
        side_effects: &mut TurnSideEffects,
    ) -> String {
        if self.mcp.has_tool(name).await {
            return match self.mcp.call_tool(name, args).await {
                Ok(v) => v,
                Err(e) => format!("ERROR: {e:#}"),
            };
        }

        let res: anyhow::Result<String> = match name {
            "get_current_time" | "get_time" => {
                let tz = args
                    .get("timezone")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&cfg.agent.timezone);
                Ok(current_local_time(tz))
            }
            "end_conversation" => {
                side_effects.should_end_conversation = true;
                side_effects.end_reason = args
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("user ended conversation")
                    .to_string();
                Ok("OK: conversation will end after this reply".to_string())
            }
            "get_weather" => {
                let loc = args.get("location").and_then(Value::as_str).unwrap_or("");
                self.weather
                    .get_weather(&cfg.agent.weather, loc)
                    .await
                    .map(|v| v.to_string())
            }
            "web_search" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let topic = args.get("topic").and_then(Value::as_str);
                let time_range = args.get("time_range").and_then(Value::as_str);
                let max_results = args.get("max_results").and_then(Value::as_u64).map(|n| n as usize);
                self.web_search
                    .search(&cfg.agent.web_search, q, topic, time_range, max_results)
                    .await
                    .map(|v| v.to_string())
            }
            "ir_send" => {
                let dev = args.get("device").and_then(Value::as_str).unwrap_or("");
                let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
                send_ir_command(cfg, &self.speaker_client, Some(&speaker.id), dev, cmd).await
            }
            "music_search" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(5).clamp(1, 20) as usize;
                self.music
                    .search_tracks(cfg, q, limit)
                    .await
                    .map(|v| serde_json::to_string(&v).unwrap_or_else(|_| "[]".into()))
            }
            "music_play" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
                let sid = args.get("song_id").and_then(Value::as_str).unwrap_or("").trim();
                let r = self.music.play_by_query_or_id(cfg, speaker, q, sid).await;
                if r.is_ok() {
                    side_effects.started_new_music = true;
                    side_effects.should_end_conversation = true;
                }
                r
            }
            "music_add_queue" => {
                let queries = args
                    .get("queries")
                    .and_then(Value::as_str)
                    .or_else(|| args.get("query").and_then(Value::as_str))
                    .unwrap_or("");
                let song_ids = args.get("song_ids").and_then(Value::as_str).unwrap_or("");
                self.music
                    .add_many_to_queue(cfg, speaker, queries, song_ids)
                    .await
            }
            "music_add_random" => {
                let count = args.get("count").and_then(Value::as_u64).unwrap_or(5) as usize;
                self.music.add_random_to_queue(cfg, speaker, count).await
            }
            "music_next" => {
                let r = self.music.play_next(cfg, speaker).await;
                if r.is_ok() {
                    side_effects.started_new_music = true;
                    side_effects.should_end_conversation = true;
                }
                r
            }
            "music_previous" => {
                let r = self.music.play_previous(cfg, speaker).await;
                if r.is_ok() {
                    side_effects.started_new_music = true;
                    side_effects.should_end_conversation = true;
                }
                r
            }
            "music_status" => Ok(self.music.status(&speaker.id).await.to_string()),
            "request_music_login_code" => self
                .music
                .netease_request_code(&cfg.music.netease)
                .await
                .map(|v| v.to_string()),
            "submit_music_login_code" => {
                let code = args.get("code").and_then(Value::as_str).unwrap_or("");
                let res = self
                    .music
                    .netease_submit_code(&cfg.music.netease, code)
                    .await;
                if let Ok(ref data) = res {
                    if let Some(cookie) = data.get("cookie").and_then(Value::as_str) {
                        if !cookie.trim().is_empty() {
                            let updated = {
                                let mut guard = self.config.write().await;
                                guard.music.netease.cookie = cookie.trim().to_string();
                                guard.clone()
                            };
                            self.suppress_reload_until_ms
                                .store(now_millis() + 2000, Ordering::Relaxed);
                            let _ = updated.save_atomic(&self.config_path);
                        }
                    }
                }
                res.map(|v| {
                    json!({
                        "ok": v.get("ok").and_then(Value::as_bool).unwrap_or(true),
                        "message": v.get("message").and_then(Value::as_str).unwrap_or("登录成功")
                    })
                    .to_string()
                })
            }
            "speaker_control" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("");
                let value = args.get("value").and_then(Value::as_i64);
                match action {
                    "pause" => self.music.pause(cfg, speaker).await,
                    "play" => {
                        let r = self.music.resume(cfg, speaker).await;
                        if r.is_ok() {
                            side_effects.started_new_music = true;
                            side_effects.should_end_conversation = true;
                        }
                        r
                    }
                    "stop" => self.music.stop(cfg, speaker).await,
                    _ => control_speaker(cfg, &self.speaker_client, speaker, action, value).await,
                }
            }
            "ha_search" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                let domain = args.get("domain").and_then(Value::as_str);
                self.ha
                    .rest_search_entities(&cfg.home_assistant.rest, q, domain)
                    .await
                    .map(|v| v.to_string())
            }
            "ha_get_state" => {
                let eid = args.get("entity_id").and_then(Value::as_str).unwrap_or("");
                self.ha
                    .rest_get_state(&cfg.home_assistant.rest, eid)
                    .await
                    .map(|v| v.to_string())
            }
            "ha_call_service" => {
                let domain = args.get("domain").and_then(Value::as_str).unwrap_or("");
                let service = args.get("service").and_then(Value::as_str).unwrap_or("");
                let eid = args.get("entity_id").and_then(Value::as_str).unwrap_or("");
                let data = args.get("data").cloned();
                self.ha
                    .rest_call_service(&cfg.home_assistant.rest, domain, service, eid, data)
                    .await
                    .map(|v| v.to_string())
            }
            other => Err(anyhow::anyhow!("未知工具: {other}")),
        };

        match res {
            Ok(ok) => ok,
            Err(err) => format!("ERROR: {err:#}"),
        }
    }
}
