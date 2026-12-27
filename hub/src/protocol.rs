use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tokio::time::timeout;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeEventTag {
    Wake,
    Announce,
    AsrPartial,
    AsrFinal,
    NativeHijack,
    NativeAsr,
    LlmBypass,
    ModeChanged,
    Prepare,
    Audio,
    End,
    Cancel,
    Other(String),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct BridgeEvent {
    pub source_ip: String,
    pub tag: BridgeEventTag,
    pub dialog_id: String,
    pub seq: u32,
    pub codec: String,
    pub payload: Vec<u8>,
}

impl BridgeEvent {
    pub fn payload_text(&self) -> String {
        String::from_utf8_lossy(&self.payload).trim().to_string()
    }
}

pub fn parse_bridge_packet(pkt: &[u8], source_ip: String) -> Option<BridgeEvent> {
    let nl = pkt.iter().position(|&b| b == b'\n')?;
    let header = std::str::from_utf8(&pkt[..nl]).ok()?;
    let payload = pkt[nl + 1..].to_vec();
    let parts: Vec<&str> = header.split_whitespace().collect();

    let (tag_str, dialog_id, seq_str, codec) = match parts.as_slice() {
        ["XIAOAI2", tag, did, seq, codec, ..] => (*tag, (*did).to_string(), *seq, (*codec).to_string()),
        ["XIAOAI1", tag, seq, codec, ..] => (*tag, format!("seq-{seq}"), *seq, (*codec).to_string()),
        _ => return None,
    };

    let tag = match tag_str {
        "WAKE" => BridgeEventTag::Wake,
        "ANNOUNCE" => BridgeEventTag::Announce,
        "ASR_PARTIAL" => BridgeEventTag::AsrPartial,
        "ASR_FINAL" => BridgeEventTag::AsrFinal,
        "NATIVE_HIJACK" => BridgeEventTag::NativeHijack,
        "NATIVE_ASR" => BridgeEventTag::NativeAsr,
        "LLM_BYPASS" => BridgeEventTag::LlmBypass,
        "MODE_CHANGED" => BridgeEventTag::ModeChanged,
        "PREPARE" => BridgeEventTag::Prepare,
        "AUDIO" => BridgeEventTag::Audio,
        "END" => BridgeEventTag::End,
        "CANCEL" => BridgeEventTag::Cancel,
        other => BridgeEventTag::Other(other.to_string()),
    };

    Some(BridgeEvent {
        source_ip,
        tag,
        dialog_id,
        seq: seq_str.parse().unwrap_or(0),
        codec,
        payload,
    })
}

pub struct DialogDedup {
    ttl: Duration,
    seen: Mutex<(HashMap<String, Instant>, VecDeque<String>)>,
}

impl DialogDedup {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            seen: Mutex::new((HashMap::new(), VecDeque::new())),
        }
    }

    pub async fn check_and_record(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.seen.lock().await;
        let (map, order) = &mut *guard;

        while let Some(front) = order.front() {
            if let Some(&ts) = map.get(front) {
                if now.duration_since(ts) > self.ttl {
                    let old = order.pop_front().unwrap();
                    map.remove(&old);
                    continue;
                }
            }
            break;
        }

        if let Some(&ts) = map.get(key) {
            if now.duration_since(ts) <= self.ttl {
                return false;
            }
        }
        map.insert(key.to_string(), now);
        order.push_back(key.to_string());
        true
    }
}

#[derive(Clone, Default)]
pub struct SpeakerClient;

impl SpeakerClient {
    pub fn new() -> Self {
        Self
    }

    pub async fn send_cmd_with_timeout(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        cmd: &str,
        wait: Duration,
        retries: usize,
    ) -> anyhow::Result<String> {
        let target: SocketAddr = format!("{ip}:{port}")
            .parse()
            .with_context(|| format!("invalid speaker address {ip}:{port}"))?;

        let line = if token.is_empty() {
            format!("{cmd}\n")
        } else {
            format!("TOK={token} {cmd}\n")
        };

        let mut last_err = None;
        for _ in 0..retries.max(1) {
            let sock = UdpSocket::bind("0.0.0.0:0").await?;
            sock.send_to(line.as_bytes(), target).await?;
            let mut buf = [0u8; 4096];
            match timeout(wait, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, _))) => {
                    let reply = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                    if reply.starts_with("ERR") {
                        bail!("speaker {ip} rejected `{cmd}`: {reply}");
                    }
                    return Ok(reply);
                }
                Ok(Err(e)) => last_err = Some(anyhow::Error::from(e)),
                Err(_) => last_err = Some(anyhow::anyhow!("timeout talking to speaker {ip}:{port}")),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to contact speaker {ip}:{port}")))
    }

    pub async fn send_cmd(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        cmd: &str,
    ) -> anyhow::Result<String> {
        self.send_cmd_with_timeout(ip, port, token, cmd, Duration::from_millis(1200), 2)
            .await
    }

    pub async fn tts(&self, ip: &str, port: u16, token: &str, text: &str) -> anyhow::Result<String> {
        let clean = text.replace(['\r', '\n'], " ");
        self.send_cmd(ip, port, token, &format!("TTS {clean}")).await
    }

    pub async fn tts_sync(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        text: &str,
    ) -> anyhow::Result<String> {
        let clean = text.replace(['\r', '\n'], " ");
        self.send_cmd_with_timeout(
            ip,
            port,
            token,
            &format!("TTS_SYNC {clean}"),
            Duration::from_secs(45),
            1,
        )
        .await
    }

    pub async fn play_url(&self, ip: &str, port: u16, token: &str, url: &str) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("PLAY {url}")).await
    }

    pub async fn media(&self, ip: &str, port: u16, token: &str, op: &str) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("MEDIA {op}")).await
    }

    pub async fn volume(&self, ip: &str, port: u16, token: &str, vol: u8) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("VOL {vol}")).await
    }

    pub async fn duck(&self, ip: &str, port: u16, token: &str, pct: u8) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("DUCK {pct}")).await
    }

    pub async fn unduck(&self, ip: &str, port: u16, token: &str) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, "UNDUCK").await
    }

    pub async fn led(&self, ip: &str, port: u16, token: &str, id: u8) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("LED {id}")).await
    }

    pub async fn shut_led(&self, ip: &str, port: u16, token: &str, id: u8) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("SHUT_LED {id}")).await
    }

    pub async fn abort_output(&self, ip: &str, port: u16, token: &str) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, "ABORT").await
    }

    pub async fn ir(&self, ip: &str, port: u16, token: &str, csv: &str) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("IR {csv}")).await
    }

    pub async fn ir_last(&self, ip: &str, port: u16, token: &str) -> anyhow::Result<String> {
        let reply = self.send_cmd(ip, port, token, "IR_LAST").await?;
        reply
            .strip_prefix("OK code=")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("unexpected IR_LAST reply: {reply}"))
    }

    pub async fn ir_learn_capture(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        wait_secs: u64,
    ) -> anyhow::Result<String> {
        let key = format!(
            "hub{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() % 1_000_000)
                .unwrap_or(1)
        );
        self.send_cmd(ip, port, token, &format!("IR_LEARN {key}"))
            .await?;

        let deadline = Instant::now() + Duration::from_secs(wait_secs.clamp(3, 30));
        let mut captured = None;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(450)).await;
            match self
                .send_cmd_with_timeout(
                    ip,
                    port,
                    token,
                    &format!("IR_READ {key}"),
                    Duration::from_secs(2),
                    1,
                )
                .await
            {
                Ok(reply) => {
                    if let Some(code) = reply.strip_prefix("OK code=") {
                        let clean = code.trim().to_string();
                        if !clean.is_empty() {
                            captured = Some(clean);
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let _ = self
            .send_cmd_with_timeout(
                ip,
                port,
                token,
                &format!("IR_STOP {key}"),
                Duration::from_secs(2),
                1,
            )
            .await;

        captured.ok_or_else(|| anyhow::anyhow!("红外学习超时，未检测到遥控器按键信号"))
    }

    pub async fn mode(&self, ip: &str, port: u16, token: &str, mode: &str) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("MODE {mode}")).await
    }

    pub async fn finish_dialog(&self, ip: &str, port: u16, token: &str) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, "FINISH_DIALOG").await
    }

    pub async fn continue_dialog(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        timeout_secs: u64,
    ) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("CONTINUE_DIALOG {timeout_secs}"))
            .await
    }

    async fn sync_rule_table(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        clear_cmd: &str,
        add_prefix: &str,
        rules: &[String],
    ) -> anyhow::Result<usize> {
        self.send_cmd(ip, port, token, clear_cmd).await?;
        let mut batch = String::new();
        let mut total = 0usize;
        for rule in rules {
            let clean = rule.replace(['\t', '\r', '\n'], "").trim().to_string();
            if clean.is_empty() {
                continue;
            }
            if !batch.is_empty() && batch.len() + 1 + clean.len() > 1000 {
                self.send_cmd(ip, port, token, &format!("{add_prefix} {batch}"))
                    .await?;
                batch.clear();
            }
            if !batch.is_empty() {
                batch.push('\t');
            }
            batch.push_str(&clean);
            total += 1;
        }
        if !batch.is_empty() {
            self.send_cmd(ip, port, token, &format!("{add_prefix} {batch}"))
                .await?;
        }
        Ok(total)
    }

    pub async fn sync_hijack_rules(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        rules: &[String],
    ) -> anyhow::Result<usize> {
        self.sync_rule_table(ip, port, token, "HIJACK_CLEAR", "HIJACK_ADD", rules)
            .await
    }

    pub async fn list_hijack_rules(
        &self,
        ip: &str,
        port: u16,
        token: &str,
    ) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, "HIJACK_LIST").await
    }

    pub async fn test_hijack(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        text: &str,
    ) -> anyhow::Result<bool> {
        let clean = text.replace(['\r', '\n'], " ");
        let reply = self
            .send_cmd(ip, port, token, &format!("HIJACK_TEST {clean}"))
            .await?;
        Ok(reply.contains("match=1"))
    }

    pub async fn sync_bypass_rules(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        rules: &[String],
    ) -> anyhow::Result<usize> {
        self.sync_rule_table(ip, port, token, "BYPASS_CLEAR", "BYPASS_ADD", rules)
            .await
    }

    pub async fn list_bypass_rules(
        &self,
        ip: &str,
        port: u16,
        token: &str,
    ) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, "BYPASS_LIST").await
    }

    pub async fn test_bypass(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        text: &str,
    ) -> anyhow::Result<bool> {
        let clean = text.replace(['\r', '\n'], " ");
        let reply = self
            .send_cmd(ip, port, token, &format!("BYPASS_TEST {clean}"))
            .await?;
        Ok(reply.contains("match=1"))
    }

    pub async fn connect_hub(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        hub_udp_port: u16,
    ) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("CONNECT {hub_udp_port}"))
            .await
    }

    pub async fn disconnect_hub(
        &self,
        ip: &str,
        port: u16,
        token: &str,
    ) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, "DISCONNECT").await
    }

    pub async fn set_ota_hook(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        enabled: bool,
        hub_base_url: &str,
        admin_token: &str,
    ) -> anyhow::Result<bool> {
        let cmd = if enabled {
            let base = hub_base_url.trim().trim_end_matches('/');
            let atok = admin_token.trim();
            if atok.is_empty() {
                format!("OTA_HOOK_ENABLE {base}")
            } else {
                format!("OTA_HOOK_ENABLE {base} {atok}")
            }
        } else {
            "OTA_HOOK_DISABLE".to_string()
        };
        let reply = self
            .send_cmd_with_timeout(ip, port, token, &cmd, Duration::from_secs(10), 1)
            .await?;
        if reply.starts_with("OK") {
            Ok(enabled)
        } else {
            bail!("speaker rejected OTA hook update: {reply}")
        }
    }

    pub async fn register_nas(
        &self,
        ip: &str,
        port: u16,
        token: &str,
        nas_udp_addr: &str,
    ) -> anyhow::Result<String> {
        self.send_cmd(ip, port, token, &format!("NAS {nas_udp_addr}"))
            .await
    }

    /// Queries `mediaplayer.player_get_play_status` via bridge UDP and extracts `status` integer
    /// (`0` = stopped/idle, `1` = playing, `2` = paused).
    pub async fn play_status(&self, ip: &str, port: u16, token: &str) -> anyhow::Result<i64> {
        let reply = self
            .send_cmd_with_timeout(ip, port, token, "PLAY_STATUS", Duration::from_secs(2), 1)
            .await?;
        let json_str = reply.strip_prefix("OK ").unwrap_or(&reply);
        let outer: Value = serde_json::from_str(json_str)?;
        if let Some(info_str) = outer.get("info").and_then(Value::as_str) {
            if let Ok(inner) = serde_json::from_str::<Value>(info_str) {
                if let Some(st) = inner.get("status").and_then(Value::as_i64) {
                    return Ok(st);
                }
            }
        }
        if let Some(st) = outer.get("status").and_then(Value::as_i64) {
            return Ok(st);
        }
        bail!("unexpected PLAY_STATUS reply: {reply}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v2_and_v1_packets() {
        let p2 = b"XIAOAI2 ASR_FINAL dlg123 7 opus32\n\xe6\x89\x93\xe5\xbc\x80\xe5\x8e\xa8\xe6\x88\xbf\xe7\x81\xaf";
        let ev = parse_bridge_packet(p2, "10.0.0.54".into()).expect("v2");
        assert_eq!(ev.tag, BridgeEventTag::AsrFinal);
        assert_eq!(ev.dialog_id, "dlg123");
        assert_eq!(ev.payload_text(), "打开厨房灯");

        let pw = b"XIAOAI2 WAKE - 1 opus32\n";
        let evw = parse_bridge_packet(pw, "10.0.0.54".into()).expect("wake");
        assert_eq!(evw.tag, BridgeEventTag::Wake);

        let pnh = b"XIAOAI2 NATIVE_HIJACK dlg999 8 opus32\n\xe5\xb8\xae\xe6\x88\x91\xe9\x97\xae\xe5\xa4\xa9\xe6\xb0\x94";
        let evnh = parse_bridge_packet(pnh, "10.0.0.54".into()).expect("native_hijack");
        assert_eq!(evnh.tag, BridgeEventTag::NativeHijack);
        assert_eq!(evnh.payload_text(), "帮我问天气");

        let pbp = b"XIAOAI2 LLM_BYPASS dlg888 9 opus32\n\xe5\x80\x92\xe8\xae\xa1\xe6\x97\xb6\xe4\xba\x94\xe5\x88\x86\xe9\x92\x9f";
        let evbp = parse_bridge_packet(pbp, "10.0.0.54".into()).expect("llm_bypass");
        assert_eq!(evbp.tag, BridgeEventTag::LlmBypass);
        assert_eq!(evbp.payload_text(), "倒计时五分钟");
    }

    #[tokio::test]
    async fn dedup_blocks_duplicate_dialog_id() {
        let dedup = DialogDedup::new(Duration::from_secs(10));
        assert!(dedup.check_and_record("10.0.0.54:abc").await);
        assert!(!dedup.check_and_record("10.0.0.54:abc").await);
        assert!(dedup.check_and_record("10.0.0.54:def").await);
    }
}
