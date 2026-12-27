use chrono::Datelike;
use chrono_tz::Tz;
use serde_json::json;

use crate::config::{AppConfig, SpeakerConfig};
use crate::protocol::SpeakerClient;

pub fn current_local_time(tz_name: &str) -> String {
    let tz: Tz = tz_name.parse().unwrap_or(chrono_tz::Asia::Shanghai);
    let now = chrono::Utc::now().with_timezone(&tz);
    json!({
        "timezone": tz.name(),
        "date": now.format("%Y-%m-%d").to_string(),
        "time": now.format("%H:%M:%S").to_string(),
        "weekday": format!("{:?}", now.weekday()),
        "iso": now.to_rfc3339()
    })
    .to_string()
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
