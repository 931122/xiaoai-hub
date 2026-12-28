use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::{info, warn};

pub type SharedConfig = Arc<RwLock<AppConfig>>;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub speakers: Vec<SpeakerConfig>,
    #[serde(default)]
    pub dialog: DialogConfig,
    #[serde(default)]
    pub native_hijack: NativeHijackConfig,
    #[serde(default)]
    pub llm_bypass: LlmBypassConfig,
    #[serde(default)]
    pub led: LedConfig,
    #[serde(default)]
    pub asr: AsrConfig,
    #[serde(default)]
    pub llm: LlmConfig,
    #[serde(default)]
    pub llm_profiles: Vec<LlmProfileConfig>,
    #[serde(default)]
    pub agent: AgentToolsConfig,
    #[serde(default)]
    pub home_assistant: HomeAssistantConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub music: MusicConfig,
    #[serde(default)]
    pub ir_devices: HashMap<String, IrDeviceConfig>,
    #[serde(default)]
    pub fast_paths: Vec<FastPathRule>,
    #[serde(default)]
    pub ota: OtaConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OtaConfig {
    /// 是否启用内置固件解包/打补丁/OTA 重打包服务
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// firmware/patcher 目录路径（支持相对 config.yaml 所在目录）
    #[serde(default = "default_ota_patcher_dir")]
    pub patcher_dir: String,
    /// OTA 固件缓存与产物目录（支持相对 config.yaml 所在目录）
    #[serde(default = "default_ota_work_dir")]
    pub work_dir: String,
    /// 可选：打包写入 /etc/shadow 的 SSH root 密码；留空则沿用 firmware/patcher/.env 中的 SSH_PASSWORD
    #[serde(default)]
    pub ssh_password: String,
}

impl Default for OtaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            patcher_dir: default_ota_patcher_dir(),
            work_dir: default_ota_work_dir(),
            ssh_password: String::new(),
        }
    }
}

fn default_ota_patcher_dir() -> String {
    "../firmware/patcher".to_string()
}

fn default_ota_work_dir() -> String {
    "./data/ota".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    #[serde(default = "default_udp_bind")]
    pub udp_bind: String,
    #[serde(default = "default_http_bind")]
    pub http_bind: String,
    #[serde(default = "default_public_base_url")]
    pub public_base_url: String,
    #[serde(default)]
    pub bridge_token: String,
    /// 可选：Web 控制台与 /api/* 访问口令（留空表示局域网免密访问；/media/* 音频流始终放行）
    #[serde(default)]
    pub admin_token: String,
    #[serde(default = "default_true")]
    pub auto_register_nas: bool,
    #[serde(default)]
    pub default_mode: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            udp_bind: default_udp_bind(),
            http_bind: default_http_bind(),
            public_base_url: default_public_base_url(),
            bridge_token: String::new(),
            admin_token: String::new(),
            auto_register_nas: true,
            default_mode: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LoggingConfig {
    /// 日志级别（如 info / warn / debug），RUST_LOG 环境变量优先
    #[serde(default = "default_log_level")]
    pub level: String,
    /// 可选：写入指定日志文件并在达到 max_size_bytes 后自动截断；留空仅输出到标准输出
    #[serde(default)]
    pub path: String,
    /// 单日志文件上限（默认 2 MiB）
    #[serde(default = "default_log_max_bytes")]
    pub max_size_bytes: u64,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            path: String::new(),
            max_size_bytes: default_log_max_bytes(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpeakerConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub room: String,
    /// 当前 IP（支持自动发现更新；已绑定 mac 时可留空由扫描自动填充）
    #[serde(default)]
    pub ip: String,
    /// 音箱硬件 MAC 地址（握手后自动记录，用于 DHCP 变 IP 后自动重连）
    #[serde(default)]
    pub mac: String,
    /// 音箱硬件型号（如 LX06 / OH2P，握手后自动记录）
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_ctrl_port")]
    pub ctrl_port: u16,
    #[serde(default)]
    pub mode: String,
    /// 原厂小爱模式下是否启用部分文字劫持
    #[serde(default = "default_true")]
    pub partial_hijack: bool,
    /// 全量文字模式下是否启用原厂白名单反向放行
    #[serde(default = "default_true")]
    pub llm_bypass: bool,
    /// 绑定的大模型预设 ID（留空表示使用全局默认 llm 配置）
    #[serde(default)]
    pub llm_profile: String,
}

impl Default for SpeakerConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            room: String::new(),
            ip: String::new(),
            mac: String::new(),
            model: String::new(),
            ctrl_port: default_ctrl_port(),
            mode: String::new(),
            partial_hijack: true,
            llm_bypass: true,
            llm_profile: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DialogConfig {
    /// 播完回复后是否自动免唤醒进入下一轮连续对话
    #[serde(default = "default_true")]
    pub continuous_dialog: bool,
    /// 连续对话等待下一句开口的超时时间（秒）
    #[serde(default = "default_followup_timeout")]
    pub followup_timeout_secs: u64,
    /// 单次唤醒后最多连续自动追问的轮数（0 表示不限，默认 3 轮防止环境杂音死循环）
    #[serde(default = "default_max_followup_turns")]
    pub max_followup_turns: u32,
    /// 使用同步 TTS 等待播完再续聊/恢复音乐
    #[serde(default = "default_true")]
    pub sync_tts: bool,
}

impl Default for DialogConfig {
    fn default() -> Self {
        Self {
            continuous_dialog: true,
            followup_timeout_secs: default_followup_timeout(),
            max_followup_turns: default_max_followup_turns(),
            sync_tts: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct HijackRuleEntry {
    /// 匹配规则：默认包含匹配；`^` 开头为前缀匹配；`=` 开头为精确匹配
    pub pattern: String,
    /// 单条规则是否启用
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 生效音箱 ID 列表（留空表示对全部音箱生效）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<String>,
    /// 前缀规则命中后是否自动剥离触发前缀
    #[serde(default, skip_serializing_if = "is_false")]
    pub strip_prefix: bool,
    /// 可选：命中此词时指定走某个大模型预设 ID（留空表示自动按快路径或音箱默认 AI 路由）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub llm_profile: String,
}

impl HijackRuleEntry {
    pub fn applies_to(&self, speaker_id: &str) -> bool {
        self.speakers.is_empty()
            || self
                .speakers
                .iter()
                .any(|id| !id.trim().is_empty() && id.trim() == speaker_id.trim())
    }

    pub fn cleaned_pattern(&self) -> Option<String> {
        clean_rule_pattern(&self.pattern)
    }

    /// Returns a specificity score if `raw_text` matches this rule (higher = more specific).
    pub fn match_score(&self, raw_text: &str) -> Option<usize> {
        let pat = self.cleaned_pattern()?;
        let clean_text = raw_text
            .trim()
            .trim_end_matches(['。', '！', '？', '.', '!', '?', '，', ',']);
        if clean_text.is_empty() {
            return None;
        }
        if let Some(exact) = pat.strip_prefix('=') {
            if clean_text == exact {
                return Some(30_000 + exact.len());
            }
            return None;
        }
        if let Some(prefix) = pat.strip_prefix('^') {
            if clean_text.starts_with(prefix) {
                return Some(20_000 + prefix.len());
            }
            return None;
        }
        if clean_text.contains(pat.as_str()) {
            return Some(10_000 + pat.len());
        }
        None
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum HijackRuleRepr {
    Plain(String),
    Full(HijackRuleEntry),
}

#[derive(Debug, Clone, Deserialize)]
struct NativeHijackConfigRaw {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_true")]
    include_fast_paths: bool,
    #[serde(default)]
    rules: Vec<HijackRuleRepr>,
    #[serde(default)]
    strip_prefixes: Vec<String>,
    #[serde(default)]
    continuous_dialog: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(from = "NativeHijackConfigRaw")]
pub struct NativeHijackConfig {
    /// 是否在小爱原厂模式下启用特定文字零漏音劫持
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 自动将 fast_paths 中的所有关键词同步为小爱模式劫持词
    #[serde(default = "default_true")]
    pub include_fast_paths: bool,
    /// 劫持规则列表（支持按每条词配置启停、生效音箱、剥离前缀与指定 AI 预设）
    #[serde(default)]
    pub rules: Vec<HijackRuleEntry>,
    /// 兼容/额外剥离前缀（如比规则更长的口语变体 "帮我问一下"）
    #[serde(default)]
    pub strip_prefixes: Vec<String>,
    /// 小爱模式下单次劫持回答完后，是否自动进入免唤醒连续追问
    #[serde(default)]
    pub continuous_dialog: bool,
}

impl From<NativeHijackConfigRaw> for NativeHijackConfig {
    fn from(raw: NativeHijackConfigRaw) -> Self {
        let strip_set: HashSet<&str> = raw
            .strip_prefixes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let rules = raw
            .rules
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
        Self {
            enabled: raw.enabled,
            include_fast_paths: raw.include_fast_paths,
            rules,
            strip_prefixes: raw.strip_prefixes,
            continuous_dialog: raw.continuous_dialog,
        }
    }
}

impl Default for NativeHijackConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            include_fast_paths: true,
            rules: Vec::new(),
            strip_prefixes: Vec::new(),
            continuous_dialog: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct BypassRuleEntry {
    /// 放行规则：默认包含匹配；`^` 开头为前缀匹配；`=` 开头为精确匹配
    pub pattern: String,
    /// 单条规则是否启用
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 生效音箱 ID 列表（留空表示对全部音箱生效）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<String>,
}

impl BypassRuleEntry {
    pub fn plain(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            enabled: true,
            speakers: Vec::new(),
        }
    }

    pub fn applies_to(&self, speaker_id: &str) -> bool {
        self.speakers.is_empty()
            || self
                .speakers
                .iter()
                .any(|id| !id.trim().is_empty() && id.trim() == speaker_id.trim())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum BypassRuleRepr {
    Plain(String),
    Full(BypassRuleEntry),
}

impl From<BypassRuleRepr> for BypassRuleEntry {
    fn from(repr: BypassRuleRepr) -> Self {
        match repr {
            BypassRuleRepr::Plain(p) => BypassRuleEntry::plain(p),
            BypassRuleRepr::Full(e) => e,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct LlmBypassConfigRaw {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_llm_bypass_rule_reprs")]
    rules: Vec<BypassRuleRepr>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(from = "LlmBypassConfigRaw")]
pub struct LlmBypassConfig {
    /// 是否在全量文字（llm）模式下启用白名单反向放行给原厂小爱
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 放行规则列表（支持按每条词配置启停与生效音箱）
    #[serde(default = "default_llm_bypass_rules")]
    pub rules: Vec<BypassRuleEntry>,
}

impl From<LlmBypassConfigRaw> for LlmBypassConfig {
    fn from(raw: LlmBypassConfigRaw) -> Self {
        Self {
            enabled: raw.enabled,
            rules: raw.rules.into_iter().map(BypassRuleEntry::from).collect(),
        }
    }
}

impl Default for LlmBypassConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            rules: default_llm_bypass_rules(),
        }
    }
}

fn default_llm_bypass_rule_reprs() -> Vec<BypassRuleRepr> {
    default_llm_bypass_rules()
        .into_iter()
        .map(BypassRuleRepr::Full)
        .collect()
}

fn default_llm_bypass_rules() -> Vec<BypassRuleEntry> {
    vec![
        BypassRuleEntry::plain("闹钟"),
        BypassRuleEntry::plain("倒计时"),
        BypassRuleEntry::plain("提醒我"),
        BypassRuleEntry::plain("蓝牙"),
        BypassRuleEntry::plain("勿扰模式"),
    ]
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LedConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_led_listening")]
    pub listening: u8,
    #[serde(default = "default_led_speaking_user")]
    pub user_speaking: u8,
    #[serde(default = "default_led_thinking")]
    pub thinking: u8,
    #[serde(default = "default_led_speaking_bot")]
    pub speaking: u8,
}

impl Default for LedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listening: default_led_listening(),
            user_speaking: default_led_speaking_user(),
            thinking: default_led_thinking(),
            speaking: default_led_speaking_bot(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AsrProvider {
    OpenAi,
    OpenaiRealtime,
}

impl Default for AsrProvider {
    fn default() -> Self {
        Self::OpenAi
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RealtimeServerVadConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_pre_roll_ms")]
    pub prefix_padding_ms: u64,
    #[serde(default = "default_vad_silence_ms")]
    pub silence_duration_ms: u64,
    #[serde(default = "default_server_vad_threshold")]
    pub threshold: f32,
}

impl Default for RealtimeServerVadConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            prefix_padding_ms: default_pre_roll_ms(),
            silence_duration_ms: default_vad_silence_ms(),
            threshold: default_server_vad_threshold(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AsrConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub provider: AsrProvider,
    #[serde(default = "default_openai_url")]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_asr_model")]
    pub model: String,
    #[serde(default = "default_asr_lang")]
    pub language: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default = "default_asr_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_asr_retries")]
    pub retries: usize,
    #[serde(default = "default_sample_rate")]
    pub target_sample_rate: u32,
    #[serde(default)]
    pub server_vad: RealtimeServerVadConfig,
    /// 本地能量 VAD 参数（支持 pre-roll 缓冲、自适应底噪、增益）
    #[serde(default = "default_vad_rms")]
    pub vad_rms_threshold: f32,
    #[serde(default = "default_mic_gain")]
    pub mic_gain: f32,
    #[serde(default = "default_pre_roll_ms")]
    pub pre_roll_ms: u64,
    #[serde(default = "default_vad_silence_ms")]
    pub vad_silence_ms: u64,
    #[serde(default = "default_min_speech_ms")]
    pub min_speech_ms: u64,
    #[serde(default = "default_max_audio_secs")]
    pub max_audio_secs: u64,
}

impl Default for AsrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: AsrProvider::OpenAi,
            base_url: default_openai_url(),
            api_key: String::new(),
            model: default_asr_model(),
            language: default_asr_lang(),
            prompt: String::new(),
            timeout_secs: default_asr_timeout(),
            retries: default_asr_retries(),
            target_sample_rate: default_sample_rate(),
            server_vad: RealtimeServerVadConfig::default(),
            vad_rms_threshold: default_vad_rms(),
            mic_gain: default_mic_gain(),
            pre_roll_ms: default_pre_roll_ms(),
            vad_silence_ms: default_vad_silence_ms(),
            min_speech_ms: default_min_speech_ms(),
            max_audio_secs: default_max_audio_secs(),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LlmProtocol {
    Openai,
    Anthropic,
}

impl Default for LlmProtocol {
    fn default() -> Self {
        Self::Openai
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingMode {
    Auto,
    Disabled,
    Enabled,
}

impl Default for ThinkingMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ThinkingConfig {
    #[serde(default)]
    pub mode: ThinkingMode,
    #[serde(default = "default_thinking_budget")]
    pub budget_tokens: u32,
}

impl Default for ThinkingConfig {
    fn default() -> Self {
        Self {
            mode: ThinkingMode::Auto,
            budget_tokens: default_thinking_budget(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub protocol: LlmProtocol,
    #[serde(default = "default_openai_url")]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_temp")]
    pub temperature: f32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_llm_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_history_turns")]
    pub max_history_turns: usize,
    #[serde(default = "default_session_idle")]
    pub session_idle_secs: u64,
    #[serde(default)]
    pub thinking: ThinkingConfig,
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            protocol: LlmProtocol::Openai,
            base_url: default_openai_url(),
            api_key: String::new(),
            model: default_model(),
            temperature: default_temp(),
            max_tokens: default_max_tokens(),
            timeout_secs: default_llm_timeout(),
            max_history_turns: default_history_turns(),
            session_idle_secs: default_session_idle(),
            thinking: ThinkingConfig::default(),
            system_prompt: default_system_prompt(),
        }
    }
}

/// 命名大模型预设（可供不同音箱按需绑定；base_url / api_key / model / system_prompt 留空时自动继承全局 llm）
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmProfileConfig {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<LlmProtocol>,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_temp")]
    pub temperature: f32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_llm_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_history_turns")]
    pub max_history_turns: usize,
    #[serde(default = "default_session_idle")]
    pub session_idle_secs: u64,
    #[serde(default)]
    pub thinking: ThinkingConfig,
    #[serde(default)]
    pub system_prompt: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AgentToolsConfig {
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default)]
    pub weather: WeatherConfig,
    #[serde(default)]
    pub web_search: WebSearchConfig,
}

impl Default for AgentToolsConfig {
    fn default() -> Self {
        Self {
            timezone: default_timezone(),
            weather: WeatherConfig::default(),
            web_search: WebSearchConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WeatherConfig {
    #[serde(default)]
    pub qweather_url: String,
    #[serde(default)]
    pub default_location: String,
    #[serde(default = "default_ip_lookup")]
    pub ip_lookup_url: String,
    #[serde(default = "default_weather_timeout")]
    pub timeout_secs: u64,
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            qweather_url: String::new(),
            default_location: String::new(),
            ip_lookup_url: default_ip_lookup(),
            timeout_secs: default_weather_timeout(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WebSearchConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_tavily_url")]
    pub tavily_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_ha_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_results")]
    pub max_results: usize,
    #[serde(default = "default_search_depth")]
    pub search_depth: String,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            tavily_url: default_tavily_url(),
            api_key: String::new(),
            timeout_secs: default_ha_timeout(),
            max_results: default_max_results(),
            search_depth: default_search_depth(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HomeAssistantConfig {
    #[serde(default)]
    pub rest: HaRestConfig,
    #[serde(default)]
    pub mcp: HaMcpConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HaRestConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_ha_timeout")]
    pub timeout_secs: u64,
}

impl Default for HaRestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: String::new(),
            token: String::new(),
            timeout_secs: default_ha_timeout(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HaMcpConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_mcp_timeout")]
    pub timeout_secs: u64,
}

impl Default for HaMcpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            token: String::new(),
            timeout_secs: default_mcp_timeout(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    pub url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_mcp_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MusicInterruptionConfig {
    /// "pause" | "duck" | "none"
    #[serde(default = "default_interruption_mode")]
    pub mode: String,
    #[serde(default = "default_duck_percent")]
    pub duck_percent: u8,
}

impl Default for MusicInterruptionConfig {
    fn default() -> Self {
        Self {
            mode: default_interruption_mode(),
            duck_percent: default_duck_percent(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MusicConfig {
    #[serde(default)]
    pub interruption: MusicInterruptionConfig,
    #[serde(default = "default_true")]
    pub auto_next: bool,
    /// 歌单播完后是否循环播放当前歌单（false 时自动随机续播）
    #[serde(default = "default_true")]
    pub loop_playlist: bool,
    #[serde(default)]
    pub local: LocalMusicConfig,
    #[serde(default)]
    pub navidrome: NavidromeConfig,
    #[serde(default)]
    pub netease: NeteaseConfig,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct LocalMusicConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub directories: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NavidromeConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NeteaseConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub api_base_url: String,
    /// 可选: "captcha" | "phone_password" | "email"
    #[serde(default = "default_netease_login_mode")]
    pub login_mode: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub md5_password: String,
    #[serde(default)]
    pub cookie: String,
    #[serde(default)]
    pub login_on_start: bool,
    #[serde(default = "default_netease_level")]
    pub default_level: String,
    #[serde(default = "default_ha_timeout")]
    pub timeout_secs: u64,
}

impl Default for NeteaseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            api_base_url: String::new(),
            login_mode: default_netease_login_mode(),
            account: String::new(),
            phone: String::new(),
            password: String::new(),
            md5_password: String::new(),
            cookie: String::new(),
            login_on_start: false,
            default_level: default_netease_level(),
            timeout_secs: default_ha_timeout(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct IrDeviceConfig {
    #[serde(default)]
    pub speaker_id: String,
    #[serde(default)]
    pub commands: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FastPathRule {
    pub keywords: Vec<String>,
    pub action: FastPathAction,
    #[serde(default)]
    pub reply: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FastPathAction {
    Ir { device: String, command: String },
    Media { op: String },
    Volume { value: u8 },
    Mode { mode: String },
    MusicNext,
    MusicPrev,
    MusicRandom,
}

impl AppConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let cfg: AppConfig = serde_yaml::from_str(&raw)
            .with_context(|| format!("failed to parse YAML {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save_atomic(&self, path: &Path) -> anyhow::Result<String> {
        let yaml = serde_yaml::to_string(self).context("failed to serialize config to YAML")?;
        write_atomic_string(path, &yaml)?;
        Ok(yaml)
    }

    pub fn find_speaker_by_ip(&self, ip: &str) -> Option<&SpeakerConfig> {
        self.speakers.iter().find(|s| s.ip == ip)
    }

    pub fn find_speaker_by_id(&self, id: &str) -> Option<&SpeakerConfig> {
        self.speakers.iter().find(|s| s.id == id)
    }

    pub fn desired_mode_for(&self, speaker: &SpeakerConfig) -> Option<&'static str> {
        let raw = if !speaker.mode.trim().is_empty() {
            speaker.mode.trim()
        } else {
            self.server.default_mode.trim()
        };
        normalize_mode(raw)
    }

    pub fn all_mcp_servers(&self) -> Vec<McpServerConfig> {
        let mut out = self.mcp.servers.clone();
        if self.home_assistant.mcp.enabled
            && !self.home_assistant.mcp.url.trim().is_empty()
            && !out.iter().any(|s| s.name == "home_assistant")
        {
            out.push(McpServerConfig {
                name: "home_assistant".to_string(),
                enabled: true,
                url: self.home_assistant.mcp.url.clone(),
                token: self.home_assistant.mcp.token.clone(),
                timeout_secs: self.home_assistant.mcp.timeout_secs,
                tools: Vec::new(),
            });
        }
        out
    }

    pub fn find_llm_profile(&self, id: &str) -> Option<&LlmProfileConfig> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.llm_profiles.iter().find(|p| p.id.trim() == trimmed)
    }

    /// Resolves an `LlmProfileConfig` against the global default `self.llm`.
    /// Empty `base_url` inherits global `base_url` (and `api_key` if also empty).
    /// A different non-empty `base_url` with an empty `api_key` does NOT inherit global `api_key`,
    /// preventing accidental credential leakage to third-party or local no-auth endpoints.
    pub fn resolve_llm_profile(&self, profile: &LlmProfileConfig) -> LlmConfig {
        let profile_url = profile.base_url.trim();
        let global_url = self.llm.base_url.trim();
        let inherited_base = profile_url.is_empty();
        let same_base = !inherited_base
            && !global_url.is_empty()
            && profile_url.trim_end_matches('/') == global_url.trim_end_matches('/');

        let base_url = if inherited_base {
            self.llm.base_url.clone()
        } else {
            profile_url.to_string()
        };

        let api_key = if !profile.api_key.trim().is_empty() {
            profile.api_key.clone()
        } else if inherited_base || same_base {
            self.llm.api_key.clone()
        } else {
            String::new()
        };

        let protocol = profile.protocol.unwrap_or(self.llm.protocol);
        let model = if profile.model.trim().is_empty() {
            self.llm.model.clone()
        } else {
            profile.model.trim().to_string()
        };
        let system_prompt = if profile.system_prompt.trim().is_empty() {
            self.llm.system_prompt.clone()
        } else {
            profile.system_prompt.clone()
        };

        LlmConfig {
            enabled: profile.enabled,
            protocol,
            base_url,
            api_key,
            model,
            temperature: profile.temperature,
            max_tokens: profile.max_tokens,
            timeout_secs: profile.timeout_secs,
            max_history_turns: profile.max_history_turns,
            session_idle_secs: profile.session_idle_secs,
            thinking: profile.thinking.clone(),
            system_prompt,
        }
    }

    /// Returns `(bound_profile_id, bound_profile_display_name, effective_llm_config)` for a speaker.
    pub fn llm_config_for_speaker(
        &self,
        sp: &SpeakerConfig,
    ) -> (Option<String>, Option<String>, LlmConfig) {
        let pid = sp.llm_profile.trim();
        if !pid.is_empty() {
            if let Some(p) = self.find_llm_profile(pid) {
                let display = if p.name.trim().is_empty() {
                    p.id.clone()
                } else {
                    p.name.trim().to_string()
                };
                return (
                    Some(p.id.clone()),
                    Some(display),
                    self.resolve_llm_profile(p),
                );
            }
            warn!(
                speaker = %sp.id,
                profile = %pid,
                "speaker references missing llm_profile; falling back to global llm"
            );
        }
        (None, None, self.llm.clone())
    }

    /// Returns `(effective_profile_id, effective_profile_display_name, effective_llm_config)`
    /// for a turn, preferring an explicit per-keyword `override_profile` over the speaker's bound profile.
    pub fn llm_config_for_turn(
        &self,
        sp: &SpeakerConfig,
        override_profile: Option<&str>,
    ) -> (Option<String>, Option<String>, LlmConfig) {
        if let Some(ov) = override_profile.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(p) = self.find_llm_profile(ov) {
                let display = if p.name.trim().is_empty() {
                    p.id.clone()
                } else {
                    p.name.trim().to_string()
                };
                return (
                    Some(p.id.clone()),
                    Some(display),
                    self.resolve_llm_profile(p),
                );
            }
            warn!(
                speaker = %sp.id,
                profile = %ov,
                "hijack rule references missing llm_profile; falling back to speaker llm"
            );
        }
        self.llm_config_for_speaker(sp)
    }

    /// Finds the best matching enabled hijack rule for `speaker` and `raw_text`.
    pub fn match_hijack_rule<'a>(
        &'a self,
        sp: &SpeakerConfig,
        raw_text: &str,
    ) -> Option<&'a HijackRuleEntry> {
        let mut best: Option<(usize, bool, &'a HijackRuleEntry)> = None;
        for rule in &self.native_hijack.rules {
            if !rule.enabled || !rule.applies_to(&sp.id) {
                continue;
            }
            if let Some(score) = rule.match_score(raw_text) {
                let has_profile = !rule.llm_profile.trim().is_empty();
                let replace = match best {
                    None => true,
                    Some((bs, bp, _)) => score > bs || (score == bs && has_profile && !bp),
                };
                if replace {
                    best = Some((score, has_profile, rule));
                }
            }
        }
        best.map(|(_, _, r)| r)
    }

    /// Computes effective trigger prefixes to strip for a given speaker,
    /// merging per-rule `strip_prefix` toggles with any standalone legacy `strip_prefixes`.
    pub fn effective_strip_prefixes_for_speaker(&self, sp: &SpeakerConfig) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut explicitly_disabled = HashSet::new();

        for rule in &self.native_hijack.rules {
            if !rule.applies_to(&sp.id) {
                continue;
            }
            if let Some(pat) = rule.cleaned_pattern() {
                if let Some(pref) = pat.strip_prefix('^') {
                    let pref = pref.trim();
                    if !pref.is_empty() {
                        if rule.enabled && rule.strip_prefix {
                            if seen.insert(pref.to_string()) {
                                out.push(pref.to_string());
                            }
                        } else {
                            explicitly_disabled.insert(pref.to_string());
                        }
                    }
                }
            }
        }

        for raw in &self.native_hijack.strip_prefixes {
            let p = raw.trim();
            if !p.is_empty() && !explicitly_disabled.contains(p) && seen.insert(p.to_string()) {
                out.push(p.to_string());
            }
        }
        out
    }

    /// Computes the deduplicated enabled rule list across all speakers (for summary stats).
    pub fn effective_hijack_rules(&self) -> Vec<String> {
        if !self.native_hijack.enabled {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in &self.native_hijack.rules {
            if r.enabled {
                if let Some(clean) = r.cleaned_pattern() {
                    if seen.insert(clean.clone()) {
                        out.push(clean);
                    }
                }
            }
        }
        if self.native_hijack.include_fast_paths {
            for fp in &self.fast_paths {
                append_clean_rules(&mut out, &mut seen, &fp.keywords);
            }
        }
        out
    }

    pub fn hijack_rules_for_speaker(&self, sp: &SpeakerConfig) -> Vec<String> {
        if !self.native_hijack.enabled || !sp.partial_hijack {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in &self.native_hijack.rules {
            if r.enabled && r.applies_to(&sp.id) {
                if let Some(clean) = r.cleaned_pattern() {
                    if seen.insert(clean.clone()) {
                        out.push(clean);
                    }
                }
            }
        }
        if self.native_hijack.include_fast_paths {
            for fp in &self.fast_paths {
                append_clean_rules(&mut out, &mut seen, &fp.keywords);
            }
        }
        out
    }

    /// Computes the deduplicated enabled reverse-bypass rule list across all speakers.
    pub fn effective_bypass_rules(&self) -> Vec<String> {
        if !self.llm_bypass.enabled {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in &self.llm_bypass.rules {
            if r.enabled {
                if let Some(clean) = clean_rule_pattern(&r.pattern) {
                    if seen.insert(clean.clone()) {
                        out.push(clean);
                    }
                }
            }
        }
        out
    }

    pub fn bypass_rules_for_speaker(&self, sp: &SpeakerConfig) -> Vec<String> {
        if !self.llm_bypass.enabled || !sp.llm_bypass {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in &self.llm_bypass.rules {
            if r.enabled && r.applies_to(&sp.id) {
                if let Some(clean) = clean_rule_pattern(&r.pattern) {
                    if seen.insert(clean.clone()) {
                        out.push(clean);
                    }
                }
            }
        }
        out
    }

    pub fn udp_listen_port(&self) -> u16 {
        self.server
            .udp_bind
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(19528)
    }

    pub fn http_listen_port(&self) -> u16 {
        self.server
            .http_bind
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(8080)
    }

    /// Returns the HTTP base URL reachable by `peer_ip` (auto-detects local outbound LAN IP when
    /// `server.public_base_url` is empty, `"auto"`, `127.0.0.1`, `localhost`, or `0.0.0.0`).
    pub fn effective_http_base_url(&self, peer_ip: Option<&str>) -> String {
        let raw = self.server.public_base_url.trim().trim_end_matches('/');
        let needs_auto = if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
            true
        } else if let Ok(u) = url::Url::parse(raw) {
            matches!(
                u.host_str(),
                Some("127.0.0.1" | "localhost" | "0.0.0.0" | "::1")
            )
        } else {
            true
        };

        if !needs_auto {
            return raw.to_string();
        }

        let http_port = self.http_listen_port();
        if let Some(peer) = peer_ip {
            if let Ok(ip) = peer.trim().parse::<std::net::Ipv4Addr>() {
                if ip.is_loopback() {
                    return format!("http://127.0.0.1:{http_port}");
                }
            }
        }
        if let Some(ip) = detect_outbound_ipv4(peer_ip) {
            return format!("http://{ip}:{http_port}");
        }
        if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
            format!("http://127.0.0.1:{http_port}")
        } else {
            raw.to_string()
        }
    }
}

pub fn detect_outbound_ipv4(peer_ip: Option<&str>) -> Option< std::net::Ipv4Addr > {
    let probes = [
        peer_ip.unwrap_or(""),
        "10.255.255.255",
        "192.168.255.255",
        "172.31.255.255",
        "223.5.5.5",
    ];
    for p in probes {
        let Ok(dst) = p.trim().parse::<std::net::Ipv4Addr>() else {
            continue;
        };
        if dst.is_loopback() || dst.is_unspecified() {
            continue;
        }
        let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if sock.connect((dst, 19527)).is_ok() {
            if let Ok(std::net::SocketAddr::V4(local)) = sock.local_addr() {
                let ip = *local.ip();
                if !ip.is_loopback() && !ip.is_unspecified() {
                    return Some(ip);
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, Serialize)]
pub struct HostCapabilities {
    pub host_mode: String,
    pub speaker_model: Option<String>,
    pub build_profile: String,
    pub ota: bool,
    pub local_music: bool,
}

pub fn detect_host_capabilities() -> HostCapabilities {
    static CACHED: OnceLock<HostCapabilities> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            let is_speaker = Path::new("/usr/bin/micocfg_model").exists()
                || Path::new("/usr/bin/mico_aivs_lab").exists();
            let speaker_model = if is_speaker {
                std::process::Command::new("/usr/bin/micocfg_model")
                    .output()
                    .ok()
                    .and_then(|o| {
                        if o.status.success() {
                            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        } else {
                            None
                        }
                    })
            } else {
                None
            };
            let build_profile = if cfg!(feature = "ota") && cfg!(feature = "local-music") {
                "full"
            } else {
                "speaker-lite"
            };
            HostCapabilities {
                host_mode: if is_speaker {
                    "speaker".to_string()
                } else {
                    "server".to_string()
                },
                speaker_model,
                build_profile: build_profile.to_string(),
                ota: cfg!(feature = "ota") && !is_speaker,
                local_music: cfg!(feature = "local-music") && !is_speaker,
            }
        })
        .clone()
}

pub fn detect_local_ipv4s() -> Vec<std::net::Ipv4Addr> {
    let mut out = Vec::new();
    for probe in [
        "10.255.255.255",
        "192.168.255.255",
        "172.31.255.255",
        "223.5.5.5",
    ] {
        if let Some(ip) = detect_outbound_ipv4(Some(probe)) {
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
    }
    out
}

pub fn normalize_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "native" | "xiaoai" => Some("native"),
        "llm" | "text" | "llm_text" => Some("llm"),
        "llm_audio" | "audio" | "voice" => Some("llm_audio"),
        _ => None,
    }
}

pub fn write_atomic_string(path: &Path, content: &str) -> anyhow::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.yaml");
    let tmp = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    std::fs::write(&tmp, content)
        .with_context(|| format!("failed to write temp config {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| {
        format!(
            "failed to replace config {} from {}",
            path.display(),
            tmp.display()
        )
    })?;
    Ok(())
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn spawn_config_watcher(
    path: PathBuf,
    shared: SharedConfig,
    suppress_until_ms: Arc<AtomicU64>,
    on_reload: Arc<dyn Fn() + Send + Sync>,
) -> anyhow::Result<RecommendedWatcher> {
    let watch_path = path.clone();
    let parent = watch_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let file_name = watch_path.file_name().map(|s| s.to_os_string());
    let rt = tokio::runtime::Handle::current();

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else { return };
        if !matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
            return;
        }
        let matches_target = event.paths.iter().any(|p| p.file_name() == file_name.as_deref());
        if !matches_target {
            return;
        }
        if now_millis() < suppress_until_ms.load(Ordering::Relaxed) {
            return;
        }
        match AppConfig::load(&watch_path) {
            Ok(new_cfg) => {
                let shared = shared.clone();
                let on_reload = on_reload.clone();
                rt.spawn(async move {
                    *shared.write().await = new_cfg;
                    info!("reloaded config.yaml");
                    on_reload();
                });
            }
            Err(err) => {
                warn!("config.yaml hot-reload skipped due to parse error: {err:#}");
            }
        }
    })?;

    watcher.watch(&parent, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

fn default_udp_bind() -> String { "0.0.0.0:19528".to_string() }
fn default_http_bind() -> String { "0.0.0.0:8080".to_string() }
fn default_public_base_url() -> String { "http://127.0.0.1:8080".to_string() }
fn default_true() -> bool { true }
fn is_false(v: &bool) -> bool { !*v }
fn default_ctrl_port() -> u16 { 19527 }
fn default_followup_timeout() -> u64 { 12 }
fn default_max_followup_turns() -> u32 { 3 }
fn default_led_listening() -> u8 { 3 }
fn default_led_speaking_user() -> u8 { 4 }
fn default_led_thinking() -> u8 { 2 }
fn default_led_speaking_bot() -> u8 { 5 }
fn default_openai_url() -> String { "https://api.openai.com/v1".to_string() }
fn default_model() -> String { "gpt-4o-mini".to_string() }
fn default_temp() -> f32 { 0.5 }
fn default_max_tokens() -> u32 { 512 }
fn default_llm_timeout() -> u64 { 30 }
fn default_history_turns() -> usize { 8 }
fn default_session_idle() -> u64 { 180 }
fn default_thinking_budget() -> u32 { 1024 }
fn default_ha_timeout() -> u64 { 10 }
fn default_mcp_timeout() -> u64 { 15 }
fn default_timezone() -> String { "Asia/Shanghai".to_string() }
fn default_ip_lookup() -> String { "https://ipapi.co/json/".to_string() }
fn default_weather_timeout() -> u64 { 6 }
fn default_tavily_url() -> String { "https://api.tavily.com/search".to_string() }
fn default_max_results() -> usize { 3 }
fn default_search_depth() -> String { "basic".to_string() }
fn default_interruption_mode() -> String { "pause".to_string() }
fn default_duck_percent() -> u8 { 25 }
fn default_netease_login_mode() -> String { "captcha".to_string() }
fn default_netease_level() -> String { "standard".to_string() }
fn default_log_level() -> String { "info".to_string() }
fn default_log_max_bytes() -> u64 { 2 * 1024 * 1024 }
fn default_asr_model() -> String { "whisper-1".to_string() }
fn default_asr_lang() -> String { "zh".to_string() }
fn default_asr_timeout() -> u64 { 20 }
fn default_asr_retries() -> usize { 1 }
fn default_sample_rate() -> u32 { 16_000 }
fn default_vad_rms() -> f32 { 350.0 }
fn default_mic_gain() -> f32 { 1.0 }
fn default_pre_roll_ms() -> u64 { 300 }
fn default_vad_silence_ms() -> u64 { 1000 }
fn default_min_speech_ms() -> u64 { 250 }
fn default_max_audio_secs() -> u64 { 15 }
fn default_server_vad_threshold() -> f32 { 0.5 }
fn default_system_prompt() -> String {
    "你是运行在家庭局域网里的中文语音助手，回复会直接通过小爱音箱朗读。请简短自然，不要输出 Markdown。控制家居优先用工具查询再执行；当用户说闭嘴、别说了、不用了、不用你、退下、没事了、再见、拜拜、先这样等结束意图，或未听懂/无需追问时，必须调用 end_conversation 工具结束对话。".to_string()
}

fn clean_rule_pattern(raw: &str) -> Option<String> {
    let clean = raw.replace(['\t', '\r', '\n'], "").trim().to_string();
    if !clean.is_empty() && clean != "^" && clean != "=" {
        Some(clean)
    } else {
        None
    }
}

fn append_clean_rules(out: &mut Vec<String>, seen: &mut HashSet<String>, rules: &[String]) {
    for raw in rules {
        if let Some(clean) = clean_rule_pattern(raw) {
            if seen.insert(clean.clone()) {
                out.push(clean);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> AppConfig {
        serde_yaml::from_str("server:\n  udp_bind: '0.0.0.0:19528'\n").unwrap()
    }

    #[test]
    fn legacy_plain_string_rules_and_per_keyword_routing_work() {
        let yaml = r#"
native_hijack:
  enabled: true
  include_fast_paths: false
  rules:
    - "^帮我问"
    - pattern: "^问豆包"
      enabled: true
      speakers: ["oh2p"]
      strip_prefix: true
      llm_profile: "doubao"
    - pattern: "厨房灯"
      enabled: true
      speakers: ["lx06"]
    - pattern: "已停用词"
      enabled: false
  strip_prefixes:
    - "帮我问一下"
    - "帮我问"
llm_bypass:
  enabled: true
  rules:
    - "闹钟"
    - pattern: "蓝牙"
      enabled: true
      speakers: ["lx06"]
    - pattern: "勿扰"
      enabled: false
"#;
        let cfg: AppConfig = serde_yaml::from_str(yaml).unwrap();
        let lx06 = SpeakerConfig { id: "lx06".into(), ..Default::default() };
        let oh2p = SpeakerConfig { id: "oh2p".into(), ..Default::default() };

        // Legacy plain string "^帮我问" auto-inherits strip_prefix=true from strip_prefixes
        assert!(cfg.native_hijack.rules[0].strip_prefix);

        assert_eq!(cfg.hijack_rules_for_speaker(&lx06), vec!["^帮我问", "厨房灯"]);
        assert_eq!(cfg.hijack_rules_for_speaker(&oh2p), vec!["^帮我问", "^问豆包"]);

        assert_eq!(cfg.bypass_rules_for_speaker(&lx06), vec!["闹钟", "蓝牙"]);
        assert_eq!(cfg.bypass_rules_for_speaker(&oh2p), vec!["闹钟"]);

        // Per-keyword rule matching & speaker scoping
        let m_oh2p = cfg.match_hijack_rule(&oh2p, "问豆包今天天气。").unwrap();
        assert_eq!(m_oh2p.llm_profile, "doubao");
        assert!(cfg.match_hijack_rule(&lx06, "问豆包今天天气。").is_none());

        // Strip prefixes per speaker
        let prefs_oh2p = cfg.effective_strip_prefixes_for_speaker(&oh2p);
        assert!(prefs_oh2p.contains(&"问豆包".to_string()));
        assert!(prefs_oh2p.contains(&"帮我问".to_string()));
        assert!(prefs_oh2p.contains(&"帮我问一下".to_string()));
        let prefs_lx06 = cfg.effective_strip_prefixes_for_speaker(&lx06);
        assert!(!prefs_lx06.contains(&"问豆包".to_string()));

        // Speaker master switch off -> empty
        let sp_off = SpeakerConfig {
            id: "lx06".into(),
            partial_hijack: false,
            llm_bypass: false,
            ..Default::default()
        };
        assert!(cfg.hijack_rules_for_speaker(&sp_off).is_empty());
        assert!(cfg.bypass_rules_for_speaker(&sp_off).is_empty());
    }

    #[test]
    fn llm_profile_resolution_and_credential_isolation() {
        let mut cfg = sample_config();
        cfg.llm.enabled = true;
        cfg.llm.protocol = LlmProtocol::Anthropic;
        cfg.llm.base_url = "https://api.anthropic.com/v1".into();
        cfg.llm.api_key = "sk-global-secret".into();
        cfg.llm.model = "claude-sonnet-4".into();
        cfg.llm.system_prompt = "全局提示词".into();

        cfg.llm_profiles = vec![
            // Same API (inherited base_url/api_key/protocol), custom model & prompt
            LlmProfileConfig {
                id: "kids".into(),
                name: "儿童房".into(),
                enabled: true,
                protocol: None,
                base_url: String::new(),
                api_key: String::new(),
                model: "claude-haiku-4".into(),
                temperature: 0.7,
                max_tokens: 400,
                timeout_secs: 25,
                max_history_turns: 6,
                session_idle_secs: 120,
                thinking: ThinkingConfig::default(),
                system_prompt: "用温柔讲故事的口吻回答".into(),
            },
            // Different local Ollama endpoint with empty api_key (must NOT leak global key!)
            LlmProfileConfig {
                id: "local_ollama".into(),
                name: "本地模型".into(),
                enabled: true,
                protocol: Some(LlmProtocol::Openai),
                base_url: "http://10.0.0.5:11434/v1".into(),
                api_key: String::new(),
                model: "qwen2.5:7b".into(),
                temperature: 0.5,
                max_tokens: 512,
                timeout_secs: 30,
                max_history_turns: 8,
                session_idle_secs: 180,
                thinking: ThinkingConfig::default(),
                system_prompt: String::new(),
            },
        ];

        let sp_default = SpeakerConfig {
            id: "lx06".into(),
            ..Default::default()
        };
        let (pid, pname, eff) = cfg.llm_config_for_speaker(&sp_default);
        assert!(pid.is_none() && pname.is_none());
        assert_eq!(eff.model, "claude-sonnet-4");

        let sp_kids = SpeakerConfig {
            id: "oh2p".into(),
            llm_profile: "kids".into(),
            ..Default::default()
        };
        let (pid, pname, eff) = cfg.llm_config_for_speaker(&sp_kids);
        assert_eq!(pid.as_deref(), Some("kids"));
        assert_eq!(pname.as_deref(), Some("儿童房"));
        assert_eq!(eff.protocol, LlmProtocol::Anthropic);
        assert_eq!(eff.base_url, "https://api.anthropic.com/v1");
        assert_eq!(eff.api_key, "sk-global-secret");
        assert_eq!(eff.model, "claude-haiku-4");
        assert_eq!(eff.system_prompt, "用温柔讲故事的口吻回答");

        let sp_local = SpeakerConfig {
            id: "study".into(),
            llm_profile: "local_ollama".into(),
            ..Default::default()
        };
        let (_, _, eff) = cfg.llm_config_for_speaker(&sp_local);
        assert_eq!(eff.protocol, LlmProtocol::Openai);
        assert_eq!(eff.base_url, "http://10.0.0.5:11434/v1");
        assert!(eff.api_key.is_empty(), "must not leak global key to another host");
        assert_eq!(eff.model, "qwen2.5:7b");
        assert_eq!(eff.system_prompt, "全局提示词");

        // Missing profile falls back gracefully to global
        let sp_missing = SpeakerConfig {
            id: "ghost".into(),
            llm_profile: "deleted_profile".into(),
            ..Default::default()
        };
        let (pid, _, eff) = cfg.llm_config_for_speaker(&sp_missing);
        assert!(pid.is_none());
        assert_eq!(eff.model, "claude-sonnet-4");
    }
}
