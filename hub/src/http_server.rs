use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(any(feature = "ota", feature = "local-music"))]
use axum::body::Body;
#[cfg(feature = "ota")]
use axum::body::Bytes;
#[cfg(feature = "ota")]
use axum::extract::DefaultBodyLimit;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
#[cfg(any(feature = "ota", feature = "local-music"))]
use tokio::fs::File;
#[cfg(feature = "local-music")]
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
#[cfg(any(feature = "ota", feature = "local-music"))]
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

use crate::config::{
    detect_host_capabilities, detect_outbound_ipv4, normalize_mode, now_millis,
    write_atomic_string, AppConfig, BypassRuleEntry, BypassRuleRepr, HijackRuleEntry,
    HijackRuleRepr, LlmProtocol, SharedConfig, SpeakerConfig, ThinkingConfig,
};
use crate::discovery::{is_unknown_mac, parse_device_kv, DiscoveryManager, SPEAKER_CTRL_PORT};
use crate::events::EventLog;
use crate::llm::{sort_models_for_asr, LlmEngine};
#[cfg(feature = "ota")]
use crate::ota::{render_speaker_ota_hook_script, OtaManager};
use crate::protocol::SpeakerClient;
use crate::router::strip_hijack_prefix;
use crate::tools::ha::HaClient;
use crate::tools::ir::send_ir_command;
use crate::tools::mcp::McpManager;
use crate::tools::music::MusicManager;

const WEB_UI_HTML: &str = include_str!("../web/index.html");

#[derive(Clone)]
pub struct HttpState {
    pub config: SharedConfig,
    pub config_path: PathBuf,
    pub suppress_reload_until_ms: Arc<AtomicU64>,
    pub speaker_client: SpeakerClient,
    pub music: Arc<MusicManager>,
    pub mcp: Arc<McpManager>,
    pub ha: Arc<HaClient>,
    pub llm: Arc<LlmEngine>,
    pub events: Arc<EventLog>,
    #[cfg(feature = "ota")]
    pub ota: Arc<OtaManager>,
    pub discovery: Arc<DiscoveryManager>,
}

pub fn build_router(state: HttpState) -> Router {
    let api_routes = Router::new()
        .route("/api/config", get(api_get_config).put(api_put_config))
        .route("/api/config/raw", axum::routing::put(api_put_config_raw))
        .route("/api/events", get(api_get_events))
        .route("/api/speakers", get(list_speakers))
        .route("/api/discovery", get(api_discovery_list))
        .route("/api/discovery/scan", post(api_discovery_scan))
        .route("/api/discovery/adopt", post(api_discovery_adopt))
        .route("/api/speakers/{id}/unbind", post(api_unbind_speaker))
        .route("/api/llm/models", post(api_llm_models))
        .route("/api/llm/test", post(api_llm_test))
        .route("/api/asr/models", post(api_asr_models))
        .route("/api/ha/test", post(api_ha_test))
        .route("/api/mcp/tools", get(list_mcp_tools))
        .route("/api/mcp/refresh", post(api_mcp_refresh))
        .route("/api/music/rescan", post(api_music_rescan))
        .route("/api/netease/send_code", post(api_netease_send_code))
        .route("/api/netease/login", post(api_netease_login))
        .route("/api/hijack", get(api_get_hijack).post(api_update_hijack))
        .route("/api/bypass", get(api_get_bypass).post(api_update_bypass))
        .route("/api/mode", post(api_set_all_mode))
        .route("/api/speakers/{id}/mode", post(api_set_mode))
        .route(
            "/api/speakers/{id}/llm_profile",
            post(api_set_speaker_llm_profile),
        )
        .route(
            "/api/speakers/{id}/partial_hijack",
            post(api_set_partial_hijack),
        )
        .route("/api/speakers/{id}/llm_bypass", post(api_set_llm_bypass))
        .route("/api/speakers/{id}/hijack/test", post(api_test_hijack))
        .route("/api/speakers/{id}/bypass/test", post(api_test_bypass))
        .route("/api/speakers/{id}/tts", post(api_tts))
        .route("/api/speakers/{id}/ir", post(api_ir))
        .route("/api/speakers/{id}/ir/learn", post(api_ir_learn))
        .route("/api/speakers/{id}/ir/last", get(api_ir_last))
        .route("/api/speakers/{id}/play", post(api_play))
        .route("/api/speakers/{id}/media", post(api_media))
        .route(
            "/api/speakers/{id}/music",
            get(api_music_status).post(api_music_control),
        )
        .route("/api/speakers/{id}/volume", post(api_volume));

    #[cfg(feature = "ota")]
    let api_routes = api_routes
        .route("/api/speakers/{id}/ota_hook", post(api_set_speaker_ota_hook))
        .route("/api/ota/status", get(api_ota_status))
        .route("/api/ota/check", get(api_ota_check))
        .route("/api/ota/build", post(api_ota_build))
        .route(
            "/api/ota/upload",
            post(api_ota_upload).layer(DefaultBodyLimit::max(128 * 1024 * 1024)),
        )
        .route(
            "/api/ota/repack",
            post(api_ota_repack).layer(DefaultBodyLimit::max(128 * 1024 * 1024)),
        )
        .route("/api/ota/hook-script", get(api_ota_hook_script))
        .route("/api/ota/builds/{id}/{file}", get(api_ota_download))
        .route("/api/ota/builds/{id}/delete", post(api_ota_delete));

    let api_routes = api_routes.layer(middleware::from_fn_with_state(
        state.clone(),
        require_admin_auth,
    ));

    let root = Router::new()
        .route("/", get(serve_ui))
        .route("/health", get(health));

    #[cfg(feature = "local-music")]
    let root = root.route("/media/{track_id}", get(serve_media));

    root.merge(api_routes).with_state(state)
}

async fn require_admin_auth(
    State(state): State<HttpState>,
    req: Request,
    next: Next,
) -> Response {
    let expected = state.config.read().await.server.admin_token.trim().to_string();
    if expected.is_empty() {
        return next.run(req).await;
    }
    let headers = req.headers();
    let authorized = extract_request_token(headers).is_some_and(|tok| tok == expected);
    if authorized {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "ok": false,
            "auth_required": true,
            "error": "需要访问口令（admin_token）"
        })),
    )
        .into_response()
}

fn extract_request_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(v) = headers.get("x-admin-token").and_then(|v| v.to_str().ok()) {
        let t = v.trim();
        if !t.is_empty() {
            return Some(t);
        }
    }
    if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(bearer) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            let t = bearer.trim();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

pub async fn sync_runtime_with_config(
    cfg: &AppConfig,
    music: &MusicManager,
    mcp: &McpManager,
    client: &SpeakerClient,
) {
    music.refresh_local_index(cfg).await;
    mcp.sync_from_config(cfg).await;
    sync_speakers_with_config(cfg, client).await;
}

pub async fn sync_single_speaker(
    cfg: &AppConfig,
    sp: &crate::config::SpeakerConfig,
    client: &SpeakerClient,
) -> bool {
    if sp.ip.trim().is_empty() {
        return false;
    }
    let mut ok = true;
    if cfg.server.auto_register_nas {
        let udp_port = cfg.udp_listen_port();
        match client
            .connect_hub(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, udp_port)
            .await
        {
            Ok(reply) if !reply.starts_with("ERR") => {
                info!(speaker = %sp.id, ip = %sp.ip, udp_port, reply = %reply, "completed CONNECT handshake with speaker");
            }
            Ok(_legacy_err) => {
                if let Some(target) = derive_nas_udp_target(cfg, Some(&sp.ip)) {
                    if let Err(err) = client
                        .register_nas(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &target)
                        .await
                    {
                        ok = false;
                        warn!(speaker = %sp.id, ip = %sp.ip, "legacy NAS register skipped: {err:#}");
                    }
                }
            }
            Err(err) => {
                ok = false;
                warn!(speaker = %sp.id, ip = %sp.ip, "CONNECT handshake skipped: {err:#}");
            }
        }
    }
    if let Some(mode) = cfg.desired_mode_for(sp) {
        match client
            .mode(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, mode)
            .await
        {
            Ok(reply) => info!(speaker = %sp.id, ip = %sp.ip, mode = mode, reply = %reply, "synced speaker mode from config"),
            Err(err) => {
                ok = false;
                warn!(speaker = %sp.id, ip = %sp.ip, "mode sync skipped: {err:#}");
            }
        }
    }
    let hijack_rules = cfg.hijack_rules_for_speaker(sp);
    match client
        .sync_hijack_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &hijack_rules)
        .await
    {
        Ok(count) => info!(speaker = %sp.id, ip = %sp.ip, rules = count, "synced native hijack rules to speaker"),
        Err(err) => {
            ok = false;
            warn!(speaker = %sp.id, ip = %sp.ip, "hijack rule sync skipped: {err:#}");
        }
    }
    let bypass_rules = cfg.bypass_rules_for_speaker(sp);
    match client
        .sync_bypass_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &bypass_rules)
        .await
    {
        Ok(count) => info!(speaker = %sp.id, ip = %sp.ip, rules = count, "synced llm bypass rules to speaker"),
        Err(err) => {
            ok = false;
            warn!(speaker = %sp.id, ip = %sp.ip, "bypass rule sync skipped: {err:#}");
        }
    }
    ok
}

pub async fn sync_speakers_with_config(cfg: &AppConfig, client: &SpeakerClient) {
    for sp in &cfg.speakers {
        sync_single_speaker(cfg, sp, client).await;
    }
}

/// Periodic self-healing watchdog: detects speaker reboots, lost tmpfs state (`nas=unset`),
/// mismatched rule counts, or DHCP IP drift (triggering LAN MAC scan to auto-rebind).
pub fn spawn_speaker_watchdog(
    shared_cfg: SharedConfig,
    config_path: PathBuf,
    suppress_reload_until_ms: Arc<AtomicU64>,
    client: SpeakerClient,
    discovery: Arc<DiscoveryManager>,
    events: Arc<EventLog>,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(20));
        ticker.tick().await; // skip immediate tick (initial sync already ran at startup)
        let mut last_online: std::collections::HashMap<String, bool> =
            std::collections::HashMap::new();

        loop {
            ticker.tick().await;
            let cfg = shared_cfg.read().await.clone();
            let mut need_lan_scan = false;

            for sp in &cfg.speakers {
                if sp.ip.trim().is_empty() {
                    need_lan_scan = true;
                    continue;
                }
                let expected_nas = if cfg.server.auto_register_nas {
                    derive_nas_udp_target(&cfg, Some(&sp.ip))
                } else {
                    None
                };
                let status = client
                    .send_cmd_with_timeout(
                        &sp.ip,
                        sp.ctrl_port,
                        &cfg.server.bridge_token,
                        "STATUS",
                        std::time::Duration::from_millis(1200),
                        1,
                    )
                    .await;
                match status {
                    Ok(st) => {
                        let parsed = parse_status_fields(&st);
                        backfill_speaker_identity(
                            &shared_cfg,
                            &config_path,
                            &suppress_reload_until_ms,
                            &sp.id,
                            parsed.mac.as_deref(),
                            parsed.model.as_deref(),
                        )
                        .await;

                        let was_online = last_online.insert(sp.id.clone(), true).unwrap_or(true);
                        let expected_hijack = cfg.hijack_rules_for_speaker(sp).len();
                        let expected_bypass = cfg.bypass_rules_for_speaker(sp).len();
                        let nas_mismatch = if cfg.server.auto_register_nas {
                            match parsed.nas.as_deref() {
                                Some("unset" | "") => true,
                                Some(cur) => expected_nas.as_deref().is_some_and(|exp| cur != exp),
                                None => false,
                            }
                        } else {
                            false
                        };
                        let hijack_mismatch = parsed
                            .hijack_count
                            .is_some_and(|cur| cur != expected_hijack);
                        let bypass_mismatch = parsed
                            .bypass_count
                            .is_some_and(|cur| cur != expected_bypass);
                        let mode_mismatch = cfg
                            .desired_mode_for(sp)
                            .is_some_and(|want| parsed.mode.as_deref() != Some(want));

                        if !was_online
                            || nas_mismatch
                            || hijack_mismatch
                            || bypass_mismatch
                            || mode_mismatch
                        {
                            info!(
                                speaker = %sp.id,
                                was_online,
                                nas_mismatch,
                                hijack_mismatch,
                                bypass_mismatch,
                                mode_mismatch,
                                "speaker state drifted or recovered; auto-resyncing"
                            );
                            if sync_single_speaker(&cfg, sp, &client).await {
                                events
                                    .push(
                                        &sp.id,
                                        "SYNC",
                                        format!(
                                            "检测到音箱重启或状态漂移，已自动握手恢复（劫持 {expected_hijack} 条 / 放行 {expected_bypass} 条）"
                                        ),
                                    )
                                    .await;
                            }
                        }
                    }
                    Err(_) => {
                        need_lan_scan = true;
                        let prev = last_online.insert(sp.id.clone(), false);
                        if prev == Some(true) {
                            warn!(speaker = %sp.id, ip = %sp.ip, "speaker unreachable; triggering LAN MAC scan");
                            events
                                .push(&sp.id, "ERROR", "音箱暂时离线，正在按 MAC 扫描局域网自动寻址")
                                .await;
                        }
                    }
                }
            }

            if need_lan_scan {
                let _ = discovery
                    .scan_lan(
                        &shared_cfg,
                        &config_path,
                        &suppress_reload_until_ms,
                        &client,
                        &events,
                    )
                    .await;
            }
        }
    });
}

async fn backfill_speaker_identity(
    shared_cfg: &SharedConfig,
    config_path: &PathBuf,
    suppress_reload_until_ms: &Arc<AtomicU64>,
    speaker_id: &str,
    mac_opt: Option<&str>,
    model_opt: Option<&str>,
) {
    let mac = mac_opt.unwrap_or("").trim();
    let model = model_opt.unwrap_or("").trim();
    if is_unknown_mac(mac) && (model.is_empty() || model == "UNKNOWN") {
        return;
    }
    let mut cfg = shared_cfg.write().await;
    let Some(sp) = cfg.speakers.iter_mut().find(|s| s.id == speaker_id) else {
        return;
    };
    let mut changed = false;
    if sp.mac.trim().is_empty() && !is_unknown_mac(mac) {
        sp.mac = mac.to_ascii_lowercase();
        changed = true;
    }
    if sp.model.trim().is_empty() && !model.is_empty() && model != "UNKNOWN" {
        sp.model = model.to_ascii_uppercase();
        changed = true;
    }
    if changed {
        let snap = cfg.clone();
        suppress_reload_until_ms.store(now_millis() + 2000, Ordering::Relaxed);
        let _ = snap.save_atomic(config_path);
    }
}

fn derive_nas_udp_target(cfg: &AppConfig, peer_ip: Option<&str>) -> Option<String> {
    let port = cfg.udp_listen_port();
    // CONNECT handshake binds the speaker to this host's real outbound UDP source IP.
    if let Some(ip) = detect_outbound_ipv4(peer_ip) {
        return Some(format!("{ip}:{port}"));
    }
    if let Ok(parsed) = url::Url::parse(&cfg.server.public_base_url) {
        if let Some(host) = parsed.host_str() {
            if !matches!(host, "127.0.0.1" | "localhost" | "0.0.0.0" | "::1" | "auto") {
                return Some(format!("{host}:{port}"));
            }
        }
    }
    None
}

async fn serve_ui() -> Html<&'static str> {
    Html(WEB_UI_HTML)
}

async fn health() -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "service": "xiaoai-hub",
        "capabilities": detect_host_capabilities(),
    }))
}

async fn api_get_config(State(state): State<HttpState>) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let yaml = std::fs::read_to_string(&state.config_path)
        .unwrap_or_else(|_| serde_yaml::to_string(&cfg).unwrap_or_default());
    let local_tracks = state.music.local_track_count().await;
    let mcp_tools: Vec<serde_json::Value> = state
        .mcp
        .expanded_tool_specs()
        .await
        .into_iter()
        .map(|t| json!({"name": t.name, "description": t.description}))
        .collect();
    Json(json!({
        "ok": true,
        "config": cfg,
        "yaml": yaml,
        "config_path": state.config_path.display().to_string(),
        "local_tracks": local_tracks,
        "mcp_tools": mcp_tools,
        "capabilities": detect_host_capabilities(),
    }))
}

fn validate_llm_profiles(cfg: &AppConfig) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for p in &cfg.llm_profiles {
        let id = p.id.trim();
        if id.is_empty() || id.eq_ignore_ascii_case("default") {
            return Err("大模型预设 ID 不能为空且不能为 default".to_string());
        }
        if !seen.insert(id.to_string()) {
            return Err(format!("存在重复的大模型预设 ID: {id}"));
        }
    }
    Ok(())
}

async fn api_put_config(
    State(state): State<HttpState>,
    Json(new_cfg): Json<AppConfig>,
) -> impl IntoResponse {
    if let Err(msg) = validate_llm_profiles(&new_cfg) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": msg})),
        );
    }
    state
        .suppress_reload_until_ms
        .store(now_millis() + 2000, Ordering::Relaxed);
    let yaml = match new_cfg.save_atomic(&state.config_path) {
        Ok(y) => y,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": err.to_string()})),
            );
        }
    };
    let old_admin_token = state.config.read().await.server.admin_token.clone();
    *state.config.write().await = new_cfg.clone();
    state.llm.reset_all_sessions().await;
    sync_runtime_with_config(&new_cfg, &state.music, &state.mcp, &state.speaker_client).await;
    if detect_host_capabilities().ota && old_admin_token != new_cfg.server.admin_token {
        for sp in &new_cfg.speakers {
            if sp.ip.trim().is_empty() {
                continue;
            }
            if let Ok(st) = state
                .speaker_client
                .send_cmd_with_timeout(
                    &sp.ip,
                    sp.ctrl_port,
                    &new_cfg.server.bridge_token,
                    "STATUS",
                    std::time::Duration::from_secs(2),
                    1,
                )
                .await
            {
                if parse_status_fields(&st).ota_hook == Some(true) {
                    let hub_base = new_cfg.effective_http_base_url(Some(&sp.ip));
                    let _ = state
                        .speaker_client
                        .set_ota_hook(
                            &sp.ip,
                            sp.ctrl_port,
                            &new_cfg.server.bridge_token,
                            true,
                            &hub_base,
                            &new_cfg.server.admin_token,
                        )
                        .await;
                }
            }
        }
    }
    let local_tracks = state.music.local_track_count().await;
    let effective_hijack_count = new_cfg.effective_hijack_rules().len();
    let mcp_tools: Vec<serde_json::Value> = state
        .mcp
        .expanded_tool_specs()
        .await
        .into_iter()
        .map(|t| json!({"name": t.name, "description": t.description}))
        .collect();
    state
        .events
        .push("hub", "CONFIG", "通过 Web 控制台保存并热应用配置")
        .await;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "yaml": yaml,
            "effective_hijack_count": effective_hijack_count,
            "local_tracks": local_tracks,
            "mcp_tools": mcp_tools,
        })),
    )
}

#[derive(Deserialize)]
struct RawYamlReq {
    yaml: String,
}

async fn api_put_config_raw(
    State(state): State<HttpState>,
    Json(req): Json<RawYamlReq>,
) -> impl IntoResponse {
    let parsed: AppConfig = match serde_yaml::from_str(&req.yaml) {
        Ok(c) => c,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": format!("YAML 校验失败: {err}")})),
            );
        }
    };
    if let Err(msg) = validate_llm_profiles(&parsed) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": msg})),
        );
    }
    state
        .suppress_reload_until_ms
        .store(now_millis() + 2000, Ordering::Relaxed);
    if let Err(err) = write_atomic_string(&state.config_path, &req.yaml) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": err.to_string()})),
        );
    }
    *state.config.write().await = parsed.clone();
    state.llm.reset_all_sessions().await;
    sync_runtime_with_config(&parsed, &state.music, &state.mcp, &state.speaker_client).await;
    state
        .events
        .push("hub", "CONFIG", "通过原始 YAML 保存并热应用配置")
        .await;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "config": parsed,
            "yaml": req.yaml,
        })),
    )
}

#[derive(Deserialize)]
struct EventsQuery {
    since: Option<u64>,
}

async fn api_get_events(
    State(state): State<HttpState>,
    Query(q): Query<EventsQuery>,
) -> impl IntoResponse {
    let events = state.events.list_since(q.since.unwrap_or(0)).await;
    Json(json!({ "ok": true, "events": events }))
}

async fn list_mcp_tools(State(state): State<HttpState>) -> impl IntoResponse {
    let tools: Vec<serde_json::Value> = state
        .mcp
        .expanded_tool_specs()
        .await
        .into_iter()
        .map(|t| json!({"name": t.name, "description": t.description}))
        .collect();
    Json(json!({ "ok": true, "count": tools.len(), "tools": tools }))
}

async fn api_mcp_refresh(State(state): State<HttpState>) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    state.mcp.sync_from_config(&cfg).await;
    let tools: Vec<serde_json::Value> = state
        .mcp
        .expanded_tool_specs()
        .await
        .into_iter()
        .map(|t| json!({"name": t.name, "description": t.description}))
        .collect();
    Json(json!({ "ok": true, "count": tools.len(), "tools": tools }))
}

async fn api_music_rescan(State(state): State<HttpState>) -> impl IntoResponse {
    if !detect_host_capabilities().local_music {
        return Json(json!({
            "ok": false,
            "error": "当前为音箱精简版或音箱本机运行模式，未启用本地目录曲库"
        }));
    }
    let cfg = state.config.read().await.clone();
    state.music.refresh_local_index(&cfg).await;
    let count = state.music.local_track_count().await;
    Json(json!({ "ok": true, "local_tracks": count }))
}

async fn api_netease_send_code(State(state): State<HttpState>) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    match state.music.netease_request_code(&cfg.music.netease).await {
        Ok(data) => (StatusCode::OK, Json(json!({"ok": true, "data": data}))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct NeteaseLoginReq {
    code: String,
}

async fn api_netease_login(
    State(state): State<HttpState>,
    Json(req): Json<NeteaseLoginReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    match state
        .music
        .netease_submit_code(&cfg.music.netease, &req.code)
        .await
    {
        Ok(data) => {
            let mut persisted = false;
            if let Some(cookie) = data.get("cookie").and_then(serde_json::Value::as_str) {
                let trimmed = cookie.trim();
                if !trimmed.is_empty() {
                    let updated = {
                        let mut guard = state.config.write().await;
                        guard.music.netease.cookie = trimmed.to_string();
                        guard.clone()
                    };
                    state
                        .suppress_reload_until_ms
                        .store(now_millis() + 2000, Ordering::Relaxed);
                    if updated.save_atomic(&state.config_path).is_ok() {
                        persisted = true;
                    }
                }
            }
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "persisted": persisted,
                    "message": if persisted { "网易云登录成功，Cookie 已保存至配置文件" } else { "网易云登录成功" }
                })),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn api_music_status(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    Json(state.music.status(&id).await)
}

#[derive(Deserialize)]
struct MusicControlReq {
    action: String,
    query: Option<String>,
}

async fn api_music_control(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<MusicControlReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    let res = match req.action.as_str() {
        "play" => {
            if let Some(q) = req.query.as_deref().filter(|s| !s.trim().is_empty()) {
                state.music.play_query(&cfg, &sp, q).await
            } else {
                state.music.resume(&cfg, &sp).await
            }
        }
        "pause" => state.music.pause(&cfg, &sp).await,
        "stop" => state.music.stop(&cfg, &sp).await,
        "next" => state.music.play_next(&cfg, &sp).await,
        "prev" => state.music.play_previous(&cfg, &sp).await,
        "random" => state.music.play_random(&cfg, &sp, 15).await,
        other => Err(anyhow::anyhow!("unknown music action: {other}")),
    };
    match res {
        Ok(msg) => (StatusCode::OK, Json(json!({"ok": true, "message": msg}))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn api_get_hijack(State(state): State<HttpState>) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let effective = cfg.effective_hijack_rules();
    let mut speakers = Vec::new();
    for sp in &cfg.speakers {
        let live = state
            .speaker_client
            .list_hijack_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token)
            .await
            .unwrap_or_else(|e| format!("offline: {e}"));
        speakers.push(json!({
            "id": sp.id,
            "ip": sp.ip,
            "effective_count": cfg.hijack_rules_for_speaker(sp).len(),
            "live": live
        }));
    }
    Json(json!({
        "ok": true,
        "config": cfg.native_hijack,
        "effective_count": effective.len(),
        "effective_rules": effective,
        "speakers": speakers,
    }))
}

#[derive(Deserialize)]
struct UpdateHijackReq {
    enabled: Option<bool>,
    include_fast_paths: Option<bool>,
    rules: Option<Vec<HijackRuleRepr>>,
    strip_prefixes: Option<Vec<String>>,
    continuous_dialog: Option<bool>,
    persist: Option<bool>,
}

async fn api_update_hijack(
    State(state): State<HttpState>,
    Json(req): Json<UpdateHijackReq>,
) -> impl IntoResponse {
    let cfg = {
        let mut guard = state.config.write().await;
        if let Some(v) = req.enabled {
            guard.native_hijack.enabled = v;
        }
        if let Some(v) = req.include_fast_paths {
            guard.native_hijack.include_fast_paths = v;
        }
        if let Some(v) = req.strip_prefixes {
            guard.native_hijack.strip_prefixes = v;
        }
        if let Some(v) = req.rules {
            let strip_set: std::collections::HashSet<String> = guard
                .native_hijack
                .strip_prefixes
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            guard.native_hijack.rules = v
                .into_iter()
                .map(|repr| match repr {
                    HijackRuleRepr::Plain(p) => {
                        let strip_prefix = p
                            .trim()
                            .strip_prefix('^')
                            .is_some_and(|pref| strip_set.contains(pref.trim()));
                        HijackRuleEntry {
                            pattern: p,
                            enabled: true,
                            speakers: Vec::new(),
                            strip_prefix,
                            llm_profile: String::new(),
                        }
                    }
                    HijackRuleRepr::Full(entry) => entry,
                })
                .collect();
        }
        if let Some(v) = req.continuous_dialog {
            guard.native_hijack.continuous_dialog = v;
        }
        guard.clone()
    };
    if req.persist.unwrap_or(false) {
        state
            .suppress_reload_until_ms
            .store(now_millis() + 2000, Ordering::Relaxed);
        if let Err(err) = cfg.save_atomic(&state.config_path) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": err.to_string()})),
            );
        }
    }
    let effective = cfg.effective_hijack_rules();
    let mut results = Vec::new();
    for sp in &cfg.speakers {
        let rules = cfg.hijack_rules_for_speaker(sp);
        let r = state
            .speaker_client
            .sync_hijack_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &rules)
            .await;
        results.push(match r {
            Ok(count) => json!({"id": sp.id, "ok": true, "synced": count}),
            Err(e) => json!({"id": sp.id, "ok": false, "error": e.to_string()}),
        });
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "effective_count": effective.len(),
            "effective_rules": effective,
            "results": results,
        })),
    )
}

#[derive(Deserialize)]
struct PartialHijackReq {
    enabled: bool,
}

async fn api_set_partial_hijack(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<PartialHijackReq>,
) -> impl IntoResponse {
    let (cfg, sp) = {
        let mut guard = state.config.write().await;
        let Some(sp_mut) = guard.speakers.iter_mut().find(|s| s.id == id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": "speaker not found"})),
            );
        };
        sp_mut.partial_hijack = req.enabled;
        let sp_clone = sp_mut.clone();
        if req.enabled {
            guard.native_hijack.enabled = true;
        }
        (guard.clone(), sp_clone)
    };
    state
        .suppress_reload_until_ms
        .store(now_millis() + 2000, Ordering::Relaxed);
    if let Err(err) = cfg.save_atomic(&state.config_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": err.to_string()})),
        );
    }
    let rules = cfg.hijack_rules_for_speaker(&sp);
    match state
        .speaker_client
        .sync_hijack_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &rules)
        .await
    {
        Ok(synced) => {
            state
                .events
                .push(
                    &sp.id,
                    "CONFIG",
                    if req.enabled {
                        format!("开启部分文字劫持（{synced} 条规则）")
                    } else {
                        "关闭部分文字劫持（纯原厂小爱）".to_string()
                    },
                )
                .await;
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "id": sp.id,
                    "partial_hijack": req.enabled,
                    "synced": synced,
                })),
            )
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct HijackTestReq {
    text: String,
}

async fn api_test_hijack(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<HijackTestReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    let token = cfg.server.bridge_token.clone();
    let matched_rule = cfg.match_hijack_rule(&sp, &req.text);
    let override_profile = matched_rule.and_then(|r| {
        let p = r.llm_profile.trim();
        if p.is_empty() { None } else { Some(p.to_string()) }
    });
    let (_, route_profile_name, eff_llm) = cfg.llm_config_for_turn(&sp, override_profile.as_deref());
    let strip_prefixes = cfg.effective_strip_prefixes_for_speaker(&sp);
    let effective_text = strip_hijack_prefix(&req.text, &strip_prefixes);
    match state
        .speaker_client
        .test_hijack(&sp.ip, sp.ctrl_port, &token, &req.text)
        .await
    {
        Ok(matched) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "text": req.text,
                "effective_text": effective_text,
                "matched": matched,
                "route_llm_profile": override_profile,
                "route_profile_name": route_profile_name,
                "route_model": eff_llm.model,
            })),
        ),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn api_get_bypass(State(state): State<HttpState>) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let effective = cfg.effective_bypass_rules();
    let mut speakers = Vec::new();
    for sp in &cfg.speakers {
        let live = state
            .speaker_client
            .list_bypass_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token)
            .await
            .unwrap_or_else(|e| format!("offline: {e}"));
        speakers.push(json!({
            "id": sp.id,
            "ip": sp.ip,
            "effective_count": cfg.bypass_rules_for_speaker(sp).len(),
            "live": live
        }));
    }
    Json(json!({
        "ok": true,
        "config": cfg.llm_bypass,
        "effective_count": effective.len(),
        "effective_rules": effective,
        "speakers": speakers,
    }))
}

#[derive(Deserialize)]
struct UpdateBypassReq {
    enabled: Option<bool>,
    rules: Option<Vec<BypassRuleRepr>>,
    persist: Option<bool>,
}

async fn api_update_bypass(
    State(state): State<HttpState>,
    Json(req): Json<UpdateBypassReq>,
) -> impl IntoResponse {
    let cfg = {
        let mut guard = state.config.write().await;
        if let Some(v) = req.enabled {
            guard.llm_bypass.enabled = v;
        }
        if let Some(v) = req.rules {
            guard.llm_bypass.rules = v.into_iter().map(BypassRuleEntry::from).collect();
        }
        guard.clone()
    };
    if req.persist.unwrap_or(false) {
        state
            .suppress_reload_until_ms
            .store(now_millis() + 2000, Ordering::Relaxed);
        if let Err(err) = cfg.save_atomic(&state.config_path) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": err.to_string()})),
            );
        }
    }
    let effective = cfg.effective_bypass_rules();
    let mut results = Vec::new();
    for sp in &cfg.speakers {
        let rules = cfg.bypass_rules_for_speaker(sp);
        let r = state
            .speaker_client
            .sync_bypass_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &rules)
            .await;
        results.push(match r {
            Ok(count) => json!({"id": sp.id, "ok": true, "synced": count}),
            Err(e) => json!({"id": sp.id, "ok": false, "error": e.to_string()}),
        });
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "effective_count": effective.len(),
            "effective_rules": effective,
            "results": results,
        })),
    )
}

async fn api_set_llm_bypass(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<PartialHijackReq>,
) -> impl IntoResponse {
    let (cfg, sp) = {
        let mut guard = state.config.write().await;
        let Some(sp_mut) = guard.speakers.iter_mut().find(|s| s.id == id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": "speaker not found"})),
            );
        };
        sp_mut.llm_bypass = req.enabled;
        let sp_clone = sp_mut.clone();
        if req.enabled {
            guard.llm_bypass.enabled = true;
        }
        (guard.clone(), sp_clone)
    };
    state
        .suppress_reload_until_ms
        .store(now_millis() + 2000, Ordering::Relaxed);
    if let Err(err) = cfg.save_atomic(&state.config_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": err.to_string()})),
        );
    }
    let rules = cfg.bypass_rules_for_speaker(&sp);
    match state
        .speaker_client
        .sync_bypass_rules(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &rules)
        .await
    {
        Ok(synced) => {
            state
                .events
                .push(
                    &sp.id,
                    "CONFIG",
                    if req.enabled {
                        format!("开启全量文字模式下的原厂放行（{synced} 条规则）")
                    } else {
                        "关闭原厂放行（100% 全量文字劫持）".to_string()
                    },
                )
                .await;
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "id": sp.id,
                    "llm_bypass": req.enabled,
                    "synced": synced,
                })),
            )
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn api_test_bypass(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<HijackTestReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await;
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    let token = cfg.server.bridge_token.clone();
    drop(cfg);
    match state
        .speaker_client
        .test_bypass(&sp.ip, sp.ctrl_port, &token, &req.text)
        .await
    {
        Ok(matched) => (
            StatusCode::OK,
            Json(json!({"ok": true, "text": req.text, "matched": matched})),
        ),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn list_speakers(State(state): State<HttpState>) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let mut results = Vec::new();
    for s in &cfg.speakers {
        let raw = if s.ip.trim().is_empty() {
            Err(anyhow::anyhow!("waiting for LAN MAC discovery"))
        } else {
            state
                .speaker_client
                .send_cmd(&s.ip, s.ctrl_port, &cfg.server.bridge_token, "STATUS")
                .await
        };
        let (
            online,
            status,
            mode,
            hijack_count,
            bypass_count,
            ota_hook,
            nas,
            live_mac,
            live_model,
            live_rom,
        ) = match raw {
            Ok(st) => {
                let parsed = parse_status_fields(&st);
                backfill_speaker_identity(
                    &state.config,
                    &state.config_path,
                    &state.suppress_reload_until_ms,
                    &s.id,
                    parsed.mac.as_deref(),
                    parsed.model.as_deref(),
                )
                .await;
                (
                    true,
                    st,
                    parsed.mode,
                    parsed.hijack_count,
                    parsed.bypass_count,
                    parsed.ota_hook,
                    parsed.nas,
                    parsed.mac,
                    parsed.model,
                    parsed.rom,
                )
            }
            Err(e) => (
                false,
                format!("offline: {e}"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ),
        };
        let music = state.music.status(&s.id).await;
        let (_bound_pid, bound_pname, eff_llm) = cfg.llm_config_for_speaker(s);
        let mac = live_mac
            .filter(|m| !is_unknown_mac(m))
            .unwrap_or_else(|| s.mac.clone());
        let model = live_model
            .filter(|m| !m.is_empty() && m != "UNKNOWN")
            .unwrap_or_else(|| s.model.clone());
        results.push(json!({
            "id": s.id,
            "name": s.name,
            "room": s.room,
            "ip": s.ip,
            "mac": mac,
            "model": model,
            "rom": live_rom.unwrap_or_default(),
            "ctrl_port": s.ctrl_port,
            "online": online,
            "mode": mode,
            "partial_hijack": s.partial_hijack,
            "hijack_count": hijack_count,
            "llm_bypass": s.llm_bypass,
            "bypass_count": bypass_count,
            "llm_profile": s.llm_profile,
            "llm_profile_name": bound_pname,
            "effective_llm_model": eff_llm.model,
            "effective_llm_enabled": eff_llm.enabled,
            "ota_hook": ota_hook,
            "nas": nas,
            "status": status,
            "music": music,
        }));
    }
    let discovered = state.discovery.list_unadopted(&cfg).await;
    Json(json!({ "ok": true, "speakers": results, "discovered": discovered }))
}

async fn api_discovery_list(State(state): State<HttpState>) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let list = state.discovery.list_unadopted(&cfg).await;
    Json(json!({ "ok": true, "discovered": list }))
}

async fn api_discovery_scan(State(state): State<HttpState>) -> impl IntoResponse {
    match state
        .discovery
        .scan_lan(
            &state.config,
            &state.config_path,
            &state.suppress_reload_until_ms,
            &state.speaker_client,
            &state.events,
        )
        .await
    {
        Ok(list) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "discovered": list })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
struct AdoptSpeakerReq {
    #[serde(default)]
    key: String,
    #[serde(default)]
    mac: String,
    #[serde(default)]
    ip: String,
    #[serde(default)]
    ctrl_port: u16,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    room: String,
    #[serde(default)]
    model: String,
}

async fn api_discovery_adopt(
    State(state): State<HttpState>,
    Json(req): Json<AdoptSpeakerReq>,
) -> impl IntoResponse {
    let lookup_key = if !req.key.trim().is_empty() {
        req.key.trim()
    } else if !req.mac.trim().is_empty() {
        req.mac.trim()
    } else {
        req.ip.trim()
    };
    let found = state.discovery.find_unadopted(lookup_key).await;

    let ip = if !req.ip.trim().is_empty() {
        req.ip.trim().to_string()
    } else if let Some(f) = &found {
        f.ip.clone()
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "缺少待连接音箱的 IP 地址，请重新扫描" })),
        );
    };
    let ctrl_port = if req.ctrl_port > 0 {
        req.ctrl_port
    } else {
        found
            .as_ref()
            .map(|f| f.ctrl_port)
            .unwrap_or(SPEAKER_CTRL_PORT)
    };

    let (token, udp_port) = {
        let cfg = state.config.read().await;
        (cfg.server.bridge_token.clone(), cfg.udp_listen_port())
    };

    // Perform explicit CONNECT handshake first to verify reachability & bridge_token auth.
    let handshake_reply = match state
        .speaker_client
        .connect_hub(&ip, ctrl_port, &token, udp_port)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "ok": false, "error": format!("连接音箱失败: {e}") })),
            );
        }
    };
    if handshake_reply.starts_with("ERR unauthorized") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "音箱拒绝连接：bridge_token 口令不匹配" })),
        );
    }
    let hs_dev = parse_device_kv(&handshake_reply, &ip, ctrl_port);

    let mac = hs_dev
        .as_ref()
        .map(|d| d.mac.clone())
        .filter(|m| !is_unknown_mac(m))
        .or_else(|| {
            if !is_unknown_mac(&req.mac) {
                Some(req.mac.trim().to_ascii_lowercase())
            } else {
                found.as_ref().map(|f| f.mac.clone()).filter(|m| !is_unknown_mac(m))
            }
        })
        .unwrap_or_default();

    let model = hs_dev
        .as_ref()
        .map(|d| d.model.clone())
        .filter(|m| !m.is_empty() && m != "UNKNOWN")
        .or_else(|| {
            if !req.model.trim().is_empty() {
                Some(req.model.trim().to_ascii_uppercase())
            } else {
                found.as_ref().map(|f| f.model.clone())
            }
        })
        .unwrap_or_else(|| "XIAOAI".to_string());

    let name = if !req.name.trim().is_empty() {
        req.name.trim().to_string()
    } else if let Some(f) = &found {
        f.name.clone()
    } else if let Some(h) = &hs_dev {
        h.name.clone()
    } else {
        format!("小爱音箱({ip})")
    };

    let (new_cfg, adopted_sp) = {
        let mut cfg = state.config.write().await;
        // If already bound by MAC or IP, update in place instead of duplicating.
        if let Some(existing) = cfg.speakers.iter_mut().find(|s| {
            (!mac.is_empty() && s.mac.eq_ignore_ascii_case(&mac)) || (!s.ip.is_empty() && s.ip == ip)
        }) {
            existing.ip = ip.clone();
            if !mac.is_empty() {
                existing.mac = mac.clone();
            }
            if !model.is_empty() {
                existing.model = model.clone();
            }
            if !req.name.trim().is_empty() {
                existing.name = name.clone();
            }
            if !req.room.trim().is_empty() {
                existing.room = req.room.trim().to_string();
            }
            existing.ctrl_port = ctrl_port;
            let sp_clone = existing.clone();
            (cfg.clone(), sp_clone)
        } else {
            let base_id = if !req.id.trim().is_empty() {
                sanitize_speaker_id(req.id.trim())
            } else if model != "UNKNOWN" && !model.is_empty() {
                model.to_ascii_lowercase()
            } else {
                "speaker".to_string()
            };
            let mut unique_id = base_id.clone();
            let mut suffix = 2usize;
            while cfg.speakers.iter().any(|s| s.id == unique_id) {
                unique_id = format!("{base_id}_{suffix}");
                suffix += 1;
            }
            let sp = SpeakerConfig {
                id: unique_id,
                name,
                room: req.room.trim().to_string(),
                ip: ip.clone(),
                mac: mac.clone(),
                model,
                ctrl_port,
                ..Default::default()
            };
            cfg.speakers.push(sp.clone());
            (cfg.clone(), sp)
        }
    };

    state
        .suppress_reload_until_ms
        .store(now_millis() + 2000, Ordering::Relaxed);
    if let Err(err) = new_cfg.save_atomic(&state.config_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": err.to_string() })),
        );
    }

    if !mac.is_empty() {
        state.discovery.remove_unadopted(&mac).await;
    }
    state.discovery.remove_unadopted(&ip).await;
    sync_single_speaker(&new_cfg, &adopted_sp, &state.speaker_client).await;

    state
        .events
        .push(
            &adopted_sp.id,
            "CONFIG",
            format!(
                "已连接并纳管音箱 {} ({}, MAC {})",
                adopted_sp.name, adopted_sp.ip, adopted_sp.mac
            ),
        )
        .await;

    (
        StatusCode::OK,
        Json(json!({ "ok": true, "speaker": adopted_sp })),
    )
}

async fn api_unbind_speaker(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let (new_cfg, removed) = {
        let mut cfg = state.config.write().await;
        let Some(pos) = cfg.speakers.iter().position(|s| s.id == id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "ok": false, "error": "speaker not found" })),
            );
        };
        let sp = cfg.speakers.remove(pos);
        (cfg.clone(), sp)
    };
    state
        .suppress_reload_until_ms
        .store(now_millis() + 2000, Ordering::Relaxed);
    if let Err(err) = new_cfg.save_atomic(&state.config_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": err.to_string() })),
        );
    }
    if !removed.ip.trim().is_empty() {
        let _ = state
            .speaker_client
            .disconnect_hub(&removed.ip, removed.ctrl_port, &new_cfg.server.bridge_token)
            .await;
    }
    state
        .events
        .push(&removed.id, "CONFIG", format!("已解绑音箱 {}", removed.name))
        .await;
    (StatusCode::OK, Json(json!({ "ok": true, "id": removed.id })))
}

fn sanitize_speaker_id(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = s.trim_matches('_');
    if trimmed.is_empty() {
        "speaker".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedStatus {
    mode: Option<String>,
    hijack_count: Option<usize>,
    bypass_count: Option<usize>,
    ota_hook: Option<bool>,
    mac: Option<String>,
    model: Option<String>,
    rom: Option<String>,
    nas: Option<String>,
}

fn parse_status_fields(status: &str) -> ParsedStatus {
    let mut out = ParsedStatus::default();
    for part in status.split_whitespace() {
        if let Some(v) = part.strip_prefix("mode=") {
            out.mode = Some(v.to_string());
        } else if let Some(v) = part.strip_prefix("hijack=") {
            out.hijack_count = v.parse().ok();
        } else if let Some(v) = part.strip_prefix("bypass=") {
            out.bypass_count = v.parse().ok();
        } else if let Some(v) = part.strip_prefix("ota_hook=") {
            out.ota_hook = Some(v == "1" || v.eq_ignore_ascii_case("true"));
        } else if let Some(v) = part.strip_prefix("mac=") {
            out.mac = Some(v.to_ascii_lowercase());
        } else if let Some(v) = part.strip_prefix("model=") {
            out.model = Some(v.to_ascii_uppercase());
        } else if let Some(v) = part.strip_prefix("rom=") {
            out.rom = Some(v.to_string());
        } else if let Some(v) = part.strip_prefix("nas=") {
            out.nas = Some(v.to_string());
        }
    }
    out
}

#[cfg(feature = "ota")]
async fn api_set_speaker_ota_hook(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<PartialHijackReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    if sp.ip.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "音箱当前未在线，请先扫描连接"})),
        );
    }
    if req.enabled {
        let st = state.ota.status(&cfg.ota).await;
        if !cfg.ota.enabled {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": "服务端 OTA 重打包已禁用，请先在高级设置中开启"})),
            );
        }
        if !st.tools.ready {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": "本机缺少固件重打包工具（需要 squashfs-tools / patch）"})),
            );
        }
    }
    let hub_base = cfg.effective_http_base_url(Some(&sp.ip));
    match state
        .speaker_client
        .set_ota_hook(
            &sp.ip,
            sp.ctrl_port,
            &cfg.server.bridge_token,
            req.enabled,
            &hub_base,
            &cfg.server.admin_token,
        )
        .await
    {
        Ok(on) => {
            state
                .events
                .push(
                    &sp.id,
                    "ota",
                    if on {
                        "已开启保留 Root OTA 升级（升级时自动经由本服务重打包回传）".to_string()
                    } else {
                        "已禁用原厂 OTA 升级（静默更新已锁定拦截）".to_string()
                    },
                )
                .await;
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "id": sp.id, "ota_hook": on })),
            )
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": e.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
struct SetSpeakerLlmProfileReq {
    #[serde(default)]
    llm_profile: String,
}

async fn api_set_speaker_llm_profile(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<SetSpeakerLlmProfileReq>,
) -> impl IntoResponse {
    let target_profile = req.llm_profile.trim().to_string();
    let (cfg, sp) = {
        let mut guard = state.config.write().await;
        if !target_profile.is_empty() && guard.find_llm_profile(&target_profile).is_none() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": format!("未找到大模型预设: {target_profile}")})),
            );
        }
        let Some(sp_mut) = guard.speakers.iter_mut().find(|s| s.id == id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": "speaker not found"})),
            );
        };
        sp_mut.llm_profile = target_profile.clone();
        let sp_clone = sp_mut.clone();
        (guard.clone(), sp_clone)
    };
    state
        .suppress_reload_until_ms
        .store(now_millis() + 2000, Ordering::Relaxed);
    if let Err(err) = cfg.save_atomic(&state.config_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": err.to_string()})),
        );
    }
    state.llm.reset_session(&sp.id).await;
    let (_, pname, eff_llm) = cfg.llm_config_for_speaker(&sp);
    let desc = match pname.as_deref() {
        Some(n) => format!("切换 AI 预设为「{n}」（{}）", eff_llm.model),
        None => format!("切换 AI 为全局默认（{}）", eff_llm.model),
    };
    state.events.push(&sp.id, "CONFIG", desc).await;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "id": sp.id,
            "llm_profile": sp.llm_profile,
            "llm_profile_name": pname,
            "effective_model": eff_llm.model,
        })),
    )
}

#[derive(Deserialize)]
struct ModeReq {
    mode: String,
}

async fn api_set_all_mode(
    State(state): State<HttpState>,
    Json(req): Json<ModeReq>,
) -> impl IntoResponse {
    let Some(mode) = normalize_mode(&req.mode) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "invalid mode; use native | llm (text) | llm_audio (audio)"})),
        );
    };
    let cfg = state.config.read().await.clone();
    let mut results = Vec::new();
    for sp in &cfg.speakers {
        let r = state
            .speaker_client
            .mode(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, mode)
            .await;
        results.push(match r {
            Ok(reply) => json!({"id": sp.id, "ok": true, "mode": mode, "reply": reply}),
            Err(e) => json!({"id": sp.id, "ok": false, "error": e.to_string()}),
        });
    }
    (
        StatusCode::OK,
        Json(json!({"ok": true, "mode": mode, "results": results})),
    )
}

async fn api_set_mode(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ModeReq>,
) -> impl IntoResponse {
    let Some(mode) = normalize_mode(&req.mode) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "invalid mode; use native | llm (text) | llm_audio (audio)"})),
        );
    };
    let (cfg, sp) = {
        let mut guard = state.config.write().await;
        let Some(sp_mut) = guard.speakers.iter_mut().find(|s| s.id == id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": "speaker not found"})),
            );
        };
        sp_mut.mode = mode.to_string();
        let sp_clone = sp_mut.clone();
        (guard.clone(), sp_clone)
    };
    match state
        .speaker_client
        .mode(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, mode)
        .await
    {
        Ok(reply) => {
            state
                .suppress_reload_until_ms
                .store(now_millis() + 2000, Ordering::Relaxed);
            if let Err(err) = cfg.save_atomic(&state.config_path) {
                warn!(speaker = %sp.id, "failed to persist speaker mode: {err:#}");
            }
            state
                .events
                .push(&sp.id, "MODE", format!("模式切换为 {mode}"))
                .await;
            (
                StatusCode::OK,
                Json(json!({"ok": true, "mode": mode, "reply": reply})),
            )
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct TtsReq {
    text: String,
}

async fn api_tts(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<TtsReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await;
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    let token = cfg.server.bridge_token.clone();
    drop(cfg);
    match state
        .speaker_client
        .tts(&sp.ip, sp.ctrl_port, &token, &req.text)
        .await
    {
        Ok(reply) => (StatusCode::OK, Json(json!({"ok": true, "reply": reply}))),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct IrReq {
    device: Option<String>,
    command: Option<String>,
    code: Option<String>,
}

async fn api_ir(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<IrReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    if let Some(code) = req.code {
        let Some(sp) = cfg.find_speaker_by_id(&id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": "speaker not found"})),
            );
        };
        return match state
            .speaker_client
            .ir(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &code)
            .await
        {
            Ok(reply) => (StatusCode::OK, Json(json!({"ok": true, "reply": reply}))),
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "error": e.to_string()})),
            ),
        };
    }
    let (Some(dev), Some(cmd)) = (req.device.as_deref(), req.command.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "provide either {device, command} or {code}"})),
        );
    };
    match send_ir_command(&cfg, &state.speaker_client, Some(&id), dev, cmd).await {
        Ok(msg) => (StatusCode::OK, Json(json!({"ok": true, "message": msg}))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct IrLearnReq {
    timeout_secs: Option<u64>,
}

async fn api_ir_learn(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    req: Option<Json<IrLearnReq>>,
) -> impl IntoResponse {
    let cfg = state.config.read().await;
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    let token = cfg.server.bridge_token.clone();
    drop(cfg);
    let wait_secs = req.and_then(|j| j.0.timeout_secs).unwrap_or(15);
    match state
        .speaker_client
        .ir_learn_capture(&sp.ip, sp.ctrl_port, &token, wait_secs)
        .await
    {
        Ok(code) => (StatusCode::OK, Json(json!({"ok": true, "code": code}))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn api_ir_last(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let cfg = state.config.read().await;
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    let token = cfg.server.bridge_token.clone();
    drop(cfg);
    match state
        .speaker_client
        .ir_last(&sp.ip, sp.ctrl_port, &token)
        .await
    {
        Ok(code) => (StatusCode::OK, Json(json!({"ok": true, "code": code}))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct PlayReq {
    url: Option<String>,
    query: Option<String>,
}

async fn api_play(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<PlayReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    if let Some(url) = req.url {
        return match state
            .speaker_client
            .play_url(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token, &url)
            .await
        {
            Ok(reply) => (StatusCode::OK, Json(json!({"ok": true, "reply": reply}))),
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "error": e.to_string()})),
            ),
        };
    }
    if let Some(q) = req.query {
        return match state.music.play_query(&cfg, &sp, &q).await {
            Ok(msg) => (StatusCode::OK, Json(json!({"ok": true, "message": msg}))),
            Err(e) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e.to_string()})),
            ),
        };
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"ok": false, "error": "provide url or query"})),
    )
}

#[derive(Deserialize)]
struct MediaReq {
    action: String,
}

async fn api_media(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<MediaReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await;
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    let token = cfg.server.bridge_token.clone();
    drop(cfg);
    match state
        .speaker_client
        .media(&sp.ip, sp.ctrl_port, &token, &req.action)
        .await
    {
        Ok(reply) => (StatusCode::OK, Json(json!({"ok": true, "reply": reply}))),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct VolReq {
    volume: u8,
}

async fn api_volume(
    State(state): State<HttpState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<VolReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await;
    let Some(sp) = cfg.find_speaker_by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "speaker not found"})),
        );
    };
    let token = cfg.server.bridge_token.clone();
    drop(cfg);
    match state
        .speaker_client
        .volume(&sp.ip, sp.ctrl_port, &token, req.volume)
        .await
    {
        Ok(reply) => (StatusCode::OK, Json(json!({"ok": true, "reply": reply}))),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

/// Streams local NAS audio files with full HTTP `Range` support for `mediaplayer.player_play_url`.
#[cfg(feature = "local-music")]
async fn serve_media(
    State(state): State<HttpState>,
    AxumPath(track_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(path) = state.music.resolve_local_track_path(&track_id).await else {
        return (StatusCode::NOT_FOUND, "track not found").into_response();
    };
    let Ok(mut file) = File::open(&path).await else {
        return (StatusCode::NOT_FOUND, "unable to open track").into_response();
    };
    let Ok(meta) = file.metadata().await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "stat failed").into_response();
    };
    let total = meta.len();
    let mime = guess_audio_mime(&path);

    if let Some(range_val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some((start, end)) = parse_byte_range(range_val, total) {
            let chunk_len = end - start + 1;
            if file.seek(SeekFrom::Start(start)).await.is_err() {
                return (StatusCode::INTERNAL_SERVER_ERROR, "seek failed").into_response();
            }
            let stream = ReaderStream::new(file.take(chunk_len));
            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, mime)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, chunk_len.to_string())
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{total}"),
                )
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    }

    let stream = ReaderStream::new(file);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, total.to_string())
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(feature = "local-music")]
fn parse_byte_range(header: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = header.strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s, e) = first.split_once('-')?;
    let start = if s.is_empty() {
        let suffix: u64 = e.parse().ok()?;
        total.saturating_sub(suffix)
    } else {
        s.parse().ok()?
    };
    let end = if e.is_empty() {
        total - 1
    } else {
        e.parse::<u64>().ok()?.min(total - 1)
    };
    if start <= end && end < total {
        Some((start, end))
    } else {
        None
    }
}

#[cfg(feature = "local-music")]
fn guess_audio_mime(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("m4a") | Some("aac") => "audio/mp4",
        Some("wav") => "audio/wav",
        Some("ogg") | Some("opus") => "audio/ogg",
        _ => "application/octet-stream",
    }
}

#[cfg(feature = "ota")]
#[derive(Deserialize)]
struct OtaCheckQuery {
    #[serde(default = "default_ota_model")]
    model: String,
    #[serde(default = "default_ota_ver")]
    version: String,
}

#[cfg(feature = "ota")]
fn default_ota_model() -> String {
    "LX06".to_string()
}

#[cfg(feature = "ota")]
fn default_ota_ver() -> String {
    "1.0.0".to_string()
}

#[cfg(feature = "ota")]
#[derive(Deserialize)]
struct OtaBuildReq {
    #[serde(default)]
    model: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    expected_md5: String,
    #[serde(default)]
    local_path: String,
    #[serde(default)]
    ssh_password: String,
}

#[cfg(feature = "ota")]
#[derive(Deserialize)]
struct OtaUploadQuery {
    #[serde(default)]
    filename: String,
    #[serde(default)]
    ssh_password: String,
}

#[derive(Deserialize)]
struct FetchLlmModelsReq {
    profile_id: Option<String>,
    protocol: Option<LlmProtocol>,
    base_url: Option<String>,
    api_key: Option<String>,
    timeout_secs: Option<u64>,
}

async fn api_llm_models(
    State(state): State<HttpState>,
    Json(req): Json<FetchLlmModelsReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let base_defaults = req
        .profile_id
        .as_deref()
        .and_then(|pid| cfg.find_llm_profile(pid))
        .map(|p| cfg.resolve_llm_profile(p))
        .unwrap_or_else(|| cfg.llm.clone());

    let protocol = req.protocol.unwrap_or(base_defaults.protocol);
    let req_url = req
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let base_url = req_url
        .map(str::to_string)
        .unwrap_or_else(|| base_defaults.base_url.clone());

    let req_key = req.api_key.as_deref().map(str::trim).unwrap_or("");
    let same_as_default = base_url.trim_end_matches('/') == base_defaults.base_url.trim_end_matches('/');
    let same_as_global = base_url.trim_end_matches('/') == cfg.llm.base_url.trim_end_matches('/');
    let api_key = if !req_key.is_empty() {
        req_key.to_string()
    } else if req_url.is_none() || same_as_default {
        base_defaults.api_key.clone()
    } else if same_as_global {
        cfg.llm.api_key.clone()
    } else {
        String::new()
    };
    let timeout = req
        .timeout_secs
        .unwrap_or(base_defaults.timeout_secs.min(20).max(5));

    match state
        .llm
        .fetch_models(protocol, &base_url, &api_key, timeout)
        .await
    {
        Ok(models) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "count": models.len(),
                "models": models,
            })),
        ),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": err.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
struct TestLlmReq {
    profile_id: Option<String>,
    protocol: Option<LlmProtocol>,
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
    timeout_secs: Option<u64>,
    thinking: Option<ThinkingConfig>,
    prompt: Option<String>,
}

async fn api_llm_test(
    State(state): State<HttpState>,
    Json(req): Json<TestLlmReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let mut llm_cfg = req
        .profile_id
        .as_deref()
        .and_then(|pid| cfg.find_llm_profile(pid))
        .map(|p| cfg.resolve_llm_profile(p))
        .unwrap_or_else(|| cfg.llm.clone());
    let orig_base = llm_cfg.base_url.clone();
    let orig_key = llm_cfg.api_key.clone();

    if let Some(p) = req.protocol {
        llm_cfg.protocol = p;
    }
    let req_url = req
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(u) = req_url {
        llm_cfg.base_url = u.to_string();
    }
    let req_key = req.api_key.as_deref().map(str::trim).unwrap_or("");
    let same_as_orig = llm_cfg.base_url.trim_end_matches('/') == orig_base.trim_end_matches('/');
    let same_as_global =
        llm_cfg.base_url.trim_end_matches('/') == cfg.llm.base_url.trim_end_matches('/');
    if !req_key.is_empty() {
        llm_cfg.api_key = req_key.to_string();
    } else if req_url.is_none() || same_as_orig {
        llm_cfg.api_key = orig_key;
    } else if same_as_global {
        llm_cfg.api_key = cfg.llm.api_key.clone();
    } else {
        llm_cfg.api_key = String::new();
    }
    if let Some(m) = req.model.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        llm_cfg.model = m;
    }
    if let Some(t) = req.temperature {
        llm_cfg.temperature = t;
    }
    if let Some(mt) = req.max_tokens {
        llm_cfg.max_tokens = mt;
    }
    if let Some(to) = req.timeout_secs {
        llm_cfg.timeout_secs = to;
    }
    if let Some(th) = req.thinking {
        llm_cfg.thinking = th;
    }

    match state
        .llm
        .test_connection_with(&cfg, &llm_cfg, req.prompt.as_deref())
        .await
    {
        Ok(res) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "model": res.model,
                "protocol": res.protocol,
                "reply": res.reply,
                "latency_ms": res.latency_ms,
            })),
        ),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": err.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
struct FetchAsrModelsReq {
    base_url: Option<String>,
    api_key: Option<String>,
    timeout_secs: Option<u64>,
}

async fn api_asr_models(
    State(state): State<HttpState>,
    Json(req): Json<FetchAsrModelsReq>,
) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let base_url = req
        .base_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(cfg.asr.base_url);
    let api_key = req.api_key.unwrap_or(cfg.asr.api_key);
    let timeout = req.timeout_secs.unwrap_or(cfg.asr.timeout_secs.min(20).max(5));

    match state
        .llm
        .fetch_models(LlmProtocol::Openai, &base_url, &api_key, timeout)
        .await
    {
        Ok(models) => {
            let sorted = sort_models_for_asr(models);
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "count": sorted.len(),
                    "models": sorted,
                })),
            )
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": err.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
struct TestHaReq {
    base_url: Option<String>,
    token: Option<String>,
    timeout_secs: Option<u64>,
}

async fn api_ha_test(
    State(state): State<HttpState>,
    Json(req): Json<TestHaReq>,
) -> impl IntoResponse {
    let mut ha_cfg = state.config.read().await.home_assistant.rest.clone();
    ha_cfg.enabled = true;
    if let Some(u) = req.base_url.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        ha_cfg.base_url = u;
    }
    if let Some(t) = req.token {
        ha_cfg.token = t;
    }
    if let Some(to) = req.timeout_secs {
        ha_cfg.timeout_secs = to;
    }
    match state.ha.test_connection(&ha_cfg).await {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": err.to_string() })),
        ),
    }
}

#[cfg(feature = "ota")]
async fn api_ota_status(State(state): State<HttpState>) -> Json<serde_json::Value> {
    let cfg = state.config.read().await.clone();
    let st = state.ota.status(&cfg.ota).await;
    let peer_hint = cfg.speakers.first().map(|s| s.ip.as_str());
    Json(json!({
        "ok": true,
        "ota": st,
        "public_base_url": cfg.effective_http_base_url(peer_hint),
        "admin_token_enabled": !cfg.server.admin_token.trim().is_empty()
    }))
}

#[cfg(feature = "ota")]
async fn api_ota_check(
    State(state): State<HttpState>,
    Query(q): Query<OtaCheckQuery>,
) -> Json<serde_json::Value> {
    match state.ota.check_official(&q.model, &q.version).await {
        Ok(info) => Json(json!({ "ok": true, "firmware": info })),
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })),
    }
}

#[cfg(feature = "ota")]
async fn api_ota_build(
    State(state): State<HttpState>,
    Json(req): Json<OtaBuildReq>,
) -> Json<serde_json::Value> {
    let cfg = state.config.read().await.clone();
    if !cfg.ota.enabled {
        return Json(json!({ "ok": false, "error": "OTA 服务未启用" }));
    }
    let st = state.ota.status(&cfg.ota).await;
    if st.job.running {
        return Json(json!({ "ok": false, "error": "已有打包任务正在执行中，请等待完成" }));
    }
    if !st.tools.ready {
        return Json(json!({
            "ok": false,
            "error": "宿主机缺少打包依赖（需要 unsquashfs / mksquashfs / patch 且 firmware/patcher 存在）",
            "tools": st.tools
        }));
    }

    let ssh_override = if req.ssh_password.trim().is_empty() {
        None
    } else {
        Some(req.ssh_password.trim().to_string())
    };

    if !req.local_path.trim().is_empty() {
        let p = PathBuf::from(req.local_path.trim());
        match state.ota.spawn_build_from_local(cfg.ota, p, ssh_override).await {
            Ok(()) => {
                state
                    .events
                    .push("hub", "ota", "启动本地固件解包重打包任务")
                    .await;
                return Json(json!({ "ok": true, "started": true }));
            }
            Err(e) => return Json(json!({ "ok": false, "error": e.to_string() })),
        }
    }

    let model = if req.model.trim().is_empty() {
        "LX06".to_string()
    } else {
        req.model.trim().to_ascii_uppercase()
    };
    let ver = if req.version.trim().is_empty() {
        "1.0.0".to_string()
    } else {
        req.version.trim().to_string()
    };
    let url_override = if req.url.trim().is_empty() {
        None
    } else {
        Some(req.url.trim().to_string())
    };
    let md5_override = if req.expected_md5.trim().is_empty() {
        None
    } else {
        Some(req.expected_md5.trim().to_string())
    };

    match state
        .ota
        .spawn_build_from_official(
            cfg.ota,
            model.clone(),
            ver,
            url_override,
            md5_override,
            ssh_override,
        )
        .await
    {
        Ok(()) => {
            state
                .events
                .push("hub", "ota", format!("启动 {model} 官方固件拉取与补丁重打包任务"))
                .await;
            Json(json!({ "ok": true, "started": true }))
        }
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })),
    }
}

#[cfg(feature = "ota")]
async fn api_ota_upload(
    State(state): State<HttpState>,
    Query(q): Query<OtaUploadQuery>,
    body: Bytes,
) -> Json<serde_json::Value> {
    let cfg = state.config.read().await.clone();
    if !cfg.ota.enabled {
        return Json(json!({ "ok": false, "error": "OTA 服务未启用" }));
    }
    let st = state.ota.status(&cfg.ota).await;
    if st.job.running {
        return Json(json!({ "ok": false, "error": "已有打包任务正在执行中" }));
    }
    let fname = if q.filename.trim().is_empty() {
        "uploaded_firmware.bin"
    } else {
        q.filename.trim()
    };
    let saved = match state.ota.save_uploaded_bin(&cfg.ota, fname, &body).await {
        Ok(p) => p,
        Err(e) => return Json(json!({ "ok": false, "error": e.to_string() })),
    };
    let ssh_override = if q.ssh_password.trim().is_empty() {
        None
    } else {
        Some(q.ssh_password.trim().to_string())
    };
    match state.ota.spawn_build_from_local(cfg.ota, saved, ssh_override).await {
        Ok(()) => {
            state
                .events
                .push("hub", "ota", format!("上传固件 {fname} 并启动重打包"))
                .await;
            Json(json!({ "ok": true, "started": true }))
        }
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })),
    }
}

#[cfg(feature = "ota")]
async fn api_ota_repack(
    State(state): State<HttpState>,
    Query(q): Query<OtaUploadQuery>,
    body: Bytes,
) -> Response {
    let cfg = state.config.read().await.clone();
    let fname = if q.filename.trim().is_empty() {
        "speaker_ota.bin"
    } else {
        q.filename.trim()
    };
    state
        .events
        .push(
            "hub",
            "ota",
            format!(
                "收到音箱 OTA 钩子重打包请求: {fname} ({:.2} MB)",
                body.len() as f64 / (1024.0 * 1024.0)
            ),
        )
        .await;

    let (info, rootfs_path) = match state.ota.repack_sync_for_speaker(&cfg.ota, fname, &body).await
    {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, "speaker OTA repack failed");
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let Ok(file) = File::open(&rootfs_path).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let stream = ReaderStream::new(file);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, info.rootfs_size.to_string())
        .header("X-OTA-Build-Id", info.id)
        .header("X-OTA-Model", info.model)
        .header("X-OTA-Version", info.version)
        .header("X-OTA-SHA256", info.rootfs_sha256)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(feature = "ota")]
async fn api_ota_hook_script(State(state): State<HttpState>) -> Response {
    let cfg = state.config.read().await.clone();
    let peer_hint = cfg.speakers.first().map(|s| s.ip.as_str());
    let base_url = cfg.effective_http_base_url(peer_hint);
    let script = render_speaker_ota_hook_script(&base_url, &cfg.server.admin_token);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(script))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(feature = "ota")]
async fn api_ota_download(
    State(state): State<HttpState>,
    AxumPath((build_id, filename)): AxumPath<(String, String)>,
) -> Response {
    let cfg = state.config.read().await.clone();
    let path = match state.ota.find_build_file(&cfg.ota, &build_id, &filename).await {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let Ok(meta) = tokio::fs::metadata(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(file) = File::open(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let stream = ReaderStream::new(file);
    let disp = format!("attachment; filename=\"{filename}\"");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, meta.len().to_string())
        .header(header::CONTENT_DISPOSITION, disp)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(feature = "ota")]
async fn api_ota_delete(
    State(state): State<HttpState>,
    AxumPath(build_id): AxumPath<String>,
) -> Json<serde_json::Value> {
    let cfg = state.config.read().await.clone();
    match state.ota.delete_build(&cfg.ota, &build_id).await {
        Ok(()) => Json(json!({ "ok": true })),
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn parses_status_fields_including_nas() {
        let st = parse_status_fields(
            "OK mode=native speech_fd=9 codec=pcm16 turn=3 hijack=10 bypass=5 ota_hook=1 nas=10.0.0.8:19528",
        );
        assert_eq!(st.mode.as_deref(), Some("native"));
        assert_eq!(st.hijack_count, Some(10));
        assert_eq!(st.bypass_count, Some(5));
        assert_eq!(st.ota_hook, Some(true));
        assert_eq!(st.nas.as_deref(), Some("10.0.0.8:19528"));
    }

    #[test]
    fn extracts_admin_token_from_headers() {
        let mut h = HeaderMap::new();
        assert_eq!(extract_request_token(&h), None);
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret123"),
        );
        assert_eq!(extract_request_token(&h), Some("secret123"));
        h.insert("x-admin-token", HeaderValue::from_static("override456"));
        assert_eq!(extract_request_token(&h), Some("override456"));
    }

    #[test]
    fn validates_llm_profile_ids() {
        use crate::config::LlmProfileConfig;

        let mut cfg: AppConfig = serde_yaml::from_str("server:\n  udp_bind: '0.0.0.0:19528'\n").unwrap();
        let make_prof = |id: &str| LlmProfileConfig {
            id: id.into(),
            name: String::new(),
            enabled: true,
            protocol: None,
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            temperature: 0.5,
            max_tokens: 512,
            timeout_secs: 30,
            max_history_turns: 8,
            session_idle_secs: 180,
            thinking: ThinkingConfig::default(),
            system_prompt: String::new(),
        };

        assert!(validate_llm_profiles(&cfg).is_ok());
        cfg.llm_profiles = vec![make_prof("bedroom"), make_prof("living")];
        assert!(validate_llm_profiles(&cfg).is_ok());

        cfg.llm_profiles = vec![make_prof("default")];
        assert!(validate_llm_profiles(&cfg).is_err());

        cfg.llm_profiles = vec![make_prof("  ")];
        assert!(validate_llm_profiles(&cfg).is_err());

        cfg.llm_profiles = vec![make_prof("dup"), make_prof("dup")];
        assert!(validate_llm_profiles(&cfg).is_err());
    }
}
