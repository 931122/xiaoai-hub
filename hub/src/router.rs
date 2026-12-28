use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::asr::{AudioPipeline, AudioPushOutcome};
use crate::config::{normalize_mode, AppConfig, FastPathAction, SharedConfig, SpeakerConfig};
use crate::events::EventLog;
use crate::llm::LlmEngine;
use crate::protocol::{BridgeEvent, BridgeEventTag, DialogDedup, SpeakerClient};
use crate::tools::ir::send_ir_command;
use crate::tools::music::MusicManager;

#[derive(Debug, Clone)]
struct FollowupState {
    active: bool,
    opened_at: Instant,
    turns: u32,
    last_wake_event_at: Option<Instant>,
}

impl Default for FollowupState {
    fn default() -> Self {
        Self {
            active: false,
            opened_at: Instant::now() - Duration::from_secs(3600),
            turns: 0,
            last_wake_event_at: None,
        }
    }
}

pub struct VoiceRouter {
    config: SharedConfig,
    speaker_client: SpeakerClient,
    music: Arc<MusicManager>,
    asr: Arc<AudioPipeline>,
    llm: Arc<LlmEngine>,
    events: Arc<EventLog>,
    dedup: DialogDedup,
    active_tasks: Mutex<HashMap<String, JoinHandle<()>>>,
    followup_timers: Mutex<HashMap<String, JoinHandle<()>>>,
    followup_states: Mutex<HashMap<String, FollowupState>>,
}

impl VoiceRouter {
    pub fn new(
        config: SharedConfig,
        speaker_client: SpeakerClient,
        music: Arc<MusicManager>,
        asr: Arc<AudioPipeline>,
        llm: Arc<LlmEngine>,
        events: Arc<EventLog>,
    ) -> Self {
        Self {
            config,
            speaker_client,
            music,
            asr,
            llm,
            events,
            dedup: DialogDedup::new(Duration::from_secs(30)),
            active_tasks: Mutex::new(HashMap::new()),
            followup_timers: Mutex::new(HashMap::new()),
            followup_states: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `(is_self_followup_wake, should_log_event)`.
    async fn on_wake_signal(&self, source_ip: &str) -> (bool, bool) {
        let mut map = self.followup_states.lock().await;
        let st = map.entry(source_ip.to_string()).or_default();
        let now = Instant::now();
        let is_self_followup = st.active && st.opened_at.elapsed() < Duration::from_secs(3);
        let should_log = st
            .last_wake_event_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(1500));
        if should_log {
            st.last_wake_event_at = Some(now);
        }
        if !is_self_followup {
            st.active = false;
            st.turns = 0;
        }
        (is_self_followup, should_log)
    }

    /// Consumes whether this utterance arrived inside an active follow-up window,
    /// returning `(from_followup, current_followup_turns)`.
    async fn consume_followup_state(&self, source_ip: &str, timeout_secs: u64) -> (bool, u32) {
        let mut map = self.followup_states.lock().await;
        let st = map.entry(source_ip.to_string()).or_default();
        let valid_window = Duration::from_secs(timeout_secs.max(4) + 8);
        let from_followup = st.active && st.opened_at.elapsed() <= valid_window;
        st.active = false;
        if !from_followup {
            st.turns = 0;
        }
        (from_followup, st.turns)
    }

    async fn mark_followup_opened(&self, source_ip: &str) -> u32 {
        let mut map = self.followup_states.lock().await;
        let st = map.entry(source_ip.to_string()).or_default();
        st.active = true;
        st.opened_at = Instant::now();
        st.turns = st.turns.saturating_add(1);
        st.turns
    }

    async fn reset_followup_state(&self, source_ip: &str) {
        let mut map = self.followup_states.lock().await;
        if let Some(st) = map.get_mut(source_ip) {
            st.active = false;
            st.turns = 0;
        }
    }

    pub async fn handle_event(self: &Arc<Self>, ev: BridgeEvent) {
        match ev.tag {
            BridgeEventTag::Wake => {
                let (is_self_followup, should_log) = self.on_wake_signal(&ev.source_ip).await;
                let cfg = self.config.read().await.clone();
                let sp = resolve_speaker(&cfg, &ev.source_ip);
                if is_self_followup {
                    // Self-triggered by continue_dialog: keep idle timeout timer running!
                    self.show_led(&cfg, &sp, cfg.led.listening).await;
                    if should_log {
                        self.events.push(&sp.id, "FOLLOWUP", "免唤醒追问监听").await;
                    }
                } else {
                    self.cancel_followup_timer(&ev.source_ip).await;
                    self.cancel_active_task(&ev.source_ip).await;
                    let _ = self
                        .speaker_client
                        .abort_output(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token)
                        .await;
                    self.music.interrupt_for_wake(&cfg, &sp).await;
                    self.show_led(&cfg, &sp, cfg.led.listening).await;
                    if should_log {
                        self.events.push(&sp.id, "WAKE", "唤醒监听").await;
                    }
                }
            }
            BridgeEventTag::AsrPartial => {
                self.cancel_followup_timer(&ev.source_ip).await;
                self.cancel_active_task(&ev.source_ip).await;
                let cfg = self.config.read().await.clone();
                let sp = resolve_speaker(&cfg, &ev.source_ip);
                self.music.interrupt_for_wake(&cfg, &sp).await;
                self.show_led(&cfg, &sp, cfg.led.user_speaking).await;
            }
            BridgeEventTag::ModeChanged => {
                let m = ev.payload_text();
                info!(ip = %ev.source_ip, mode = %m, "speaker mode changed");
                let cfg = self.config.read().await;
                let sp = resolve_speaker(&cfg, &ev.source_ip);
                drop(cfg);
                self.events.push(&sp.id, "MODE", format!("模式切换为 {m}")).await;
            }
            BridgeEventTag::NativeHijack => {
                let raw_text = ev.payload_text();
                if raw_text.is_empty() {
                    return;
                }
                let dedup_key = format!("nh:{}:{}", ev.source_ip, ev.dialog_id);
                if !self.dedup.check_and_record(&dedup_key).await {
                    return;
                }
                self.cancel_followup_timer(&ev.source_ip).await;
                self.cancel_active_task(&ev.source_ip).await;
                let cfg = self.config.read().await.clone();
                let (from_followup, followup_turns) = self
                    .consume_followup_state(&ev.source_ip, cfg.dialog.followup_timeout_secs)
                    .await;
                let sp = resolve_speaker(&cfg, &ev.source_ip);
                self.music.interrupt_for_wake(&cfg, &sp).await;
                let matched_rule = cfg.match_hijack_rule(&sp, &raw_text);
                let override_profile = matched_rule.and_then(|r| {
                    let p = r.llm_profile.trim();
                    if p.is_empty() { None } else { Some(p.to_string()) }
                });
                let strip_prefixes = cfg.effective_strip_prefixes_for_speaker(&sp);
                let effective_text = strip_hijack_prefix(&raw_text, &strip_prefixes);
                info!(
                    ip = %ev.source_ip,
                    dialog = %ev.dialog_id,
                    raw = %raw_text,
                    effective = %effective_text,
                    from_followup,
                    override_profile = override_profile.as_deref().unwrap_or(""),
                    "[NATIVE_HIJACK]"
                );
                self.events
                    .push(
                        &sp.id,
                        "NATIVE_HIJACK",
                        if effective_text != raw_text {
                            format!("{raw_text} → {effective_text}")
                        } else {
                            raw_text.clone()
                        },
                    )
                    .await;
                self.spawn_utterance_task(
                    ev.source_ip,
                    effective_text,
                    true,
                    from_followup,
                    followup_turns,
                    override_profile,
                )
                .await;
            }
            BridgeEventTag::NativeAsr => {
                let text = ev.payload_text();
                info!(ip = %ev.source_ip, dialog = %ev.dialog_id, text = %text, "[NATIVE_ASR]");
                if !text.is_empty() {
                    let cfg = self.config.read().await;
                    let sp = resolve_speaker(&cfg, &ev.source_ip);
                    drop(cfg);
                    self.events.push(&sp.id, "NATIVE_ASR", text).await;
                }
            }
            BridgeEventTag::LlmBypass => {
                let text = ev.payload_text();
                let dedup_key = format!("bp:{}:{}", ev.source_ip, ev.dialog_id);
                if !self.dedup.check_and_record(&dedup_key).await {
                    return;
                }
                self.cancel_followup_timer(&ev.source_ip).await;
                self.cancel_active_task(&ev.source_ip).await;
                self.reset_followup_state(&ev.source_ip).await;
                let cfg = self.config.read().await.clone();
                let sp = resolve_speaker(&cfg, &ev.source_ip);
                info!(
                    ip = %ev.source_ip,
                    dialog = %ev.dialog_id,
                    text = %text,
                    "[LLM_BYPASS] handed back to native XiaoAI"
                );
                self.cleanup_leds(&cfg, &sp).await;
                if !text.is_empty() {
                    self.events.push(&sp.id, "LLM_BYPASS", text).await;
                }
                // Give native XiaoAI ~5s to play its reply before restoring any interrupted Hub music.
                let music = self.music.clone();
                let cfg_clone = cfg.clone();
                let sp_clone = sp.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    music.restore_after_interruption(&cfg_clone, &sp_clone).await;
                });
            }
            BridgeEventTag::AsrFinal => {
                let raw_text = ev.payload_text();
                if raw_text.is_empty() {
                    return;
                }
                let dedup_key = format!("{}:{}", ev.source_ip, ev.dialog_id);
                if !self.dedup.check_and_record(&dedup_key).await {
                    return;
                }
                self.cancel_followup_timer(&ev.source_ip).await;
                let cfg = self.config.read().await.clone();
                let (from_followup, followup_turns) = self
                    .consume_followup_state(&ev.source_ip, cfg.dialog.followup_timeout_secs)
                    .await;
                let sp = resolve_speaker(&cfg, &ev.source_ip);
                let matched_rule = cfg.match_hijack_rule(&sp, &raw_text);
                let override_profile = matched_rule.and_then(|r| {
                    let p = r.llm_profile.trim();
                    if p.is_empty() { None } else { Some(p.to_string()) }
                });
                let strip_prefixes = cfg.effective_strip_prefixes_for_speaker(&sp);
                let effective_text = strip_hijack_prefix(&raw_text, &strip_prefixes);
                info!(
                    ip = %ev.source_ip,
                    dialog = %ev.dialog_id,
                    raw = %raw_text,
                    effective = %effective_text,
                    from_followup,
                    override_profile = override_profile.as_deref().unwrap_or(""),
                    "[ASR_FINAL]"
                );
                self.events
                    .push(
                        &sp.id,
                        "ASR_FINAL",
                        if effective_text != raw_text {
                            format!("{raw_text} → {effective_text}")
                        } else {
                            raw_text
                        },
                    )
                    .await;
                self.spawn_utterance_task(
                    ev.source_ip,
                    effective_text,
                    false,
                    from_followup,
                    followup_turns,
                    override_profile,
                )
                .await;
            }
            BridgeEventTag::Prepare => {
                let (is_self_followup, _) = self.on_wake_signal(&ev.source_ip).await;
                let cfg = self.config.read().await.clone();
                let sp = resolve_speaker(&cfg, &ev.source_ip);
                if !is_self_followup {
                    self.cancel_followup_timer(&ev.source_ip).await;
                    self.cancel_active_task(&ev.source_ip).await;
                    let _ = self
                        .speaker_client
                        .abort_output(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token)
                        .await;
                    self.music.interrupt_for_wake(&cfg, &sp).await;
                }
                self.show_led(&cfg, &sp, cfg.led.listening).await;
                self.asr.on_prepare(&ev.source_ip, &ev.dialog_id, &cfg.asr).await;
            }
            BridgeEventTag::Audio => {
                let cfg = self.config.read().await.clone();
                let outcome = self
                    .asr
                    .on_audio_chunk(&ev.source_ip, &ev.dialog_id, &ev.payload, &cfg.asr)
                    .await;
                self.handle_audio_outcome(ev.source_ip, outcome, true).await;
            }
            BridgeEventTag::End => {
                let cfg = self.config.read().await.clone();
                if let Some(outcome) = self.asr.on_end(&ev.source_ip, &cfg.asr).await {
                    self.handle_audio_outcome(ev.source_ip, outcome, false).await;
                }
            }
            BridgeEventTag::Cancel => {
                self.asr.on_cancel(&ev.source_ip).await;
                self.cancel_followup_timer(&ev.source_ip).await;
                self.reset_followup_state(&ev.source_ip).await;
                let cfg = self.config.read().await.clone();
                let sp = resolve_speaker(&cfg, &ev.source_ip);
                self.cleanup_leds(&cfg, &sp).await;
                self.music.restore_after_interruption(&cfg, &sp).await;
            }
            _ => {}
        }
    }

    async fn handle_audio_outcome(
        self: &Arc<Self>,
        source_ip: String,
        outcome: AudioPushOutcome,
        send_finish_dialog: bool,
    ) {
        match outcome {
            AudioPushOutcome::Continue => {}
            AudioPushOutcome::SpeechStarted => {
                let cfg = self.config.read().await.clone();
                let sp = resolve_speaker(&cfg, &source_ip);
                self.show_led(&cfg, &sp, cfg.led.user_speaking).await;
            }
            AudioPushOutcome::RealtimeTranscript { dialog_id, text } => {
                let dedup_key = format!("rt:{}:{}", source_ip, dialog_id);
                if !self.dedup.check_and_record(&dedup_key).await {
                    return;
                }
                let cfg = self.config.read().await.clone();
                let sp = resolve_speaker(&cfg, &source_ip);
                if send_finish_dialog {
                    let _ = self
                        .speaker_client
                        .finish_dialog(&sp.ip, sp.ctrl_port, &cfg.server.bridge_token)
                        .await;
                }
                if text.trim().is_empty() {
                    self.cleanup_leds(&cfg, &sp).await;
                    self.music.restore_after_interruption(&cfg, &sp).await;
                } else {
                    self.cancel_followup_timer(&source_ip).await;
                    let (from_followup, followup_turns) = self
                        .consume_followup_state(&source_ip, cfg.dialog.followup_timeout_secs)
                        .await;
                    let matched_rule = cfg.match_hijack_rule(&sp, &text);
                    let override_profile = matched_rule.and_then(|r| {
                        let p = r.llm_profile.trim();
                        if p.is_empty() { None } else { Some(p.to_string()) }
                    });
                    let strip_prefixes = cfg.effective_strip_prefixes_for_speaker(&sp);
                    let effective_text = strip_hijack_prefix(&text, &strip_prefixes);
                    info!(speaker = %sp.id, raw = %text, effective = %effective_text, from_followup, "[REALTIME_ASR_OK]");
                    self.events
                        .push(
                            &sp.id,
                            "AUDIO_ASR",
                            if effective_text != text {
                                format!("{text} → {effective_text}")
                            } else {
                                text
                            },
                        )
                        .await;
                    self.spawn_utterance_task(
                        source_ip,
                        effective_text,
                        false,
                        from_followup,
                        followup_turns,
                        override_profile,
                    )
                    .await;
                }
            }
            AudioPushOutcome::ReadyToTranscribe { dialog_id, pcm } => {
                self.spawn_audio_transcribe_task(source_ip, dialog_id, pcm, send_finish_dialog)
                    .await;
            }
        }
    }

    async fn cancel_active_task(&self, source_ip: &str) {
        let mut tasks = self.active_tasks.lock().await;
        if let Some(old) = tasks.remove(source_ip) {
            if !old.is_finished() {
                old.abort();
            }
        }
    }

    async fn cancel_followup_timer(&self, source_ip: &str) {
        let mut timers = self.followup_timers.lock().await;
        if let Some(old) = timers.remove(source_ip) {
            if !old.is_finished() {
                old.abort();
            }
        }
    }

    async fn spawn_utterance_task(
        self: &Arc<Self>,
        source_ip: String,
        text: String,
        from_native_hijack: bool,
        from_followup: bool,
        followup_turns: u32,
        override_profile: Option<String>,
    ) {
        let router = self.clone();
        let ip_clone = source_ip.clone();
        let handle = tokio::spawn(async move {
            if let Err(err) = router
                .process_utterance(
                    &ip_clone,
                    &text,
                    from_native_hijack,
                    from_followup,
                    followup_turns,
                    override_profile,
                )
                .await
            {
                error!(ip = %ip_clone, "failed to process utterance: {err:#}");
            }
        });
        let mut tasks = self.active_tasks.lock().await;
        if let Some(old) = tasks.insert(source_ip, handle) {
            if !old.is_finished() {
                old.abort();
            }
        }
    }

    async fn spawn_audio_transcribe_task(
        self: &Arc<Self>,
        source_ip: String,
        dialog_id: String,
        pcm: Vec<u8>,
        send_finish_dialog: bool,
    ) {
        let dedup_key = format!("audio:{}:{}", source_ip, dialog_id);
        if !self.dedup.check_and_record(&dedup_key).await {
            return;
        }
        let router = self.clone();
        let ip_clone = source_ip.clone();
        let handle = tokio::spawn(async move {
            let cfg = router.config.read().await.clone();
            let speaker = resolve_speaker(&cfg, &ip_clone);
            if send_finish_dialog {
                let _ = router
                    .speaker_client
                    .finish_dialog(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token)
                    .await;
            }
            if pcm.is_empty() {
                router.cleanup_leds(&cfg, &speaker).await;
                router.music.restore_after_interruption(&cfg, &speaker).await;
                return;
            }
            router.show_led(&cfg, &speaker, cfg.led.thinking).await;
            info!(
                speaker = %speaker.id,
                dialog = %dialog_id,
                bytes = pcm.len(),
                "[AUDIO_ASR] transcribing captured PCM"
            );
            match router.asr.transcribe(&cfg.asr, &pcm).await {
                Ok(text) if !text.is_empty() => {
                    router.cancel_followup_timer(&ip_clone).await;
                    let (from_followup, followup_turns) = router
                        .consume_followup_state(&ip_clone, cfg.dialog.followup_timeout_secs)
                        .await;
                    let matched_rule = cfg.match_hijack_rule(&speaker, &text);
                    let override_profile = matched_rule.and_then(|r| {
                        let p = r.llm_profile.trim();
                        if p.is_empty() { None } else { Some(p.to_string()) }
                    });
                    let strip_prefixes = cfg.effective_strip_prefixes_for_speaker(&speaker);
                    let effective_text = strip_hijack_prefix(&text, &strip_prefixes);
                    info!(speaker = %speaker.id, raw = %text, effective = %effective_text, from_followup, "[AUDIO_ASR_OK]");
                    router
                        .events
                        .push(
                            &speaker.id,
                            "AUDIO_ASR",
                            if effective_text != text {
                                format!("{text} → {effective_text}")
                            } else {
                                text
                            },
                        )
                        .await;
                    if let Err(err) = router
                        .process_utterance(
                            &ip_clone,
                            &effective_text,
                            false,
                            from_followup,
                            followup_turns,
                            override_profile,
                        )
                        .await
                    {
                        error!(ip = %ip_clone, "failed to process transcribed audio: {err:#}");
                    }
                }
                Ok(_) => {
                    info!(speaker = %speaker.id, "[AUDIO_ASR] empty transcript ignored");
                    router.cleanup_leds(&cfg, &speaker).await;
                    router.music.restore_after_interruption(&cfg, &speaker).await;
                }
                Err(err) => {
                    warn!(speaker = %speaker.id, "audio ASR failed: {err:#}");
                    router.speak_and_wait(&cfg, &speaker, &format!("语音识别失败，{}", err)).await;
                    router.cleanup_leds(&cfg, &speaker).await;
                    router.music.restore_after_interruption(&cfg, &speaker).await;
                }
            }
        });

        let mut tasks = self.active_tasks.lock().await;
        if let Some(old) = tasks.insert(source_ip, handle) {
            if !old.is_finished() {
                old.abort();
            }
        }
    }

    async fn process_utterance(
        self: &Arc<Self>,
        source_ip: &str,
        text: &str,
        from_native_hijack: bool,
        from_followup: bool,
        followup_turns: u32,
        override_profile: Option<String>,
    ) -> anyhow::Result<()> {
        let cfg = self.config.read().await.clone();
        let speaker = resolve_speaker(&cfg, source_ip);
        self.show_led(&cfg, &speaker, cfg.led.thinking).await;

        // 0. Follow-up noise filter: ignore 1-char filler/ambient sounds during auto-opened follow-up
        if from_followup && is_followup_noise(text) {
            info!(speaker = %speaker.id, text, "ignoring ambient filler in continuous follow-up");
            self.events
                .push(&speaker.id, "END_DIALOG", format!("忽略追问杂音：{text}"))
                .await;
            self.reset_followup_state(source_ip).await;
            self.cleanup_leds(&cfg, &speaker).await;
            self.music.restore_after_interruption(&cfg, &speaker).await;
            return Ok(());
        }

        // 1. Fast path (< 20ms, skips LLM entirely unless a hijack rule explicitly pinned an AI profile)
        if override_profile.is_none() {
            if let Some((reply, started_music, end_session)) =
                self.try_fast_path(&cfg, &speaker, text).await
            {
                self.events
                    .push(
                        &speaker.id,
                        "FAST_PATH",
                        if reply.is_empty() {
                            format!("执行快路径: {text}")
                        } else {
                            reply.clone()
                        },
                    )
                    .await;
                self.shut_led(&cfg, &speaker, cfg.led.thinking).await;
                if !reply.is_empty() {
                    self.show_led(&cfg, &speaker, cfg.led.speaking).await;
                    self.speak_and_wait(&cfg, &speaker, &reply).await;
                }
                self.cleanup_leds(&cfg, &speaker).await;
                if started_music {
                    self.music.clear_interruption_flag(&speaker.id).await;
                } else {
                    self.music.restore_after_interruption(&cfg, &speaker).await;
                }
                if end_session {
                    self.reset_followup_state(source_ip).await;
                    self.llm.reset_session(&speaker.id).await;
                }
                return Ok(());
            }
        }

        // 1.5 Local instant stop/exit intent (0ms silent termination, never relies on LLM tool call)
        if is_local_exit_command(text, from_followup) {
            info!(speaker = %speaker.id, text, from_followup, "local exit intent detected; ending dialog silently");
            self.events
                .push(&speaker.id, "END_DIALOG", format!("结束对话：{text}"))
                .await;
            self.reset_followup_state(source_ip).await;
            self.llm.reset_session(&speaker.id).await;
            self.cleanup_leds(&cfg, &speaker).await;
            self.music.restore_after_interruption(&cfg, &speaker).await;
            return Ok(());
        }

        // 2. LLM + Tool Calling
        let chat_res = self
            .llm
            .chat_with_profile(&cfg, &speaker, text, override_profile.as_deref())
            .await;
        self.shut_led(&cfg, &speaker, cfg.led.thinking).await;

        match chat_res {
            Ok(reply) => {
                if !reply.text.is_empty() {
                    let event_text = if !reply.model.trim().is_empty() {
                        match reply.profile_name.as_deref().filter(|s| !s.is_empty()) {
                            Some(pname) => {
                                format!("[{pname} · {}] {}", reply.model.trim(), reply.text)
                            }
                            None => format!("[{}] {}", reply.model.trim(), reply.text),
                        }
                    } else {
                        reply.text.clone()
                    };
                    self.events.push(&speaker.id, "LLM_REPLY", event_text).await;
                    self.show_led(&cfg, &speaker, cfg.led.speaking).await;
                    self.speak_and_wait(&cfg, &speaker, &reply.text).await;
                    self.shut_led(&cfg, &speaker, cfg.led.speaking).await;
                }

                if reply.started_new_music {
                    self.reset_followup_state(source_ip).await;
                    self.music.clear_interruption_flag(&speaker.id).await;
                    self.cleanup_leds(&cfg, &speaker).await;
                    return Ok(());
                }

                let allow_continuous = if from_native_hijack {
                    cfg.native_hijack.continuous_dialog
                } else {
                    cfg.dialog.continuous_dialog
                };

                let max_turns = cfg.dialog.max_followup_turns;
                let reached_turn_cap = max_turns > 0 && followup_turns >= max_turns;
                let heuristic_end = should_end_after_llm(text, &reply.text, from_followup);
                let should_end = reply.should_end || heuristic_end || reached_turn_cap;

                if allow_continuous && !should_end {
                    let next_turn = self.mark_followup_opened(source_ip).await;
                    let window_secs = cfg.dialog.followup_timeout_secs.max(4) + 3;
                    info!(
                        speaker = %speaker.id,
                        turn = next_turn,
                        max_turns,
                        "opening follow-up capture for continuous dialog"
                    );
                    self.show_led(&cfg, &speaker, cfg.led.listening).await;
                    let _ = self
                        .speaker_client
                        .continue_dialog(
                            &speaker.ip,
                            speaker.ctrl_port,
                            &cfg.server.bridge_token,
                            window_secs,
                        )
                        .await;
                    self.schedule_followup_timeout(source_ip.to_string(), speaker, cfg)
                        .await;
                } else {
                    if should_end && allow_continuous {
                        let reason = if reply.should_end {
                            "模型主动结束对话"
                        } else if reached_turn_cap {
                            "达到连续追问轮数上限"
                        } else {
                            "识别到结束或未听清，自动结束追问"
                        };
                        info!(speaker = %speaker.id, reason, "ending continuous dialog");
                        self.events.push(&speaker.id, "END_DIALOG", reason).await;
                        self.llm.reset_session(&speaker.id).await;
                    }
                    self.reset_followup_state(source_ip).await;
                    self.cleanup_leds(&cfg, &speaker).await;
                    self.music.restore_after_interruption(&cfg, &speaker).await;
                }
            }
            Err(err) => {
                warn!(speaker = %speaker.id, "LLM error: {err:#}");
                self.events.push(&speaker.id, "ERROR", format!("LLM 错误: {err}")).await;
                self.reset_followup_state(source_ip).await;
                self.show_led(&cfg, &speaker, cfg.led.speaking).await;
                self.speak_and_wait(&cfg, &speaker, "抱歉，大模型服务暂时遇到问题，请稍后重试")
                    .await;
                self.cleanup_leds(&cfg, &speaker).await;
                self.music.restore_after_interruption(&cfg, &speaker).await;
            }
        }
        Ok(())
    }

    async fn schedule_followup_timeout(
        self: &Arc<Self>,
        source_ip: String,
        speaker: SpeakerConfig,
        cfg: AppConfig,
    ) {
        let router = self.clone();
        let ip_for_task = source_ip.clone();
        let timeout_secs = cfg.dialog.followup_timeout_secs.max(4);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(timeout_secs)).await;
            info!(speaker = %speaker.id, "continuous dialog idle timeout; restoring state");
            router.reset_followup_state(&ip_for_task).await;
            let _ = router
                .speaker_client
                .finish_dialog(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token)
                .await;
            router.cleanup_leds(&cfg, &speaker).await;
            router.music.restore_after_interruption(&cfg, &speaker).await;
            router.llm.reset_session(&speaker.id).await;
            router
                .events
                .push(&speaker.id, "END_DIALOG", "追问超时，自动结束对话")
                .await;
        });
        let mut timers = self.followup_timers.lock().await;
        if let Some(old) = timers.insert(source_ip, handle) {
            if !old.is_finished() {
                old.abort();
            }
        }
    }

    /// Returns `Some((reply, started_music, should_end_session))` when a fast-path rule matches.
    async fn try_fast_path(
        &self,
        cfg: &AppConfig,
        speaker: &SpeakerConfig,
        text: &str,
    ) -> Option<(String, bool, bool)> {
        let rule = match_fast_path(&cfg.fast_paths, text)?;
        info!(speaker = %speaker.id, text, action = ?rule.action, "matched fast-path rule");
        let tok = &cfg.server.bridge_token;

        let mut started_music = false;
        let mut end_session = true;

        let res: anyhow::Result<String> = match &rule.action {
            FastPathAction::Ir { device, command } => {
                send_ir_command(cfg, &self.speaker_client, Some(&speaker.id), device, command).await
            }
            FastPathAction::Media { op } => match op.as_str() {
                "pause" => self.music.pause(cfg, speaker).await.map(|_| String::new()),
                "play" => {
                    started_music = true;
                    self.music.resume(cfg, speaker).await.map(|_| String::new())
                }
                "stop" => self.music.stop(cfg, speaker).await.map(|_| String::new()),
                _ => self
                    .speaker_client
                    .media(&speaker.ip, speaker.ctrl_port, tok, op)
                    .await
                    .map(|_| String::new()),
            },
            FastPathAction::Volume { value } => {
                end_session = false;
                self.speaker_client
                    .volume(&speaker.ip, speaker.ctrl_port, tok, *value)
                    .await
                    .map(|_| format!("音量已设为 {value}"))
            }
            FastPathAction::Mode { mode } => {
                let norm = normalize_mode(mode).unwrap_or(mode.as_str());
                self.speaker_client
                    .mode(&speaker.ip, speaker.ctrl_port, tok, norm)
                    .await
                    .map(|_| String::new())
            }
            FastPathAction::MusicNext => {
                started_music = true;
                self.music.play_next(cfg, speaker).await
            }
            FastPathAction::MusicPrev => {
                started_music = true;
                self.music.play_previous(cfg, speaker).await
            }
            FastPathAction::MusicRandom => {
                started_music = true;
                self.music.play_random(cfg, speaker, 15).await
            }
        };

        match res {
            Ok(auto_msg) => {
                let reply = if !rule.reply.is_empty() {
                    rule.reply.clone()
                } else {
                    auto_msg
                };
                Some((reply, started_music, end_session))
            }
            Err(err) => {
                warn!(speaker = %speaker.id, "fast-path failed: {err:#}");
                Some((format!("执行失败：{}", err), false, true))
            }
        }
    }

    async fn speak_and_wait(&self, cfg: &AppConfig, speaker: &SpeakerConfig, text: &str) {
        let tok = &cfg.server.bridge_token;
        let res = if cfg.dialog.sync_tts {
            self.speaker_client
                .tts_sync(&speaker.ip, speaker.ctrl_port, tok, text)
                .await
        } else {
            self.speaker_client
                .tts(&speaker.ip, speaker.ctrl_port, tok, text)
                .await
        };
        if let Err(err) = res {
            warn!(speaker = %speaker.id, "TTS command failed: {err:#}");
        }
    }

    async fn show_led(&self, cfg: &AppConfig, speaker: &SpeakerConfig, id: u8) {
        if !cfg.led.enabled || id == 0 {
            return;
        }
        let _ = self
            .speaker_client
            .led(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, id)
            .await;
    }

    async fn shut_led(&self, cfg: &AppConfig, speaker: &SpeakerConfig, id: u8) {
        if !cfg.led.enabled || id == 0 {
            return;
        }
        let _ = self
            .speaker_client
            .shut_led(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, id)
            .await;
    }

    async fn cleanup_leds(&self, cfg: &AppConfig, speaker: &SpeakerConfig) {
        if !cfg.led.enabled {
            return;
        }
        for id in [
            cfg.led.speaking,
            cfg.led.thinking,
            cfg.led.user_speaking,
            cfg.led.listening,
        ] {
            if id > 0 {
                let _ = self
                    .speaker_client
                    .shut_led(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, id)
                    .await;
            }
        }
    }
}

fn resolve_speaker(cfg: &AppConfig, source_ip: &str) -> SpeakerConfig {
    cfg.find_speaker_by_ip(source_ip)
        .cloned()
        .unwrap_or_else(|| SpeakerConfig {
            id: source_ip.replace('.', "_"),
            name: format!("音箱({source_ip})"),
            ip: source_ip.to_string(),
            ..Default::default()
        })
}

pub fn strip_hijack_prefix(text: &str, prefixes: &[String]) -> String {
    let trimmed = text.trim();
    let mut sorted: Vec<&str> = prefixes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    sorted.sort_by(|a, b| b.len().cmp(&a.len()));

    for p in sorted {
        if let Some(rest) = trimmed.strip_prefix(p) {
            let cleaned = rest
                .trim_start_matches([' ', '\t', '：', ':', '，', ',', '、'])
                .trim();
            if !cleaned.is_empty() {
                return cleaned.to_string();
            }
        }
    }
    trimmed.to_string()
}

fn clean_utterance_for_intent(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '。' | '！' | '？' | '，' | '、' | '.' | '!' | '?' | ',' | '~' | '～'))
        .collect()
}

pub fn is_followup_noise(text: &str) -> bool {
    let clean = clean_utterance_for_intent(text);
    if clean.is_empty() {
        return true;
    }
    matches!(
        clean.as_str(),
        "嗯" | "啊" | "哦" | "呃" | "诶" | "唉" | "哎" | "喂" | "呵" | "哈" | "唔" | "噢"
            | "哼" | "咦" | "哟" | "呀" | "嘛" | "呐" | "呢" | "吧" | "额" | "嗯嗯" | "啊啊"
            | "哦哦" | "哈哈" | "呵呵"
    )
}

pub fn is_local_exit_command(text: &str, from_followup: bool) -> bool {
    let clean = clean_utterance_for_intent(text);
    if clean.is_empty() {
        return false;
    }
    let char_len = clean.chars().count();

    if matches!(
        clean.as_str(),
        "闭嘴"
            | "闭嘴吧"
            | "别说了"
            | "不要说了"
            | "别讲了"
            | "不用了"
            | "不需要了"
            | "退下"
            | "退下吧"
            | "下去吧"
            | "再见"
            | "拜拜"
            | "拜"
            | "先这样"
            | "先这样吧"
            | "就这样"
            | "就这样吧"
            | "算了"
            | "算了吧"
            | "没事"
            | "没事了"
            | "没啥事"
            | "没什么"
            | "没什么了"
            | "停止对话"
            | "结束对话"
            | "安静"
            | "安静点"
            | "不聊了"
            | "不想聊了"
            | "没了"
            | "没有了"
            | "滚"
            | "滚吧"
            | "谢谢不用了"
            | "好的谢谢"
            | "不用谢"
    ) {
        return true;
    }

    if from_followup {
        if matches!(
            clean.as_str(),
            "好的" | "好吧" | "好了" | "行了" | "行吧" | "可以了" | "知道了" | "明白" | "明白了"
                | "谢谢" | "谢谢了" | "多谢" | "嗯好的" | "哦好的" | "好" | "行" | "结束"
                | "好了谢谢" | "行了谢谢" | "知道了谢谢" | "明白了谢谢"
        ) {
            return true;
        }
        if char_len <= 6
            && (clean.ends_with("谢谢") || clean.ends_with("谢谢你") || clean.ends_with("多谢"))
        {
            return true;
        }
    }

    if char_len <= 12 {
        for kw in [
            "闭嘴",
            "别说了",
            "不要说了",
            "不用你",
            "不需要你",
            "不用了",
            "别打扰",
            "不聊了",
            "退下",
            "结束对话",
            "停止对话",
            "没事了",
            "先这样",
            "再见",
            "拜拜",
        ] {
            if clean.contains(kw) {
                return true;
            }
        }
    }
    false
}

pub fn should_end_after_llm(user_text: &str, reply_text: &str, from_followup: bool) -> bool {
    if is_local_exit_command(user_text, from_followup) {
        return true;
    }
    let trimmed_reply = reply_text.trim();
    let reply_chars = trimmed_reply.chars().count();
    let ends_with_question = trimmed_reply.ends_with('？') || trimmed_reply.ends_with('?');

    if reply_chars <= 28 && !ends_with_question {
        for kw in [
            "不打扰",
            "不说了",
            "再见",
            "拜拜",
            "先退下",
            "退下了",
            "随时叫我",
            "随时喊我",
            "有需要再叫我",
            "结束对话",
            "先安静",
        ] {
            if trimmed_reply.contains(kw) {
                return true;
            }
        }
    }

    if from_followup {
        for kw in [
            "没太听明白",
            "没听明白",
            "没太听清",
            "没听清",
            "没太听懂",
            "没听懂",
            "不太明白您说",
            "不太理解您说",
            "没理解您",
        ] {
            if trimmed_reply.contains(kw) {
                return true;
            }
        }
    }

    false
}

pub fn match_fast_path<'a>(
    rules: &'a [crate::config::FastPathRule],
    text: &str,
) -> Option<&'a crate::config::FastPathRule> {
    let clean = text
        .trim()
        .trim_end_matches(['。', '！', '？', '.', '!', '?']);
    rules
        .iter()
        .find(|r| r.keywords.iter().any(|k| !k.is_empty() && clean.contains(k.as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FastPathRule;

    #[test]
    fn fast_path_matches_kitchen_light() {
        let rules = vec![
            FastPathRule {
                keywords: vec!["关闭厨房灯".into(), "关厨房灯".into()],
                action: FastPathAction::Ir {
                    device: "厨房灯".into(),
                    command: "关".into(),
                },
                reply: "好的，已关闭厨房灯".into(),
            },
            FastPathRule {
                keywords: vec!["切换音频模式".into()],
                action: FastPathAction::Mode {
                    mode: "llm_audio".into(),
                },
                reply: "已切换到纯音频隔离模式".into(),
            },
        ];
        let matched = match_fast_path(&rules, "帮我关闭厨房灯。").expect("match");
        assert_eq!(matched.reply, "好的，已关闭厨房灯");
        assert!(match_fast_path(&rules, "请切换音频模式").is_some());
        assert!(match_fast_path(&rules, "今天天气怎么样").is_none());
    }

    #[test]
    fn strips_native_hijack_prefix_safely() {
        let prefixes = vec!["帮我问".into(), "帮我问一下".into(), "请问".into()];
        assert_eq!(
            strip_hijack_prefix("帮我问一下，明天北京天气", &prefixes),
            "明天北京天气"
        );
        assert_eq!(
            strip_hijack_prefix("帮我问明天杭州天气", &prefixes),
            "明天杭州天气"
        );
        // Never strips down to empty text
        assert_eq!(strip_hijack_prefix("请问", &prefixes), "请问");
    }

    #[test]
    fn exit_intent_and_followup_anti_loop_guards_work() {
        assert!(is_local_exit_command("闭嘴", true));
        assert!(is_local_exit_command("闭嘴。", false));
        assert!(is_local_exit_command("放个小爱也不用你", true));
        assert!(is_local_exit_command("好了，谢谢。", true));
        assert!(is_local_exit_command("知道了", true));
        assert!(!is_local_exit_command("知道了", false));
        assert!(!is_local_exit_command("关闭北卧室灯", true));
        assert!(!is_local_exit_command("明天北京天气怎么样", false));

        assert!(is_followup_noise("嗯。"));
        assert!(is_followup_noise("啊"));
        assert!(!is_followup_noise("明天天气"));

        assert!(should_end_after_llm(
            "不用管我",
            "好，那我不打扰你了。",
            true
        ));
        assert!(should_end_after_llm(
            "背景",
            "您说的“背景”我没太听明白，是想了解后两天的天气吗？",
            true
        ));
        assert!(!should_end_after_llm(
            "今天天气怎么样",
            "今天晴，最高零度，需要查明天的吗？",
            false
        ));
    }
}
