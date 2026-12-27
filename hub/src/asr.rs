use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use reqwest::multipart::{Form, Part};
use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};
use url::Url;

use crate::config::{AsrConfig, AsrProvider};

const INPUT_SAMPLE_RATE: u32 = 16_000;
const BYTES_PER_SAMPLE: usize = 2;
const BYTES_PER_MS: usize = (INPUT_SAMPLE_RATE as usize * BYTES_PER_SAMPLE) / 1000; // 32 bytes/ms

pub enum AudioPushOutcome {
    Continue,
    /// Speech onset detected (caller can switch speaker LED to `user_speaking`).
    SpeechStarted,
    /// Local VAD or timeout closed the utterance; caller should finish capture and transcribe.
    ReadyToTranscribe { dialog_id: String, pcm: Vec<u8> },
    /// Realtime WS streaming session already committed/completed and returned text directly.
    RealtimeTranscript { dialog_id: String, text: String },
}

enum RealtimeCmd {
    Append(Vec<u8>),
    Clear,
    Commit,
    Close,
}

#[derive(Debug)]
enum RealtimeEvent {
    SpeechStarted,
    SpeechStopped,
    Transcript(String),
    Error(String),
}

struct RealtimeHandle {
    tx: mpsc::Sender<RealtimeCmd>,
    rx: mpsc::UnboundedReceiver<RealtimeEvent>,
    server_vad: bool,
    target_sample_rate: u32,
}

struct AudioSession {
    dialog_id: String,
    pre_roll: VecDeque<Vec<u8>>,
    pre_roll_max_frames: usize,
    pcm: Vec<u8>,
    noise_samples: Vec<f32>,
    speech_started: bool,
    speech_ms: u64,
    silence_ms: u64,
    started_at: Instant,
    finalized: bool,
    realtime: Option<RealtimeHandle>,
}

pub struct AudioPipeline {
    http: Client,
    sessions: Mutex<HashMap<String, AudioSession>>,
}

impl AudioPipeline {
    pub fn new(http: Client) -> Self {
        Self {
            http,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub async fn on_prepare(&self, speaker_ip: &str, dialog_id: &str, cfg: &AsrConfig) {
        let realtime = if cfg.enabled && cfg.provider == AsrProvider::OpenaiRealtime {
            let max_attempts = cfg.retries.min(3) + 1;
            let mut connected = None;
            for attempt in 1..=max_attempts {
                match connect_realtime_ws(cfg).await {
                    Ok(h) => {
                        info!(ip = speaker_ip, server_vad = h.server_vad, attempt, "[ASR_RT] websocket connected");
                        connected = Some(h);
                        break;
                    }
                    Err(err) => {
                        if attempt < max_attempts {
                            warn!(ip = speaker_ip, attempt, "[ASR_RT] connect failed, retrying: {err:#}");
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        } else {
                            warn!(ip = speaker_ip, "[ASR_RT] failed to connect realtime ws, falling back to HTTP: {err:#}");
                        }
                    }
                }
            }
            connected
        } else {
            None
        };

        let pre_roll_max_frames = ((cfg.pre_roll_ms.max(60) + 59) / 60) as usize;
        let mut map = self.sessions.lock().await;
        if let Some(old) = map.remove(speaker_ip) {
            if let Some(rt) = old.realtime {
                let _ = rt.tx.try_send(RealtimeCmd::Close);
            }
        }
        map.insert(
            speaker_ip.to_string(),
            AudioSession {
                dialog_id: dialog_id.to_string(),
                pre_roll: VecDeque::with_capacity(pre_roll_max_frames + 1),
                pre_roll_max_frames: pre_roll_max_frames.max(1),
                pcm: Vec::with_capacity(INPUT_SAMPLE_RATE as usize * 2 * 4),
                noise_samples: Vec::new(),
                speech_started: false,
                speech_ms: 0,
                silence_ms: 0,
                started_at: Instant::now(),
                finalized: false,
                realtime,
            },
        );
        info!(ip = speaker_ip, dialog = dialog_id, "[AUDIO_PREPARE] capture session ready");
    }

    pub async fn on_audio_chunk(
        &self,
        speaker_ip: &str,
        dialog_id: &str,
        raw_chunk: &[u8],
        cfg: &AsrConfig,
    ) -> AudioPushOutcome {
        if raw_chunk.is_empty() {
            return AudioPushOutcome::Continue;
        }
        let mut chunk = raw_chunk.to_vec();
        apply_gain(&mut chunk, cfg.mic_gain);

        let mut map = self.sessions.lock().await;
        let pre_roll_max_frames = ((cfg.pre_roll_ms.max(60) + 59) / 60).max(1) as usize;
        let sess = map.entry(speaker_ip.to_string()).or_insert_with(|| AudioSession {
            dialog_id: dialog_id.to_string(),
            pre_roll: VecDeque::with_capacity(pre_roll_max_frames + 1),
            pre_roll_max_frames,
            pcm: Vec::with_capacity(INPUT_SAMPLE_RATE as usize * 2 * 4),
            noise_samples: Vec::new(),
            speech_started: false,
            speech_ms: 0,
            silence_ms: 0,
            started_at: Instant::now(),
            finalized: false,
            realtime: None,
        });
        if sess.finalized {
            return AudioPushOutcome::Continue;
        }

        // Branch A: OpenAI Realtime WebSocket with server_vad enabled
        if let Some(rt) = sess.realtime.as_mut() {
            if rt.server_vad {
                let resampled = resample_pcm16_mono_linear(&chunk, INPUT_SAMPLE_RATE, rt.target_sample_rate);
                let _ = rt.tx.try_send(RealtimeCmd::Append(resampled));

                while let Ok(ev) = rt.rx.try_recv() {
                    match ev {
                        RealtimeEvent::SpeechStarted => {
                            if !sess.speech_started {
                                sess.speech_started = true;
                                return AudioPushOutcome::SpeechStarted;
                            }
                        }
                        RealtimeEvent::SpeechStopped => {
                            debug!(ip = speaker_ip, "[ASR_RT] server_vad speech_stopped");
                        }
                        RealtimeEvent::Transcript(text) => {
                            sess.finalized = true;
                            let did = sess.dialog_id.clone();
                            let _ = rt.tx.try_send(RealtimeCmd::Close);
                            return AudioPushOutcome::RealtimeTranscript { dialog_id: did, text };
                        }
                        RealtimeEvent::Error(e) => {
                            warn!(ip = speaker_ip, "[ASR_RT] error: {e}");
                        }
                    }
                }
                if sess.started_at.elapsed() >= Duration::from_secs(cfg.max_audio_secs.max(3)) {
                    sess.finalized = true;
                    let did = sess.dialog_id.clone();
                    let _ = rt.tx.try_send(RealtimeCmd::Commit);
                    if let Ok(Some(RealtimeEvent::Transcript(text))) =
                        timeout(Duration::from_secs(cfg.timeout_secs.max(5)), wait_rt_transcript(&mut rt.rx)).await
                    {
                        let _ = rt.tx.try_send(RealtimeCmd::Close);
                        return AudioPushOutcome::RealtimeTranscript { dialog_id: did, text };
                    }
                    let _ = rt.tx.try_send(RealtimeCmd::Close);
                    return AudioPushOutcome::RealtimeTranscript {
                        dialog_id: did,
                        text: String::new(),
                    };
                }
                return AudioPushOutcome::Continue;
            }
        }

        // Branch B: Local adaptive energy VAD with pre-roll buffer (works for HTTP & local-VAD Realtime)
        let frame_ms = (chunk.len() / BYTES_PER_MS).max(1) as u64;
        let rms = pcm16_rms(&chunk);
        let adaptive_threshold = compute_adaptive_threshold(cfg.vad_rms_threshold, &sess.noise_samples);
        let is_voice = rms >= adaptive_threshold;

        if !sess.speech_started {
            if !is_voice {
                if sess.noise_samples.len() < 40 {
                    sess.noise_samples.push(rms);
                }
                sess.pre_roll.push_back(chunk);
                while sess.pre_roll.len() > sess.pre_roll_max_frames {
                    sess.pre_roll.pop_front();
                }
                if sess.started_at.elapsed() >= Duration::from_secs(cfg.max_audio_secs.max(3)) {
                    sess.finalized = true;
                    return AudioPushOutcome::ReadyToTranscribe {
                        dialog_id: sess.dialog_id.clone(),
                        pcm: Vec::new(),
                    };
                }
                return AudioPushOutcome::Continue;
            }

            // Voice onset: flush pre-roll + current chunk into utterance buffer
            sess.speech_started = true;
            sess.speech_ms = frame_ms;
            sess.silence_ms = 0;
            sess.pcm.clear();
            for pre in sess.pre_roll.drain(..) {
                sess.pcm.extend_from_slice(&pre);
            }
            sess.pcm.extend_from_slice(&chunk);
            if let Some(rt) = sess.realtime.as_ref() {
                let resampled =
                    resample_pcm16_mono_linear(&sess.pcm, INPUT_SAMPLE_RATE, rt.target_sample_rate);
                let _ = rt.tx.try_send(RealtimeCmd::Append(resampled));
            }
            debug!(
                ip = speaker_ip,
                rms,
                adaptive_threshold,
                pre_roll_bytes = sess.pcm.len(),
                "[VAD] speech started"
            );
            return AudioPushOutcome::SpeechStarted;
        }

        // Already inside speech
        sess.pcm.extend_from_slice(&chunk);
        if let Some(rt) = sess.realtime.as_ref() {
            let resampled = resample_pcm16_mono_linear(&chunk, INPUT_SAMPLE_RATE, rt.target_sample_rate);
            let _ = rt.tx.try_send(RealtimeCmd::Append(resampled));
        }

        if is_voice {
            sess.speech_ms += frame_ms;
            sess.silence_ms = 0;
        } else {
            sess.silence_ms += frame_ms;
        }

        let hit_vad_end = sess.silence_ms >= cfg.vad_silence_ms;
        let hit_timeout = sess.started_at.elapsed() >= Duration::from_secs(cfg.max_audio_secs.max(3));

        if hit_vad_end && sess.speech_ms < cfg.min_speech_ms && !hit_timeout {
            // Reject brief transient noise (knock/cough) and keep waiting
            debug!(ip = speaker_ip, speech_ms = sess.speech_ms, "[VAD] rejected short noise burst");
            sess.speech_started = false;
            sess.speech_ms = 0;
            sess.silence_ms = 0;
            sess.pcm.clear();
            if let Some(rt) = sess.realtime.as_ref() {
                let _ = rt.tx.try_send(RealtimeCmd::Clear);
            }
            return AudioPushOutcome::Continue;
        }

        if hit_vad_end || hit_timeout {
            sess.finalized = true;
            let did = sess.dialog_id.clone();
            let pcm = std::mem::take(&mut sess.pcm);

            // If connected to Realtime WS without server_vad, commit now and collect transcript
            if let Some(mut rt) = sess.realtime.take() {
                let _ = rt.tx.try_send(RealtimeCmd::Commit);
                let wait_res = timeout(
                    Duration::from_secs(cfg.timeout_secs.max(5)),
                    wait_rt_transcript(&mut rt.rx),
                )
                .await;
                let _ = rt.tx.try_send(RealtimeCmd::Close);
                if let Ok(Some(RealtimeEvent::Transcript(text))) = wait_res {
                    return AudioPushOutcome::RealtimeTranscript { dialog_id: did, text };
                }
            }

            return AudioPushOutcome::ReadyToTranscribe { dialog_id: did, pcm };
        }

        AudioPushOutcome::Continue
    }

    pub async fn on_end(&self, speaker_ip: &str, cfg: &AsrConfig) -> Option<AudioPushOutcome> {
        let mut map = self.sessions.lock().await;
        let mut sess = map.remove(speaker_ip)?;
        if sess.finalized {
            return None;
        }
        sess.finalized = true;
        let did = sess.dialog_id.clone();

        if let Some(mut rt) = sess.realtime.take() {
            let _ = rt.tx.try_send(RealtimeCmd::Commit);
            let res = timeout(
                Duration::from_secs(cfg.timeout_secs.max(5)),
                wait_rt_transcript(&mut rt.rx),
            )
            .await;
            let _ = rt.tx.try_send(RealtimeCmd::Close);
            if let Ok(Some(RealtimeEvent::Transcript(text))) = res {
                return Some(AudioPushOutcome::RealtimeTranscript { dialog_id: did, text });
            }
        }

        if sess.pcm.len() < cfg.min_speech_ms as usize * BYTES_PER_MS {
            return None;
        }
        Some(AudioPushOutcome::ReadyToTranscribe {
            dialog_id: did,
            pcm: sess.pcm,
        })
    }

    pub async fn on_cancel(&self, speaker_ip: &str) {
        if let Some(sess) = self.sessions.lock().await.remove(speaker_ip) {
            if let Some(rt) = sess.realtime {
                let _ = rt.tx.try_send(RealtimeCmd::Close);
            }
        }
    }

    /// HTTP multipart transcription for `open_ai` provider (with configurable retries).
    pub async fn transcribe(&self, cfg: &AsrConfig, pcm: &[u8]) -> anyhow::Result<String> {
        if !cfg.enabled {
            bail!("未启用外部 ASR（请在 config.yaml 配置 asr.enabled: true，或切换到文字模式 MODE llm）");
        }
        if pcm.is_empty() {
            return Ok(String::new());
        }

        let wav = pcm16_to_wav(pcm, INPUT_SAMPLE_RATE, 1);
        let url = format!("{}/audio/transcriptions", normalize_asr_http_base(&cfg.base_url));
        let max_attempts = cfg.retries.min(3) + 1;
        let mut last_err = None;

        for attempt in 1..=max_attempts {
            let file_part = Part::bytes(wav.clone())
                .file_name("speech.wav")
                .mime_str("audio/wav")?;
            let mut form = Form::new()
                .part("file", file_part)
                .text("model", cfg.model.clone());
            if !cfg.language.is_empty() {
                form = form.text("language", cfg.language.clone());
            }
            if !cfg.prompt.is_empty() {
                form = form.text("prompt", cfg.prompt.clone());
            }

            let mut req = self
                .http
                .post(&url)
                .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
                .multipart(form);
            if !cfg.api_key.is_empty() && cfg.api_key != "EMPTY" {
                req = req.bearer_auth(&cfg.api_key);
            }

            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    if status.is_success() {
                        if let Ok(v) = serde_json::from_str::<Value>(&body) {
                            if let Some(t) = v.get("text").and_then(Value::as_str) {
                                return Ok(t.trim().to_string());
                            }
                        }
                        return Ok(body.trim().to_string());
                    }
                    last_err = Some(anyhow!("ASR API error ({status}): {body}"));
                }
                Err(err) => {
                    last_err = Some(anyhow::Error::from(err));
                }
            }

            if attempt < max_attempts {
                warn!(attempt, "[ASR_HTTP] request failed, retrying...");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow!("ASR transcription failed")))
    }
}

async fn wait_rt_transcript(rx: &mut mpsc::UnboundedReceiver<RealtimeEvent>) -> Option<RealtimeEvent> {
    while let Some(ev) = rx.recv().await {
        match ev {
            RealtimeEvent::Transcript(_) | RealtimeEvent::Error(_) => return Some(ev),
            _ => continue,
        }
    }
    None
}

async fn connect_realtime_ws(cfg: &AsrConfig) -> anyhow::Result<RealtimeHandle> {
    let url = realtime_ws_url(&cfg.base_url, &cfg.model)?;
    let mut request = url
        .as_str()
        .into_client_request()
        .with_context(|| format!("invalid Realtime ASR URL: {url}"))?;
    request.headers_mut().insert(
        HeaderName::from_static("openai-beta"),
        HeaderValue::from_static("realtime=v1"),
    );
    if !cfg.api_key.trim().is_empty() && cfg.api_key != "EMPTY" {
        let val = HeaderValue::from_str(&format!("Bearer {}", cfg.api_key))?;
        request.headers_mut().insert(AUTHORIZATION, val);
    }

    let (mut ws, _) = timeout(
        Duration::from_secs(cfg.timeout_secs.max(5)),
        connect_async(request),
    )
    .await
    .context("Realtime ASR websocket connect timeout")??;

    let turn_detection = if cfg.server_vad.enabled {
        json!({
            "type": "server_vad",
            "prefix_padding_ms": cfg.server_vad.prefix_padding_ms,
            "silence_duration_ms": cfg.server_vad.silence_duration_ms,
            "threshold": cfg.server_vad.threshold,
        })
    } else {
        Value::Null
    };

    let mut transcription_cfg = json!({ "model": cfg.model });
    if !cfg.language.trim().is_empty() {
        transcription_cfg["language"] = json!(cfg.language.trim());
    }
    if !cfg.prompt.trim().is_empty() {
        transcription_cfg["prompt"] = json!(cfg.prompt.trim());
    }

    let init_evt = json!({
        "type": "transcription_session.update",
        "session": {
            "input_audio_format": "pcm16",
            "input_audio_transcription": transcription_cfg,
            "turn_detection": turn_detection
        }
    });
    ws.send(Message::Text(init_evt.to_string().into())).await?;

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<RealtimeCmd>(256);
    let (evt_tx, evt_rx) = mpsc::unbounded_channel::<RealtimeEvent>();

    tokio::spawn(async move {
        let mut last_delta = String::new();
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { let _ = ws.close(None).await; break; };
                    let send_res = match cmd {
                        RealtimeCmd::Append(audio) => {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(audio);
                            let msg = json!({"type": "input_audio_buffer.append", "audio": b64});
                            ws.send(Message::Text(msg.to_string().into())).await
                        }
                        RealtimeCmd::Clear => {
                            last_delta.clear();
                            let msg = json!({"type": "input_audio_buffer.clear"});
                            ws.send(Message::Text(msg.to_string().into())).await
                        }
                        RealtimeCmd::Commit => {
                            let msg = json!({"type": "input_audio_buffer.commit"});
                            ws.send(Message::Text(msg.to_string().into())).await
                        }
                        RealtimeCmd::Close => {
                            let _ = ws.close(None).await;
                            break;
                        }
                    };
                    if let Err(e) = send_res {
                        let _ = evt_tx.send(RealtimeEvent::Error(e.to_string()));
                        break;
                    }
                }
                msg = ws.next() => {
                    let Some(msg) = msg else {
                        if !last_delta.trim().is_empty() {
                            let _ = evt_tx.send(RealtimeEvent::Transcript(last_delta.trim().to_string()));
                        }
                        break;
                    };
                    let Ok(Message::Text(txt)) = msg else { continue };
                    let Ok(ev) = serde_json::from_str::<Value>(&txt) else { continue };
                    match ev.get("type").and_then(Value::as_str) {
                        Some("input_audio_buffer.speech_started") => {
                            let _ = evt_tx.send(RealtimeEvent::SpeechStarted);
                        }
                        Some("input_audio_buffer.speech_stopped") => {
                            let _ = evt_tx.send(RealtimeEvent::SpeechStopped);
                        }
                        Some("conversation.item.input_audio_transcription.delta") => {
                            if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                                last_delta.push_str(d);
                            }
                        }
                        Some("conversation.item.input_audio_transcription.completed") => {
                            let text = ev.get("transcript").and_then(Value::as_str).unwrap_or("").trim().to_string();
                            let _ = evt_tx.send(RealtimeEvent::Transcript(text));
                            let _ = ws.close(None).await;
                            break;
                        }
                        Some("error") | Some("conversation.item.input_audio_transcription.failed") => {
                            let _ = evt_tx.send(RealtimeEvent::Error(ev.to_string()));
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    Ok(RealtimeHandle {
        tx: cmd_tx,
        rx: evt_rx,
        server_vad: cfg.server_vad.enabled,
        target_sample_rate: cfg.target_sample_rate.max(8_000),
    })
}

fn normalize_asr_http_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let stripped = trimmed
        .strip_suffix("/audio/transcriptions")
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

fn realtime_ws_url(base_url: &str, _model: &str) -> anyhow::Result<String> {
    let mut url = Url::parse(base_url.trim_end_matches('/'))?;
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => return Err(anyhow!("unsupported Realtime ASR scheme: {other}")),
    };
    url.set_scheme(scheme).map_err(|_| anyhow!("invalid ws scheme"))?;
    let path = url.path().trim_end_matches('/');
    let rt_path = if path.is_empty() || path == "/" {
        "/v1/realtime".to_string()
    } else if path.ends_with("/realtime") {
        path.to_string()
    } else if path.ends_with("/v1") {
        format!("{path}/realtime")
    } else {
        format!("{path}/v1/realtime")
    };
    url.set_path(&rt_path);
    url.query_pairs_mut()
        .clear()
        .append_pair("intent", "transcription");
    Ok(url.to_string())
}

fn compute_adaptive_threshold(base: f32, noise_samples: &[f32]) -> f32 {
    if noise_samples.len() < 4 {
        return base;
    }
    let mut sorted = noise_samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p90 = sorted[((sorted.len() - 1) as f32 * 0.90) as usize];
    base.max(p90 * 2.2)
}

pub fn apply_gain(pcm: &mut [u8], gain: f32) {
    if (gain - 1.0).abs() < f32::EPSILON {
        return;
    }
    for s in pcm.chunks_exact_mut(2) {
        let v = i16::from_le_bytes([s[0], s[1]]) as f32;
        let scaled = (v * gain).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        s.copy_from_slice(&scaled.to_le_bytes());
    }
}

pub fn resample_pcm16_mono_linear(pcm: &[u8], src_rate: u32, dst_rate: u32) -> Vec<u8> {
    if src_rate == dst_rate || pcm.len() < 2 {
        return pcm.to_vec();
    }
    let samples: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    let out_len = ((samples.len() as u64 * dst_rate as u64) + src_rate as u64 - 1) / src_rate as u64;
    let ratio = src_rate as f64 / dst_rate as f64;
    let mut out = Vec::with_capacity(out_len as usize * 2);
    for i in 0..out_len as usize {
        let pos = i as f64 * ratio;
        let idx = (pos.floor() as usize).min(samples.len() - 1);
        let frac = pos - idx as f64;
        let a = samples[idx] as f64;
        let b = samples[(idx + 1).min(samples.len() - 1)] as f64;
        let val = (a + (b - a) * frac)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        out.extend_from_slice(&val.to_le_bytes());
    }
    out
}

pub fn pcm16_rms(bytes: &[u8]) -> f32 {
    let samples = bytes.len() / 2;
    if samples == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0_f64;
    for chunk in bytes.chunks_exact(2) {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f64;
        sum_sq += s * s;
    }
    (sum_sq / samples as f64).sqrt() as f32
}

pub fn pcm16_to_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = sample_rate * channels as u32 * 2;
    let block_align = channels * 2;
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_and_ws_url_work() {
        let pcm = vec![0u8; 3200];
        let wav = pcm16_to_wav(&pcm, 16_000, 1);
        assert_eq!(wav.len(), 44 + 3200);
        let ws = realtime_ws_url("https://api.openai.com/v1", "gpt-4o-mini-transcribe").unwrap();
        assert_eq!(ws, "wss://api.openai.com/v1/realtime?intent=transcription");
        assert_eq!(
            normalize_asr_http_base("https://api.openai.com"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_asr_http_base("https://api.openai.com/v1/audio/transcriptions"),
            "https://api.openai.com/v1"
        );
    }

    #[tokio::test]
    async fn mock_http_whisper_transcription_works() {
        use axum::routing::post;
        use axum::{Json, Router};
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/v1/audio/transcriptions",
            post(|headers: axum::http::HeaderMap, body: axum::body::Bytes| async move {
                assert_eq!(
                    headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer test-asr-key")
                );
                let body_str = String::from_utf8_lossy(&body);
                assert!(body_str.contains("whisper-1"));
                assert!(body_str.contains("RIFF"));
                Json(json!({ "text": "  打开厨房灯  " }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let pipe = AudioPipeline::new(Client::new());
        let cfg = AsrConfig {
            enabled: true,
            provider: AsrProvider::OpenAi,
            base_url: format!("http://{addr}"),
            api_key: "test-asr-key".to_string(),
            model: "whisper-1".to_string(),
            language: "zh".to_string(),
            ..AsrConfig::default()
        };
        let pcm = vec![0u8; 3200];
        let text = pipe.transcribe(&cfg, &pcm).await.unwrap();
        assert_eq!(text, "打开厨房灯");
        srv.abort();
    }

    #[tokio::test]
    async fn mock_realtime_ws_transcription_works() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_hdr_async;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_hdr_async(stream, |req: &Request, resp: Response| {
                assert_eq!(req.uri().path(), "/v1/realtime");
                assert_eq!(req.uri().query(), Some("intent=transcription"));
                assert_eq!(
                    req.headers()
                        .get("openai-beta")
                        .and_then(|v| v.to_str().ok()),
                    Some("realtime=v1")
                );
                Ok(resp)
            })
            .await
            .unwrap();

            let mut saw_session_update = false;
            let mut saw_append = false;
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                match v.get("type").and_then(Value::as_str) {
                    Some("transcription_session.update") => {
                        assert_eq!(
                            v.pointer("/session/input_audio_format")
                                .and_then(Value::as_str),
                            Some("pcm16")
                        );
                        assert_eq!(
                            v.pointer("/session/input_audio_transcription/model")
                                .and_then(Value::as_str),
                            Some("gpt-4o-mini-transcribe")
                        );
                        saw_session_update = true;
                    }
                    Some("input_audio_buffer.append") => {
                        saw_append = true;
                    }
                    Some("input_audio_buffer.commit") => {
                        assert!(saw_session_update && saw_append);
                        let done = json!({
                            "type": "conversation.item.input_audio_transcription.completed",
                            "transcript": "明天杭州天气怎么样"
                        });
                        ws.send(Message::Text(done.to_string().into())).await.unwrap();
                        break;
                    }
                    _ => {}
                }
            }
        });

        let pipe = AudioPipeline::new(Client::new());
        let mut cfg = AsrConfig {
            enabled: true,
            provider: AsrProvider::OpenaiRealtime,
            base_url: format!("http://{addr}"),
            api_key: "test-rt-key".to_string(),
            model: "gpt-4o-mini-transcribe".to_string(),
            vad_rms_threshold: 300.0,
            vad_silence_ms: 120,
            min_speech_ms: 120,
            ..AsrConfig::default()
        };
        cfg.server_vad.enabled = false;
        pipe.on_prepare("10.0.0.54", "d-rt", &cfg).await;
        let loud: Vec<u8> = std::iter::repeat(1500i16.to_le_bytes())
            .take(960)
            .flatten()
            .collect();
        let quiet = vec![0u8; 1920];
        assert!(matches!(
            pipe.on_audio_chunk("10.0.0.54", "d-rt", &loud, &cfg).await,
            AudioPushOutcome::SpeechStarted
        ));
        assert!(matches!(
            pipe.on_audio_chunk("10.0.0.54", "d-rt", &loud, &cfg).await,
            AudioPushOutcome::Continue
        ));
        assert!(matches!(
            pipe.on_audio_chunk("10.0.0.54", "d-rt", &quiet, &cfg).await,
            AudioPushOutcome::Continue
        ));
        match pipe.on_audio_chunk("10.0.0.54", "d-rt", &quiet, &cfg).await {
            AudioPushOutcome::RealtimeTranscript { text, .. } => {
                assert_eq!(text, "明天杭州天气怎么样");
            }
            _ => panic!("expected RealtimeTranscript"),
        }
        let _ = srv.await;
    }

    #[tokio::test]
    async fn pre_roll_vad_captures_prefix_and_rejects_short_bursts() {
        let pipe = AudioPipeline::new(Client::new());
        let cfg = AsrConfig {
            vad_rms_threshold: 300.0,
            pre_roll_ms: 180,
            vad_silence_ms: 120,
            min_speech_ms: 180,
            ..AsrConfig::default()
        };
        pipe.on_prepare("10.0.0.54", "d1", &cfg).await;

        let quiet = vec![0u8; 1920]; // 60ms
        let loud: Vec<u8> = std::iter::repeat(1500i16.to_le_bytes())
            .take(960)
            .flatten()
            .collect();

        // Feed 2 quiet pre-roll frames
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &quiet, &cfg).await, AudioPushOutcome::Continue));
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &quiet, &cfg).await, AudioPushOutcome::Continue));

        // 1 loud frame -> SpeechStarted; followed by 2 quiet frames -> rejected as < min_speech_ms (60 < 180)
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &loud, &cfg).await, AudioPushOutcome::SpeechStarted));
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &quiet, &cfg).await, AudioPushOutcome::Continue));
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &quiet, &cfg).await, AudioPushOutcome::Continue));

        // Real utterance: 3 loud frames (180ms) + 2 quiet frames (120ms) -> ReadyToTranscribe
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &loud, &cfg).await, AudioPushOutcome::SpeechStarted));
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &loud, &cfg).await, AudioPushOutcome::Continue));
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &loud, &cfg).await, AudioPushOutcome::Continue));
        assert!(matches!(pipe.on_audio_chunk("10.0.0.54", "d1", &quiet, &cfg).await, AudioPushOutcome::Continue));
        match pipe.on_audio_chunk("10.0.0.54", "d1", &quiet, &cfg).await {
            AudioPushOutcome::ReadyToTranscribe { pcm, .. } => assert!(pcm.len() >= 5 * 1920),
            _ => panic!("expected ReadyToTranscribe"),
        }
    }
}
