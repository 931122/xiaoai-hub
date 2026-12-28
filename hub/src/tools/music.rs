use std::collections::HashMap;
#[cfg(feature = "local-music")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use rand::seq::SliceRandom;
use rand::Rng;
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};
#[cfg(feature = "local-music")]
use walkdir::WalkDir;

use crate::config::{
    detect_host_capabilities, AppConfig, NavidromeConfig, NeteaseConfig, SharedConfig,
    SpeakerConfig,
};
use crate::protocol::SpeakerClient;

#[derive(Debug, Clone, Serialize)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    #[serde(skip_serializing)]
    pub source: TrackSource,
}

#[derive(Debug, Clone)]
pub enum TrackSource {
    #[allow(dead_code)]
    Local(PathBuf),
    Navidrome { song_id: String },
    Netease { song_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptionAction {
    Pause,
    Duck,
    None,
}

#[derive(Default)]
struct SpeakerQueue {
    current: Option<Track>,
    queue: Vec<Track>,
    history: Vec<Track>,
    paused: bool,
    interruption: Option<InterruptionAction>,
    last_started_at: Option<Instant>,
    idle_polls: u8,
}

pub struct MusicManager {
    http: Client,
    speaker_client: SpeakerClient,
    local_index: RwLock<Vec<Track>>,
    local_by_id: RwLock<HashMap<String, PathBuf>>,
    recent_tracks: RwLock<HashMap<String, Track>>,
    queues: RwLock<HashMap<String, SpeakerQueue>>,
    netease_cookie: Mutex<Option<String>>,
}

impl MusicManager {
    pub fn new(http: Client, speaker_client: SpeakerClient) -> Self {
        Self {
            http,
            speaker_client,
            local_index: RwLock::new(Vec::new()),
            local_by_id: RwLock::new(HashMap::new()),
            recent_tracks: RwLock::new(HashMap::new()),
            queues: RwLock::new(HashMap::new()),
            netease_cookie: Mutex::new(None),
        }
    }

    pub async fn refresh_local_index(&self, cfg: &AppConfig) {
        if !cfg.music.netease.cookie.trim().is_empty() {
            *self.netease_cookie.lock().await = Some(cfg.music.netease.cookie.trim().to_string());
        }
        #[cfg(feature = "local-music")]
        {
            if !detect_host_capabilities().local_music || !cfg.music.local.enabled {
                self.local_index.write().await.clear();
                self.local_by_id.write().await.clear();
                return;
            }
            let dirs = cfg.music.local.directories.clone();
            let scanned = tokio::task::spawn_blocking(move || scan_local_dirs(&dirs))
                .await
                .unwrap_or_default();

            let count = scanned.len();
            let mut by_id = HashMap::with_capacity(count);
            for t in &scanned {
                if let TrackSource::Local(p) = &t.source {
                    by_id.insert(t.id.clone(), p.clone());
                }
            }
            *self.local_index.write().await = scanned;
            *self.local_by_id.write().await = by_id;
            info!(tracks = count, "indexed local NAS music files");
        }
        #[cfg(not(feature = "local-music"))]
        {
            let _ = detect_host_capabilities();
            self.local_index.write().await.clear();
            self.local_by_id.write().await.clear();
        }
    }

    #[cfg(feature = "local-music")]
    pub async fn resolve_local_track_path(&self, id: &str) -> Option<PathBuf> {
        self.local_by_id.read().await.get(id).cloned()
    }

    pub async fn local_track_count(&self) -> usize {
        self.local_index.read().await.len()
    }

    /// Background watcher: polls `PLAY_STATUS` on speakers with active music queues and advances
    /// to the next track automatically when playback ends.
    pub fn spawn_auto_next_watcher(self: &Arc<Self>, shared_cfg: SharedConfig) {
        let mgr = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(3));
            loop {
                ticker.tick().await;
                let cfg = shared_cfg.read().await.clone();
                if !cfg.music.auto_next {
                    continue;
                }
                let candidates: Vec<String> = {
                    let qs = mgr.queues.read().await;
                    qs.iter()
                        .filter(|(_, q)| {
                            q.current.is_some()
                                && !q.paused
                                && q.interruption.is_none()
                                && (!q.queue.is_empty() || cfg.music.loop_playlist)
                                && q.last_started_at
                                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(6))
                        })
                        .map(|(id, _)| id.clone())
                        .collect()
                };

                for sp_id in candidates {
                    let Some(sp) = cfg.find_speaker_by_id(&sp_id) else {
                        continue;
                    };
                    match mgr
                        .speaker_client
                        .play_status(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token)
                        .await
                    {
                        Ok(0) => {
                            let should_advance = {
                                let mut qs = mgr.queues.write().await;
                                if let Some(q) = qs.get_mut(&sp_id) {
                                    if q.paused || q.interruption.is_some() {
                                        q.idle_polls = 0;
                                        false
                                    } else {
                                        q.idle_polls = q.idle_polls.saturating_add(1);
                                        q.idle_polls >= 2
                                    }
                                } else {
                                    false
                                }
                            };
                            if should_advance {
                                match mgr.play_next(&cfg, sp).await {
                                    Ok(msg) => info!(speaker = %sp_id, "[AUTO_NEXT] {msg}"),
                                    Err(err) => warn!(speaker = %sp_id, "[AUTO_NEXT] failed: {err:#}"),
                                }
                            }
                        }
                        Ok(_) => {
                            if let Some(q) = mgr.queues.write().await.get_mut(&sp_id) {
                                q.idle_polls = 0;
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
        });
    }

    pub async fn interrupt_for_wake(&self, cfg: &AppConfig, speaker: &SpeakerConfig) -> bool {
        let mode = interruption_mode(&cfg.music.interruption.mode);
        {
            let qs = self.queues.read().await;
            let Some(q) = qs.get(&speaker.id) else {
                return false;
            };
            if q.interruption.is_some() {
                return true;
            }
            if q.current.is_none() || q.paused {
                return false;
            }
        }
        let tok = &cfg.server.bridge_token;
        match mode {
            InterruptionAction::Pause => {
                if let Err(err) = self
                    .speaker_client
                    .media(&speaker.ip, speaker.ctrl_port, tok, "pause")
                    .await
                {
                    warn!(speaker = %speaker.id, "pause for wake failed: {err:#}");
                    return false;
                }
            }
            InterruptionAction::Duck => {
                if let Err(err) = self
                    .speaker_client
                    .duck(
                        &speaker.ip,
                        speaker.ctrl_port,
                        tok,
                        cfg.music.interruption.duck_percent,
                    )
                    .await
                {
                    warn!(speaker = %speaker.id, "duck for wake failed: {err:#}");
                    return false;
                }
            }
            InterruptionAction::None => {}
        }
        let mut qs = self.queues.write().await;
        if let Some(q) = qs.get_mut(&speaker.id) {
            if mode == InterruptionAction::Pause {
                q.paused = true;
            }
            q.interruption = Some(mode);
            return true;
        }
        false
    }

    pub async fn restore_after_interruption(&self, cfg: &AppConfig, speaker: &SpeakerConfig) {
        let action = {
            let mut qs = self.queues.write().await;
            qs.get_mut(&speaker.id).and_then(|q| q.interruption.take())
        };
        let tok = &cfg.server.bridge_token;
        match action {
            Some(InterruptionAction::Pause) => {
                if self
                    .speaker_client
                    .media(&speaker.ip, speaker.ctrl_port, tok, "play")
                    .await
                    .is_ok()
                {
                    if let Some(q) = self.queues.write().await.get_mut(&speaker.id) {
                        if q.current.is_some() {
                            q.paused = false;
                            q.idle_polls = 0;
                        }
                    }
                }
            }
            Some(InterruptionAction::Duck) => {
                let _ = self
                    .speaker_client
                    .unduck(&speaker.ip, speaker.ctrl_port, tok)
                    .await;
            }
            Some(InterruptionAction::None) | None => {}
        }
    }

    pub async fn clear_interruption_flag(&self, speaker_id: &str) {
        if let Some(q) = self.queues.write().await.get_mut(speaker_id) {
            q.interruption = None;
        }
    }

    async fn unduck_if_needed(&self, cfg: &AppConfig, speaker: &SpeakerConfig) {
        let was_ducked = {
            let mut qs = self.queues.write().await;
            qs.get_mut(&speaker.id)
                .map(|q| {
                    if q.interruption == Some(InterruptionAction::Duck) {
                        q.interruption = None;
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false)
        };
        if was_ducked {
            let _ = self
                .speaker_client
                .unduck(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token)
                .await;
        }
    }

    pub async fn search_tracks(
        &self,
        cfg: &AppConfig,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<Track>> {
        let q = query.trim().to_ascii_lowercase();
        let mut out = Vec::new();

        if cfg.music.local.enabled {
            let idx = self.local_index.read().await;
            for t in idx.iter() {
                if q.is_empty()
                    || t.title.to_ascii_lowercase().contains(&q)
                    || t.artist.to_ascii_lowercase().contains(&q)
                {
                    out.push(t.clone());
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }

        if cfg.music.navidrome.enabled && out.len() < limit {
            let remain = limit - out.len();
            if let Ok(mut nav_tracks) = self
                .search_navidrome(&cfg.music.navidrome, query, remain)
                .await
            {
                out.append(&mut nav_tracks);
            }
        }

        if cfg.music.netease.enabled && out.len() < limit {
            let remain = limit - out.len();
            if let Ok(mut ne_tracks) = self
                .search_netease(&cfg.music.netease, query, remain)
                .await
            {
                out.append(&mut ne_tracks);
            }
        }

        if !out.is_empty() {
            let mut cache = self.recent_tracks.write().await;
            if cache.len() > 200 {
                cache.clear();
            }
            for t in &out {
                cache.insert(t.id.clone(), t.clone());
            }
        }

        Ok(out)
    }

    async fn resolve_track_by_id(&self, cfg: &AppConfig, raw_id: &str) -> Option<Track> {
        let id = raw_id.trim();
        if id.is_empty() {
            return None;
        }
        if let Some(t) = self.recent_tracks.read().await.get(id).cloned() {
            return Some(t);
        }
        if let Some(t) = self
            .local_index
            .read()
            .await
            .iter()
            .find(|t| t.id == id)
            .cloned()
        {
            return Some(t);
        }
        if let Some(song_id) = id.strip_prefix("nav_") {
            if cfg.music.navidrome.enabled {
                return Some(Track {
                    id: id.to_string(),
                    title: format!("歌曲 {song_id}"),
                    artist: String::new(),
                    source: TrackSource::Navidrome {
                        song_id: song_id.to_string(),
                    },
                });
            }
        }
        if let Some(song_id) = id.strip_prefix("ne_") {
            if cfg.music.netease.enabled {
                return Some(Track {
                    id: id.to_string(),
                    title: format!("歌曲 {song_id}"),
                    artist: String::new(),
                    source: TrackSource::Netease {
                        song_id: song_id.to_string(),
                    },
                });
            }
        }
        None
    }

    pub async fn play_by_query_or_id(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        query: &str,
        song_id: &str,
    ) -> anyhow::Result<String> {
        let sid = song_id.trim();
        if !sid.is_empty() {
            let track = self
                .resolve_track_by_id(cfg, sid)
                .await
                .ok_or_else(|| anyhow!("未找到 song_id 为「{sid}」的歌曲"))?;
            let url = self.track_stream_url(cfg, &track, Some(&speaker.ip)).await?;
            self.unduck_if_needed(cfg, speaker).await;
            self.speaker_client
                .play_url(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, &url)
                .await?;
            {
                let mut qs = self.queues.write().await;
                qs.insert(
                    speaker.id.clone(),
                    SpeakerQueue {
                        current: Some(track.clone()),
                        queue: Vec::new(),
                        history: Vec::new(),
                        paused: false,
                        interruption: None,
                        last_started_at: Some(Instant::now()),
                        idle_polls: 0,
                    },
                );
            }
            return Ok(format!("正在播放 {}", format_track(&track)));
        }
        let q = query.trim();
        if q.is_empty() {
            self.play_random(cfg, speaker, 15).await
        } else {
            self.play_query(cfg, speaker, q).await
        }
    }

    pub async fn play_query(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        query: &str,
    ) -> anyhow::Result<String> {
        let mut tracks = self.search_tracks(cfg, query, 20).await?;
        if tracks.is_empty() {
            return Err(anyhow!("没有在曲库里找到与「{query}」相关的音乐"));
        }
        let first = tracks.remove(0);
        let url = self.track_stream_url(cfg, &first, Some(&speaker.ip)).await?;
        self.unduck_if_needed(cfg, speaker).await;
        self.speaker_client
            .play_url(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, &url)
            .await?;
        {
            let mut qs = self.queues.write().await;
            qs.insert(
                speaker.id.clone(),
                SpeakerQueue {
                    current: Some(first.clone()),
                    queue: tracks,
                    history: Vec::new(),
                    paused: false,
                    interruption: None,
                    last_started_at: Some(Instant::now()),
                    idle_polls: 0,
                },
            );
        }
        Ok(format!("正在播放 {}", format_track(&first)))
    }

    pub async fn add_many_to_queue(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        queries: &str,
        song_ids: &str,
    ) -> anyhow::Result<String> {
        let mut resolved = Vec::new();
        for sid in split_music_items(song_ids) {
            if let Some(track) = self.resolve_track_by_id(cfg, &sid).await {
                resolved.push(track);
            }
        }
        for q in split_music_items(queries) {
            if let Ok(mut found) = self.search_tracks(cfg, &q, 3).await {
                if !found.is_empty() {
                    resolved.push(found.remove(0));
                }
            }
        }
        if resolved.is_empty() {
            return Err(anyhow!("没有在曲库中找到可加入队列的歌曲"));
        }

        let added_names: Vec<String> = resolved.iter().map(format_track).collect();
        let count = resolved.len();
        let should_start = {
            let mut qs = self.queues.write().await;
            let q = qs.entry(speaker.id.clone()).or_default();
            q.queue.extend(resolved);
            q.current.is_none()
        };
        if should_start {
            let started = self.play_next(cfg, speaker).await?;
            return if count > 1 {
                Ok(format!("{started}，其余 {} 首已加入播放队列", count - 1))
            } else {
                Ok(started)
            };
        }
        if count == 1 {
            Ok(format!("已将 {} 加入播放队列", added_names[0]))
        } else {
            Ok(format!(
                "已将 {} 等 {count} 首歌曲加入播放队列",
                added_names[0]
            ))
        }
    }

    pub async fn play_random(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        count: usize,
    ) -> anyhow::Result<String> {
        let mut pool = self.collect_random_pool(cfg, count.clamp(1, 30)).await?;
        let first = pool.remove(0);
        let url = self.track_stream_url(cfg, &first, Some(&speaker.ip)).await?;
        self.unduck_if_needed(cfg, speaker).await;
        self.speaker_client
            .play_url(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, &url)
            .await?;
        {
            let mut qs = self.queues.write().await;
            qs.insert(
                speaker.id.clone(),
                SpeakerQueue {
                    current: Some(first.clone()),
                    queue: pool,
                    history: Vec::new(),
                    paused: false,
                    interruption: None,
                    last_started_at: Some(Instant::now()),
                    idle_polls: 0,
                },
            );
        }
        Ok(format!("为你随机播放 {}", format_track(&first)))
    }

    pub async fn add_random_to_queue(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        count: usize,
    ) -> anyhow::Result<String> {
        let pool = self.collect_random_pool(cfg, count.clamp(1, 20)).await?;
        let n = pool.len();
        let should_start = {
            let mut qs = self.queues.write().await;
            let q = qs.entry(speaker.id.clone()).or_default();
            q.queue.extend(pool);
            q.current.is_none()
        };
        if should_start {
            return self.play_next(cfg, speaker).await;
        }
        Ok(format!("已随机添加 {n} 首歌到播放队列"))
    }

    pub async fn play_next(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
    ) -> anyhow::Result<String> {
        let next_track = {
            let mut qs = self.queues.write().await;
            let Some(q) = qs.get_mut(&speaker.id) else {
                drop(qs);
                return self.play_random(cfg, speaker, 15).await;
            };
            if q.queue.is_empty() {
                if cfg.music.loop_playlist && (!q.history.is_empty() || q.current.is_some()) {
                    let mut cycle = std::mem::take(&mut q.history);
                    if let Some(cur) = q.current.take() {
                        cycle.push(cur);
                    }
                    let next = cycle.remove(0);
                    q.queue = cycle;
                    q.current = Some(next.clone());
                    q.paused = false;
                    q.interruption = None;
                    q.last_started_at = Some(Instant::now());
                    q.idle_polls = 0;
                    next
                } else {
                    drop(qs);
                    return self.play_random(cfg, speaker, 15).await;
                }
            } else {
                let next = q.queue.remove(0);
                if let Some(cur) = q.current.take() {
                    q.history.push(cur);
                }
                q.current = Some(next.clone());
                q.paused = false;
                q.interruption = None;
                q.last_started_at = Some(Instant::now());
                q.idle_polls = 0;
                next
            }
        };
        let url = self.track_stream_url(cfg, &next_track, Some(&speaker.ip)).await?;
        self.speaker_client
            .play_url(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, &url)
            .await?;
        Ok(format!("已切换到下一首 {}", format_track(&next_track)))
    }

    pub async fn play_previous(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
    ) -> anyhow::Result<String> {
        let prev_track = {
            let mut qs = self.queues.write().await;
            let Some(q) = qs.get_mut(&speaker.id) else {
                bail!("没有上一首播放记录");
            };
            let Some(prev) = q.history.pop() else {
                bail!("没有上一首播放记录");
            };
            if let Some(cur) = q.current.take() {
                q.queue.insert(0, cur);
            }
            q.current = Some(prev.clone());
            q.paused = false;
            q.interruption = None;
            q.last_started_at = Some(Instant::now());
            q.idle_polls = 0;
            prev
        };
        let url = self.track_stream_url(cfg, &prev_track, Some(&speaker.ip)).await?;
        self.speaker_client
            .play_url(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, &url)
            .await?;
        Ok(format!("已回到上一首 {}", format_track(&prev_track)))
    }

    pub async fn pause(&self, cfg: &AppConfig, speaker: &SpeakerConfig) -> anyhow::Result<String> {
        let prev_interruption = {
            let mut qs = self.queues.write().await;
            if let Some(q) = qs.get_mut(&speaker.id) {
                q.paused = true;
                q.interruption.take()
            } else {
                None
            }
        };
        if prev_interruption == Some(InterruptionAction::Duck) {
            let _ = self
                .speaker_client
                .unduck(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token)
                .await;
        }
        self.speaker_client
            .media(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, "pause")
            .await?;
        Ok("已暂停播放".to_string())
    }

    pub async fn resume(&self, cfg: &AppConfig, speaker: &SpeakerConfig) -> anyhow::Result<String> {
        let prev_interruption = {
            let mut qs = self.queues.write().await;
            if let Some(q) = qs.get_mut(&speaker.id) {
                q.paused = false;
                q.idle_polls = 0;
                q.interruption.take()
            } else {
                None
            }
        };
        if prev_interruption == Some(InterruptionAction::Duck) {
            let _ = self
                .speaker_client
                .unduck(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token)
                .await;
        }
        self.speaker_client
            .media(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, "play")
            .await?;
        Ok("已继续播放".to_string())
    }

    pub async fn stop(&self, cfg: &AppConfig, speaker: &SpeakerConfig) -> anyhow::Result<String> {
        let removed = self.queues.write().await.remove(&speaker.id);
        if removed.and_then(|q| q.interruption) == Some(InterruptionAction::Duck) {
            let _ = self
                .speaker_client
                .unduck(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token)
                .await;
        }
        self.speaker_client
            .media(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, "stop")
            .await?;
        Ok("已停止音乐播放".to_string())
    }

    pub async fn status(&self, speaker_id: &str) -> Value {
        let qs = self.queues.read().await;
        let Some(q) = qs.get(speaker_id) else {
            return json!({"playing": false, "queue_size": 0});
        };
        json!({
            "playing": q.current.is_some() && !q.paused,
            "paused": q.paused,
            "current": q.current,
            "queue_size": q.queue.len(),
            "upcoming": q.queue.iter().take(5).collect::<Vec<_>>()
        })
    }

    pub async fn netease_auto_login(&self, cfg: &NeteaseConfig) {
        if !cfg.enabled || !cfg.login_on_start || cfg.api_base_url.trim().is_empty() {
            return;
        }
        if self
            .netease_cookie
            .lock()
            .await
            .as_deref()
            .is_some_and(|c| !c.trim().is_empty())
        {
            return;
        }
        let md5_pw = if !cfg.md5_password.trim().is_empty() {
            cfg.md5_password.trim().to_string()
        } else if !cfg.password.is_empty() {
            format!("{:x}", md5::compute(cfg.password.as_bytes()))
        } else {
            return;
        };
        let mode = cfg.login_mode.trim().to_ascii_lowercase();
        let res = match mode.as_str() {
            "phone_password" => {
                let phone = if !cfg.phone.trim().is_empty() {
                    cfg.phone.trim()
                } else {
                    cfg.account.trim()
                };
                if phone.is_empty() {
                    return;
                }
                self.netease_get(
                    cfg,
                    "/login/cellphone",
                    &[("phone", phone.to_string()), ("md5_password", md5_pw)],
                )
                .await
            }
            "email" => {
                let email = cfg.account.trim();
                if email.is_empty() {
                    return;
                }
                self.netease_get(
                    cfg,
                    "/login",
                    &[("email", email.to_string()), ("md5_password", md5_pw)],
                )
                .await
            }
            _ => return,
        };
        match res {
            Ok(data) => {
                if let Some(cookie) = data.get("cookie").and_then(Value::as_str) {
                    if !cookie.trim().is_empty() {
                        *self.netease_cookie.lock().await = Some(cookie.trim().to_string());
                        info!(mode = %mode, "Netease auto-login succeeded");
                    }
                }
            }
            Err(err) => warn!(mode = %mode, "Netease auto-login failed: {err:#}"),
        }
    }

    pub async fn netease_request_code(&self, cfg: &NeteaseConfig) -> anyhow::Result<Value> {
        if !cfg.enabled || cfg.api_base_url.trim().is_empty() {
            bail!("未启用网易云音乐 API");
        }
        let phone = netease_phone_or_account(cfg)?;
        self.netease_get(cfg, "/captcha/sent", &[("phone", phone)])
            .await
    }

    pub async fn netease_submit_code(&self, cfg: &NeteaseConfig, code: &str) -> anyhow::Result<Value> {
        if !cfg.enabled || cfg.api_base_url.trim().is_empty() {
            bail!("未启用网易云音乐 API");
        }
        let phone = netease_phone_or_account(cfg)?;
        let _ = self
            .netease_get(
                cfg,
                "/captcha/verify",
                &[("phone", phone.clone()), ("captcha", code.trim().to_string())],
            )
            .await?;
        let data = self
            .netease_get(
                cfg,
                "/login/cellphone",
                &[("phone", phone), ("captcha", code.trim().to_string())],
            )
            .await?;
        let mut new_cookie = None;
        if let Some(cookie) = data.get("cookie").and_then(Value::as_str) {
            let trimmed = cookie.trim();
            if !trimmed.is_empty() {
                *self.netease_cookie.lock().await = Some(trimmed.to_string());
                new_cookie = Some(trimmed.to_string());
            }
        }
        Ok(json!({
            "ok": true,
            "cookie": new_cookie,
            "message": "网易云验证码登录成功"
        }))
    }

    async fn collect_random_pool(&self, cfg: &AppConfig, count: usize) -> anyhow::Result<Vec<Track>> {
        let mut pool = Vec::new();
        if cfg.music.local.enabled {
            pool.extend(self.local_index.read().await.iter().cloned());
        }
        if cfg.music.navidrome.enabled {
            if let Ok(mut nav) = self.random_navidrome(&cfg.music.navidrome, count).await {
                pool.append(&mut nav);
            }
        }
        if cfg.music.netease.enabled && pool.is_empty() {
            if let Ok(mut ne) = self.search_netease(&cfg.music.netease, "热门", count).await {
                pool.append(&mut ne);
            }
        }
        if pool.is_empty() {
            return Err(anyhow!("本地目录、Navidrome 和网易云都没有可用歌曲"));
        }
        {
            let mut rng = rand::thread_rng();
            pool.shuffle(&mut rng);
        }
        pool.truncate(count);
        Ok(pool)
    }

    async fn track_stream_url(
        &self,
        cfg: &AppConfig,
        track: &Track,
        peer_ip: Option<&str>,
    ) -> anyhow::Result<String> {
        match &track.source {
            TrackSource::Local(_) => {
                let base = cfg.effective_http_base_url(peer_ip);
                Ok(format!("{base}/media/{}", track.id))
            }
            TrackSource::Navidrome { song_id } => {
                build_subsonic_url(&cfg.music.navidrome, "stream.view", &[("id", song_id)])
            }
            TrackSource::Netease { song_id } => {
                let data = self
                    .netease_get(
                        &cfg.music.netease,
                        "/song/url/v1",
                        &[
                            ("id", song_id.clone()),
                            ("level", cfg.music.netease.default_level.clone()),
                        ],
                    )
                    .await?;
                data.pointer("/data/0/url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .ok_or_else(|| anyhow!("网易云歌曲暂无可播放链接（可能需要先验证码登录）"))
            }
        }
    }

    async fn search_navidrome(
        &self,
        nav: &NavidromeConfig,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<Track>> {
        let count_str = limit.to_string();
        let url = build_subsonic_url(
            nav,
            "search3.view",
            &[
                ("query", query),
                ("songCount", &count_str),
                ("albumCount", "0"),
                ("artistCount", "0"),
                ("f", "json"),
            ],
        )?;
        let resp: Value = self
            .http
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        check_subsonic_error(&resp)?;
        let songs = resp
            .pointer("/subsonic-response/searchResult3/song")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(parse_subsonic_songs(songs))
    }

    async fn random_navidrome(
        &self,
        nav: &NavidromeConfig,
        size: usize,
    ) -> anyhow::Result<Vec<Track>> {
        let size_str = size.to_string();
        let url = build_subsonic_url(
            nav,
            "getRandomSongs.view",
            &[("size", &size_str), ("f", "json")],
        )?;
        let resp: Value = self
            .http
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        check_subsonic_error(&resp)?;
        let songs = resp
            .pointer("/subsonic-response/randomSongs/song")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(parse_subsonic_songs(songs))
    }

    async fn search_netease(
        &self,
        cfg: &NeteaseConfig,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<Track>> {
        let data = self
            .netease_get(
                cfg,
                "/cloudsearch",
                &[
                    ("keywords", query.to_string()),
                    ("limit", limit.to_string()),
                ],
            )
            .await?;
        let songs = data
            .pointer("/result/songs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(songs
            .into_iter()
            .filter_map(|s| {
                let id = s.get("id")?.as_i64()?.to_string();
                let title = s.get("name").and_then(Value::as_str).unwrap_or("未知歌曲").to_string();
                let artist = s
                    .get("ar")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|a| a.get("name").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("/")
                    })
                    .unwrap_or_default();
                Some(Track {
                    id: format!("ne_{id}"),
                    title,
                    artist,
                    source: TrackSource::Netease { song_id: id },
                })
            })
            .collect())
    }

    async fn netease_get(
        &self,
        cfg: &NeteaseConfig,
        path: &str,
        params: &[(&str, String)],
    ) -> anyhow::Result<Value> {
        let cookie = self.netease_cookie.lock().await.clone();
        let base = cfg.api_base_url.trim_end_matches('/');
        let mut url = url::Url::parse(&format!("{base}{path}"))?;
        {
            let mut qp = url.query_pairs_mut();
            for (k, v) in params {
                qp.append_pair(k, v);
            }
            if let Some(ck) = cookie.as_deref() {
                if !ck.is_empty() {
                    qp.append_pair("cookie", ck);
                }
            }
        }
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let snippet: String = body.chars().take(200).collect();
            bail!("网易云 API HTTP {status}: {snippet}");
        }
        let v: Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("网易云 API 返回非 JSON: {e}"))?;
        if let Some(code) = v.get("code").and_then(Value::as_i64) {
            if code != 200 {
                let msg = v
                    .get("message")
                    .or_else(|| v.get("msg"))
                    .and_then(Value::as_str)
                    .unwrap_or("请求失败");
                bail!("网易云 API 错误 (code={code}): {msg}");
            }
        }
        Ok(v)
    }
}

fn netease_phone_or_account(cfg: &NeteaseConfig) -> anyhow::Result<String> {
    let p = if !cfg.phone.trim().is_empty() {
        cfg.phone.trim()
    } else {
        cfg.account.trim()
    };
    if p.is_empty() {
        bail!("请先填写网易云手机号");
    }
    Ok(p.to_string())
}

fn check_subsonic_error(resp: &Value) -> anyhow::Result<()> {
    if resp.pointer("/subsonic-response/status").and_then(Value::as_str) == Some("failed") {
        let msg = resp
            .pointer("/subsonic-response/error/message")
            .and_then(Value::as_str)
            .unwrap_or("Subsonic API error");
        bail!("Navidrome 错误: {msg}");
    }
    Ok(())
}

fn interruption_mode(raw: &str) -> InterruptionAction {
    match raw.trim().to_ascii_lowercase().as_str() {
        "duck" | "lower_volume" => InterruptionAction::Duck,
        "none" | "keep_playing" => InterruptionAction::None,
        _ => InterruptionAction::Pause,
    }
}

fn parse_subsonic_songs(songs: Vec<Value>) -> Vec<Track> {
    songs
        .into_iter()
        .filter_map(|s| {
            let id = s.get("id")?.as_str()?.to_string();
            let title = s.get("title").and_then(Value::as_str).unwrap_or("未知歌曲").to_string();
            let artist = s.get("artist").and_then(Value::as_str).unwrap_or("").to_string();
            Some(Track {
                id: format!("nav_{id}"),
                title,
                artist,
                source: TrackSource::Navidrome { song_id: id },
            })
        })
        .collect()
}

fn build_subsonic_url(
    nav: &NavidromeConfig,
    endpoint: &str,
    extra: &[(&str, &str)],
) -> anyhow::Result<String> {
    let base = nav.base_url.trim_end_matches('/');
    let mut url = url::Url::parse(&format!("{base}/rest/{endpoint}"))
        .with_context(|| format!("invalid navidrome base_url: {}", nav.base_url))?;
    let salt: String = rand::thread_rng()
        .sample_iter(&rand::distributions::Alphanumeric)
        .take(8)
        .map(char::from)
        .collect();
    let token = format!("{:x}", md5::compute(format!("{}{}", nav.password, salt)));
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("u", &nav.username);
        qp.append_pair("t", &token);
        qp.append_pair("s", &salt);
        qp.append_pair("v", "1.16.1");
        qp.append_pair("c", "xiaoai-hub");
        for (k, v) in extra {
            qp.append_pair(k, v);
        }
    }
    Ok(url.to_string())
}

#[cfg(feature = "local-music")]
fn scan_local_dirs(dirs: &[String]) -> Vec<Track> {
    let mut tracks = Vec::new();
    for dir in dirs {
        let root = Path::new(dir);
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(root).follow_links(true).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if !is_audio_file(path) {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();
            let artist = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let id = format!("{:x}", md5::compute(path.to_string_lossy().as_bytes()));
            tracks.push(Track {
                id,
                title: stem,
                artist,
                source: TrackSource::Local(path.to_path_buf()),
            });
        }
    }
    tracks
}

#[cfg(feature = "local-music")]
fn is_audio_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("mp3" | "flac" | "m4a" | "wav" | "ogg" | "opus" | "aac")
    )
}

fn format_track(t: &Track) -> String {
    if t.artist.is_empty() {
        t.title.clone()
    } else {
        format!("{} - {}", t.artist, t.title)
    }
}

fn split_music_items(raw: &str) -> Vec<String> {
    raw.split(['\n', ';', '；', ',', '，'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_batch_music_queries_and_ids() {
        assert_eq!(
            split_music_items("周杰伦 晴天；林俊杰 江南\n陈奕迅 十年, 稻香"),
            vec!["周杰伦 晴天", "林俊杰 江南", "陈奕迅 十年", "稻香"]
        );
        assert_eq!(
            split_music_items("nav_101; ne_202\n"),
            vec!["nav_101", "ne_202"]
        );
    }

    #[tokio::test]
    async fn mock_navidrome_and_netease_apis_work() {
        use axum::routing::get;
        use axum::{Json, Router};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route(
                "/rest/search3.view",
                get(|| async {
                    Json(json!({
                        "subsonic-response": {
                            "status": "ok",
                            "searchResult3": {
                                "song": [{"id": "s1", "title": "晴天", "artist": "周杰伦"}]
                            }
                        }
                    }))
                }),
            )
            .route(
                "/cloudsearch",
                get(|| async {
                    Json(json!({
                        "code": 200,
                        "result": {
                            "songs": [{"id": 186016, "name": "晴天", "ar": [{"name": "周杰伦"}]}]
                        }
                    }))
                }),
            )
            .route(
                "/captcha/verify",
                get(|| async {
                    Json(json!({ "code": 503, "message": "验证码错误" }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mgr = MusicManager::new(Client::new(), SpeakerClient::new());
        let nav_cfg = NavidromeConfig {
            enabled: true,
            base_url: format!("http://{addr}"),
            username: "u".into(),
            password: "p".into(),
        };
        let nav_tracks = mgr.search_navidrome(&nav_cfg, "晴天", 5).await.unwrap();
        assert_eq!(nav_tracks.len(), 1);
        assert_eq!(nav_tracks[0].id, "nav_s1");

        let ne_cfg = NeteaseConfig {
            enabled: true,
            api_base_url: format!("http://{addr}"),
            phone: "13800138000".into(),
            ..NeteaseConfig::default()
        };
        let ne_tracks = mgr.search_netease(&ne_cfg, "晴天", 5).await.unwrap();
        assert_eq!(ne_tracks.len(), 1);
        assert_eq!(ne_tracks[0].id, "ne_186016");

        let err = mgr.netease_submit_code(&ne_cfg, "0000").await.unwrap_err().to_string();
        assert!(err.contains("503") && err.contains("验证码错误"));
        srv.abort();
    }
}
