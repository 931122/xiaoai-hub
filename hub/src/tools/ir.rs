use anyhow::{anyhow, bail};

use crate::config::AppConfig;
use crate::protocol::SpeakerClient;

pub async fn send_ir_command(
    cfg: &AppConfig,
    client: &SpeakerClient,
    default_speaker_id: Option<&str>,
    device_name: &str,
    command_name: &str,
) -> anyhow::Result<String> {
    let (matched_dev_name, dev_cfg) = cfg
        .ir_devices
        .get_key_value(device_name)
        .or_else(|| {
            cfg.ir_devices
                .iter()
                .find(|(k, _)| k.contains(device_name) || device_name.contains(k.as_str()))
        })
        .ok_or_else(|| anyhow!("未找到红外设备：{device_name}"))?;

    let (matched_cmd, code) = dev_cfg
        .commands
        .get_key_value(command_name)
        .or_else(|| {
            dev_cfg
                .commands
                .iter()
                .find(|(k, _)| k.contains(command_name) || command_name.contains(k.as_str()))
        })
        .ok_or_else(|| {
            let keys: Vec<&str> = dev_cfg.commands.keys().map(String::as_str).collect();
            anyhow!("设备 {matched_dev_name} 没有按键 {command_name}，可用按键：{keys:?}")
        })?;

    let target_speaker_id = if !dev_cfg.speaker_id.is_empty() {
        Some(dev_cfg.speaker_id.as_str())
    } else {
        default_speaker_id
    };

    let speaker = target_speaker_id
        .and_then(|id| cfg.find_speaker_by_id(id))
        .or_else(|| cfg.speakers.first())
        .ok_or_else(|| anyhow!("没有可用的音箱来发射红外"))?;

    let reply = client
        .ir(&speaker.ip, speaker.ctrl_port, &cfg.server.bridge_token, code)
        .await?;
    if !reply.starts_with("OK") {
        bail!("音箱红外发射失败: {reply}");
    }

    Ok(format!(
        "已通过 {} 向 {} 发送红外命令「{}」",
        speaker.name, matched_dev_name, matched_cmd
    ))
}

pub fn describe_ir_devices(cfg: &AppConfig) -> String {
    if cfg.ir_devices.is_empty() {
        return "当前未配置红外设备".to_string();
    }
    let mut lines = Vec::new();
    for (dev, dcfg) in &cfg.ir_devices {
        let mut cmds: Vec<&str> = dcfg.commands.keys().map(String::as_str).collect();
        cmds.sort_unstable();
        lines.push(format!("{dev}: {}", cmds.join("/")));
    }
    lines.sort();
    lines.join("；")
}
