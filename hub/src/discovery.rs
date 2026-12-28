use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Local;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::config::{detect_local_ipv4s, now_millis, AppConfig, SharedConfig, SpeakerConfig};
use crate::events::EventLog;
use crate::http_server::sync_single_speaker;
use crate::protocol::SpeakerClient;

pub const SPEAKER_CTRL_PORT: u16 = 19527;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredSpeaker {
    pub key: String,
    pub mac: String,
    pub ip: String,
    pub ctrl_port: u16,
    pub model: String,
    pub rom: String,
    pub name: String,
    pub mode: String,
    pub auth_required: bool,
    pub current_nas: String,
    pub last_seen: String,
    pub last_seen_ms: u64,
}

pub struct DiscoveryManager {
    unadopted: RwLock<HashMap<String, DiscoveredSpeaker>>,
    announced_keys: RwLock<HashSet<String>>,
}

impl DiscoveryManager {
    pub fn new() -> Self {
        Self {
            unadopted: RwLock::new(HashMap::new()),
            announced_keys: RwLock::new(HashSet::new()),
        }
    }

    pub async fn list_unadopted(&self, cfg: &AppConfig) -> Vec<DiscoveredSpeaker> {
        let map = self.unadopted.read().await;
        let mut list: Vec<DiscoveredSpeaker> = map
            .values()
            .filter(|d| !is_bound_in_config(cfg, d))
            .cloned()
            .collect();
        list.sort_by(|a, b| b.last_seen_ms.cmp(&a.last_seen_ms));
        list
    }

    pub async fn remove_unadopted(&self, key_or_mac_or_ip: &str) {
        let needle = key_or_mac_or_ip.trim().to_ascii_lowercase();
        let mut map = self.unadopted.write().await;
        map.retain(|k, v| {
            k.to_ascii_lowercase() != needle
                && v.mac.to_ascii_lowercase() != needle
                && v.ip != key_or_mac_or_ip.trim()
        });
    }

    /// Broadcasts `XIAOAI_DISCOVER` across all local IPv4 subnets + global broadcast + known speaker IPs,
    /// auto-rebinds any MAC-matched existing speakers, and stores unbound devices for Web UI adoption.
    pub async fn scan_lan(
        &self,
        shared_cfg: &SharedConfig,
        config_path: &PathBuf,
        suppress_reload_until_ms: &Arc<AtomicU64>,
        speaker_client: &SpeakerClient,
        events: &Arc<EventLog>,
    ) -> anyhow::Result<Vec<DiscoveredSpeaker>> {
        let sock = UdpSocket::bind("0.0.0.0:0").await?;
        sock.set_broadcast(true)?;

        let nonce = format!("n{}", now_millis() % 1_000_000_000);
        let probe = format!("XIAOAI_DISCOVER {nonce}");

        let cfg_snapshot = shared_cfg.read().await.clone();
        let targets = build_broadcast_targets(&cfg_snapshot);

        for round in 0..2 {
            if round > 0 {
                tokio::time::sleep(Duration::from_millis(140)).await;
            }
            for addr in &targets {
                let _ = sock.send_to(probe.as_bytes(), addr).await;
            }
        }

        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
        let mut buf = [0u8; 2048];
        let mut seen_peers = HashSet::new();

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let rem = deadline - now;
            match tokio::time::timeout(rem, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, peer))) => {
                    let src_ip = peer.ip().to_string();
                    let line = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                    if let Some(body) = line.strip_prefix("OK discover ") {
                        if seen_peers.insert(src_ip.clone()) {
                            if let Some(dev) = parse_device_kv(body, &src_ip, peer.port()) {
                                self.ingest_device(
                                    dev,
                                    shared_cfg,
                                    config_path,
                                    suppress_reload_until_ms,
                                    speaker_client,
                                    events,
                                )
                                .await;
                            }
                        }
                    }
                }
                _ => break,
            }
        }

        let cfg_after = shared_cfg.read().await.clone();
        Ok(self.list_unadopted(&cfg_after).await)
    }

    /// Handles an incoming `XIAOAI2 ANNOUNCE` beacon or `XIAOAI_DISCOVER` reply.
    pub async fn ingest_device(
        &self,
        dev: DiscoveredSpeaker,
        shared_cfg: &SharedConfig,
        config_path: &PathBuf,
        suppress_reload_until_ms: &Arc<AtomicU64>,
        speaker_client: &SpeakerClient,
        events: &Arc<EventLog>,
    ) {
        let mut matched_to_sync: Option<(AppConfig, SpeakerConfig, bool, Option<String>)> = None;

        {
            let mut cfg = shared_cfg.write().await;
            let idx = find_matching_bound_index(&cfg, &dev);
            if let Some(i) = idx {
                let mut changed = false;
                let mut old_ip_changed = None;
                let sp = &mut cfg.speakers[i];

                if !is_unknown_mac(&dev.mac) && !sp.mac.eq_ignore_ascii_case(&dev.mac) {
                    sp.mac = dev.mac.to_ascii_lowercase();
                    changed = true;
                }
                if !dev.model.is_empty() && dev.model != "UNKNOWN" && sp.model != dev.model {
                    sp.model = dev.model.clone();
                    changed = true;
                }
                if !dev.ip.is_empty() && sp.ip != dev.ip {
                    // When Hub runs directly on the speaker itself (bound as 127.0.0.1),
                    // never overwrite loopback with the speaker's DHCP LAN IP on broadcast replies.
                    let keep_loopback = sp.ip == "127.0.0.1" && dev.ip != "127.0.0.1";
                    if !keep_loopback {
                        old_ip_changed = Some(sp.ip.clone());
                        sp.ip = dev.ip.clone();
                        changed = true;
                    }
                }
                if dev.ctrl_port > 0 && sp.ctrl_port != dev.ctrl_port {
                    sp.ctrl_port = dev.ctrl_port;
                    changed = true;
                }

                let sp_clone = sp.clone();
                let cfg_clone = cfg.clone();
                if changed {
                    suppress_reload_until_ms.store(now_millis() + 2000, Ordering::Relaxed);
                    if let Err(err) = cfg_clone.save_atomic(config_path) {
                        warn!(error = %err, "failed to persist auto-updated speaker MAC/IP");
                    }
                }
                let needs_connect = changed
                    || dev.current_nas.is_empty()
                    || dev.current_nas == "unset";
                matched_to_sync = Some((cfg_clone, sp_clone, needs_connect, old_ip_changed));
            }
        }

        if let Some((cfg_clone, sp_clone, needs_connect, old_ip)) = matched_to_sync {
            self.remove_unadopted(&dev.key).await;
            if let Some(prev_ip) = old_ip {
                info!(
                    speaker = %sp_clone.id,
                    mac = %sp_clone.mac,
                    old_ip = %prev_ip,
                    new_ip = %sp_clone.ip,
                    "speaker DHCP IP changed; auto-rebinding by MAC"
                );
                events
                    .push(
                        &sp_clone.id,
                        "SYNC",
                        format!(
                            "按 MAC ({}) 自动识别 IP 变更: {} → {} 并重连",
                            sp_clone.mac, prev_ip, sp_clone.ip
                        ),
                    )
                    .await;
            }
            if needs_connect {
                sync_single_speaker(&cfg_clone, &sp_clone, speaker_client).await;
            }
            return;
        }

        // Unbound new device: record in unadopted registry without auto-connecting.
        // If this device was already discovered on 127.0.0.1 (local speaker when Hub runs on-device),
        // prefer keeping 127.0.0.1 over a duplicate LAN broadcast reply for the same MAC.
        let is_first = self.announced_keys.write().await.insert(dev.key.clone());
        {
            let mut map = self.unadopted.write().await;
            let keep_existing_loopback = map
                .get(&dev.key)
                .map(|cur| cur.ip == "127.0.0.1" && dev.ip != "127.0.0.1")
                .unwrap_or(false);
            if !keep_existing_loopback {
                map.insert(dev.key.clone(), dev.clone());
            }
        }
        if is_first {
            info!(
                ip = %dev.ip,
                mac = %dev.mac,
                model = %dev.model,
                rom = %dev.rom,
                name = %dev.name,
                "discovered unbound speaker on LAN"
            );
            events
                .push(
                    "hub",
                    "DISCOVER",
                    format!(
                        "发现未绑定音箱: {} ({} {}, {}, MAC {})",
                        dev.name, dev.model, dev.rom, dev.ip, dev.mac
                    ),
                )
                .await;
        }
    }

    pub async fn find_unadopted(&self, mac_or_ip: &str) -> Option<DiscoveredSpeaker> {
        let needle = mac_or_ip.trim().to_ascii_lowercase();
        let map = self.unadopted.read().await;
        map.values()
            .find(|d| {
                d.key.to_ascii_lowercase() == needle
                    || d.mac.to_ascii_lowercase() == needle
                    || d.ip == mac_or_ip.trim()
            })
            .cloned()
    }
}

pub fn parse_device_kv(kv_text: &str, src_ip: &str, fallback_port: u16) -> Option<DiscoveredSpeaker> {
    let mut model = "UNKNOWN".to_string();
    let mut rom = String::new();
    let mut mac = "unknown".to_string();
    let mut name = String::new();
    let mut mode = "native".to_string();
    let mut auth_required = false;
    let mut ctrl_port = if fallback_port > 0 {
        fallback_port
    } else {
        SPEAKER_CTRL_PORT
    };
    let mut current_nas = String::new();

    for tok in kv_text.split_whitespace() {
        let Some((k, v)) = tok.split_once('=') else {
            continue;
        };
        match k {
            "model" => model = v.to_ascii_uppercase(),
            "rom" => rom = v.to_string(),
            "mac" => mac = v.to_ascii_lowercase(),
            "name" => name = percent_decode(v),
            "mode" => mode = v.to_string(),
            "auth" => auth_required = v == "1" || v.eq_ignore_ascii_case("true"),
            "ctrl" => {
                if let Ok(p) = v.parse::<u16>() {
                    if p > 0 {
                        ctrl_port = p;
                    }
                }
            }
            "nas" => current_nas = v.to_string(),
            _ => {}
        }
    }

    if src_ip.trim().is_empty() {
        return None;
    }
    if name.is_empty() {
        name = match model.as_str() {
            "LX06" => "小爱音箱Pro".to_string(),
            "OH2P" => "Xiaomi智能音箱Pro".to_string(),
            _ => format!("小爱音箱({src_ip})"),
        };
    }
    let key = if !is_unknown_mac(&mac) {
        mac.clone()
    } else {
        src_ip.to_string()
    };

    Some(DiscoveredSpeaker {
        key,
        mac,
        ip: src_ip.to_string(),
        ctrl_port,
        model,
        rom,
        name,
        mode,
        auth_required,
        current_nas,
        last_seen: Local::now().format("%H:%M:%S").to_string(),
        last_seen_ms: now_millis(),
    })
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn is_unknown_mac(mac: &str) -> bool {
    let m = mac.trim();
    m.is_empty() || m.eq_ignore_ascii_case("unknown") || m == "00:00:00:00:00:00"
}

fn find_matching_bound_index(cfg: &AppConfig, dev: &DiscoveredSpeaker) -> Option<usize> {
    if !is_unknown_mac(&dev.mac) {
        if let Some(i) = cfg
            .speakers
            .iter()
            .position(|s| !s.mac.trim().is_empty() && s.mac.eq_ignore_ascii_case(&dev.mac))
        {
            return Some(i);
        }
    }
    // Seamless upgrade for pre-existing IP-only speaker entries without MAC yet.
    cfg.speakers
        .iter()
        .position(|s| s.mac.trim().is_empty() && !s.ip.trim().is_empty() && s.ip == dev.ip)
}

fn is_bound_in_config(cfg: &AppConfig, dev: &DiscoveredSpeaker) -> bool {
    find_matching_bound_index(cfg, dev).is_some()
}

fn build_broadcast_targets(cfg: &AppConfig) -> Vec<SocketAddr> {
    let mut set = HashSet::new();
    // Always probe localhost so when xiaoai-hub runs directly on a speaker, it reliably discovers itself.
    set.insert(SocketAddr::V4(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        SPEAKER_CTRL_PORT,
    )));
    set.insert(SocketAddr::V4(SocketAddrV4::new(
        Ipv4Addr::BROADCAST,
        SPEAKER_CTRL_PORT,
    )));

    for ip in detect_local_ipv4s() {
        let oct = ip.octets();
        set.insert(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(oct[0], oct[1], oct[2], 255),
            SPEAKER_CTRL_PORT,
        )));
    }

    for sp in &cfg.speakers {
        if let Ok(ip) = sp.ip.trim().parse::<Ipv4Addr>() {
            let port = if sp.ctrl_port > 0 {
                sp.ctrl_port
            } else {
                SPEAKER_CTRL_PORT
            };
            set.insert(SocketAddr::V4(SocketAddrV4::new(ip, port)));
            let oct = ip.octets();
            set.insert(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::new(oct[0], oct[1], oct[2], 255),
                port,
            )));
        }
    }

    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_discover_reply_and_decodes_name() {
        let body = "proto=1 model=OH2P rom=1.62.41 mac=AA:BB:CC:DD:EE:FF name=Xiaomi%20智能音箱%20Pro mode=native auth=0 ctrl=19527 nas=unset nonce=n123";
        let d = parse_device_kv(body, "10.0.0.66", 19527).expect("parsed");
        assert_eq!(d.model, "OH2P");
        assert_eq!(d.rom, "1.62.41");
        assert_eq!(d.mac, "aa:bb:cc:dd:ee:ff");
        assert_eq!(d.name, "Xiaomi 智能音箱 Pro");
        assert_eq!(d.ip, "10.0.0.66");
        assert!(!d.auth_required);
    }

    #[test]
    fn broadcast_targets_include_localhost_for_on_speaker_self_host() {
        let cfg: AppConfig = serde_yaml::from_str("{}").expect("default yaml");
        let targets = build_broadcast_targets(&cfg);
        assert!(targets.contains(&SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            SPEAKER_CTRL_PORT,
        ))));
        assert_eq!(
            cfg.effective_http_base_url(Some("127.0.0.1")),
            "http://127.0.0.1:8080"
        );
    }
}
