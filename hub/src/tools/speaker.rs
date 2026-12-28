use std::path::Path;

use chrono::{Datelike, FixedOffset};
use serde_json::json;

use crate::config::{AppConfig, SpeakerConfig};
use crate::protocol::SpeakerClient;

pub fn current_local_time(tz_name: &str) -> String {
    let now_utc = chrono::Utc::now();
    let (label, offset_secs) = resolve_tz_offset(tz_name, now_utc.timestamp());
    let offset = FixedOffset::east_opt(offset_secs)
        .unwrap_or_else(|| FixedOffset::east_opt(8 * 3600).unwrap());
    let now = now_utc.with_timezone(&offset);
    json!({
        "timezone": label,
        "date": now.format("%Y-%m-%d").to_string(),
        "time": now.format("%H:%M:%S").to_string(),
        "weekday": format!("{:?}", now.weekday()),
        "iso": now.to_rfc3339()
    })
    .to_string()
}

/// Resolves an IANA timezone name or UTC offset using the OS `/usr/share/zoneinfo` database
/// (present on macOS, Linux, Docker `tzdata`, and Xiaomi LX06/OH2P), with built-in fallbacks
/// for common zones and `UTC±HH[:MM]` offsets — avoiding a ~500 KB embedded `chrono-tz` table.
fn resolve_tz_offset(tz_name: &str, now_unix: i64) -> (String, i32) {
    let raw = tz_name.trim();
    if raw.is_empty() {
        let local_off = chrono::Local::now().offset().local_minus_utc();
        return ("Local".to_string(), local_off);
    }

    if let Some(off) = read_system_zoneinfo_offset(raw, now_unix) {
        return (raw.to_string(), off);
    }
    // OpenWrt on LX06/OH2P ships top-level `/usr/share/zoneinfo/PRC` without `Asia/` subdirs.
    if matches!(
        raw,
        "Asia/Shanghai" | "Asia/Chongqing" | "Asia/Harbin" | "Asia/Urumqi"
    ) {
        if let Some(off) = read_system_zoneinfo_offset("PRC", now_unix) {
            return (raw.to_string(), off);
        }
    }

    match raw {
        "Asia/Shanghai" | "Asia/Chongqing" | "Asia/Hong_Kong" | "Asia/Taipei"
        | "Asia/Singapore" | "PRC" => (raw.to_string(), 8 * 3600),
        "Asia/Tokyo" | "Asia/Seoul" => (raw.to_string(), 9 * 3600),
        "UTC" | "GMT" | "Etc/UTC" => ("UTC".to_string(), 0),
        _ => {
            if let Some(off) = parse_fixed_utc_offset(raw) {
                return (raw.to_string(), off);
            }
            let local_off = chrono::Local::now().offset().local_minus_utc();
            ("Asia/Shanghai".to_string(), if local_off != 0 { local_off } else { 8 * 3600 })
        }
    }
}

fn parse_fixed_utc_offset(raw: &str) -> Option<i32> {
    let s = raw
        .strip_prefix("UTC")
        .or_else(|| raw.strip_prefix("GMT"))
        .unwrap_or(raw)
        .trim();
    let (sign, rest) = s
        .strip_prefix('+')
        .map(|r| (1i32, r))
        .or_else(|| s.strip_prefix('-').map(|r| (-1i32, r)))?;
    let (h_str, m_str) = rest.split_once(':').unwrap_or((rest, "0"));
    let h: i32 = h_str.parse().ok()?;
    let m: i32 = m_str.parse().ok()?;
    if (0..=14).contains(&h) && (0..60).contains(&m) {
        Some(sign * (h * 3600 + m * 60))
    } else {
        None
    }
}

fn read_system_zoneinfo_offset(tz_name: &str, now_unix: i64) -> Option<i32> {
    if tz_name.is_empty()
        || tz_name.starts_with('/')
        || tz_name.contains("..")
        || tz_name.contains('\0')
        || tz_name.contains('\\')
    {
        return None;
    }
    let path = Path::new("/usr/share/zoneinfo").join(tz_name);
    let data = std::fs::read(&path).ok()?;
    parse_tzif_offset(&data, now_unix)
}

/// Minimal RFC 8536 TZif v1/v2/v3 parser returning the active UTC offset in seconds at `now_unix`.
fn parse_tzif_offset(data: &[u8], now_unix: i64) -> Option<i32> {
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return None;
    }
    let version = data[4];
    let v1_hdr = parse_tzif_header(data, 0)?;

    // Prefer the 64-bit v2+ section when present (accurate past 2038).
    if version >= b'2' {
        let v1_data_len = v1_hdr.timecnt.checked_mul(4)?
            .checked_add(v1_hdr.timecnt)?
            .checked_add(v1_hdr.typecnt.checked_mul(6)?)?
            .checked_add(v1_hdr.charcnt)?
            .checked_add(v1_hdr.leapcnt.checked_mul(8)?)?
            .checked_add(v1_hdr.isstdcnt)?
            .checked_add(v1_hdr.isutcnt)?;
        let v2_off = 44usize.checked_add(v1_data_len)?;
        if data.get(v2_off..v2_off + 4) == Some(b"TZif") {
            if let Some(off) = parse_tzif_block(data, v2_off, true, now_unix) {
                return Some(off);
            }
        }
    }

    parse_tzif_block(data, 0, false, now_unix)
}

struct TzifHeader {
    isutcnt: usize,
    isstdcnt: usize,
    leapcnt: usize,
    timecnt: usize,
    typecnt: usize,
    charcnt: usize,
}

fn parse_tzif_header(data: &[u8], off: usize) -> Option<TzifHeader> {
    if off.checked_add(44)? > data.len() {
        return None;
    }
    let u32_at = |o: usize| -> u32 {
        u32::from_be_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]])
    };
    Some(TzifHeader {
        isutcnt: u32_at(off + 20) as usize,
        isstdcnt: u32_at(off + 24) as usize,
        leapcnt: u32_at(off + 28) as usize,
        timecnt: u32_at(off + 32) as usize,
        typecnt: u32_at(off + 36) as usize,
        charcnt: u32_at(off + 40) as usize,
    })
}

fn parse_tzif_block(data: &[u8], hdr_off: usize, is_64bit: bool, now_unix: i64) -> Option<i32> {
    let h = parse_tzif_header(data, hdr_off)?;
    if h.typecnt == 0 {
        return None;
    }
    let t_size = if is_64bit { 8 } else { 4 };
    let times_off = hdr_off.checked_add(44)?;
    let types_idx_off = times_off.checked_add(h.timecnt.checked_mul(t_size)?)?;
    let ttinfo_off = types_idx_off.checked_add(h.timecnt)?;
    let ttinfo_end = ttinfo_off.checked_add(h.typecnt.checked_mul(6)?)?;
    if ttinfo_end > data.len() {
        return None;
    }

    // Binary search for the last transition time <= now_unix.
    let mut lo = 0usize;
    let mut hi = h.timecnt;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let o = times_off + mid * t_size;
        let ts = if is_64bit {
            i64::from_be_bytes(data[o..o + 8].try_into().ok()?)
        } else {
            i32::from_be_bytes(data[o..o + 4].try_into().ok()?) as i64
        };
        if ts <= now_unix {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }

    let type_idx = if lo > 0 {
        data[types_idx_off + lo - 1] as usize
    } else {
        0
    };
    if type_idx >= h.typecnt {
        return None;
    }
    let info_o = ttinfo_off + type_idx * 6;
    let utoff = i32::from_be_bytes([
        data[info_o],
        data[info_o + 1],
        data[info_o + 2],
        data[info_o + 3],
    ]);
    Some(utoff)
}

pub async fn control_speaker(
    cfg: &AppConfig,
    client: &SpeakerClient,
    speaker: &SpeakerConfig,
    action: &str,
    value: Option<i64>,
) -> anyhow::Result<String> {
    let tok = &cfg.server.bridge_token;
    match action {
        "pause" | "play" | "stop" | "next" | "prev" => {
            client.media(&speaker.ip, speaker.ctrl_port, tok, action).await?;
            Ok(format!("已执行音箱媒体操作：{action}"))
        }
        "volume" => {
            let v = value.unwrap_or(40).clamp(0, 100) as u8;
            client.volume(&speaker.ip, speaker.ctrl_port, tok, v).await?;
            Ok(format!("音量已设置为 {v}"))
        }
        other => anyhow::bail!("不支持的音箱动作: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_zoneinfo_and_fixed_offsets() {
        let winter_ts = 1_736_942_400; // 2025-01-15T12:00:00Z
        let summer_ts = 1_752_580_800; // 2025-07-15T12:00:00Z

        let (_, sh) = resolve_tz_offset("Asia/Shanghai", winter_ts);
        assert_eq!(sh, 8 * 3600);

        let (_, utc) = resolve_tz_offset("UTC", winter_ts);
        assert_eq!(utc, 0);

        let (_, plus9) = resolve_tz_offset("UTC+09:30", winter_ts);
        assert_eq!(plus9, 9 * 3600 + 30 * 60);

        let (_, minus5) = resolve_tz_offset("-05:00", winter_ts);
        assert_eq!(minus5, -5 * 3600);

        // If host has /usr/share/zoneinfo/America/New_York, verify real DST transition!
        if Path::new("/usr/share/zoneinfo/America/New_York").is_file() {
            assert_eq!(
                read_system_zoneinfo_offset("America/New_York", winter_ts),
                Some(-5 * 3600)
            );
            assert_eq!(
                read_system_zoneinfo_offset("America/New_York", summer_ts),
                Some(-4 * 3600)
            );
        }
        // Path traversal must be rejected
        assert_eq!(read_system_zoneinfo_offset("../etc/passwd", winter_ts), None);
    }
}
