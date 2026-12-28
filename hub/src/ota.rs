use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context};
use base64::Engine;
use chrono::Local;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

use crate::config::OtaConfig;

const XIAOMI_OTA_SALT: &str = "8007236f-a2d6-4847-ac83-c49395ad6d65";
const MAX_JOB_LOG_LINES: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfficialFirmwareInfo {
    pub model: String,
    pub version: String,
    pub size: u64,
    pub hash: String,
    pub link: String,
    pub filename: String,
    pub release_date: String,
    pub changelog_url: String,
    pub description: String,
    pub is_upgrade: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtaBuildInfo {
    pub id: String,
    pub model: String,
    pub version: String,
    pub source_filename: String,
    pub source_sha256: String,
    pub rootfs_size: u64,
    pub rootfs_sha256: String,
    pub kernel_file: Option<String>,
    pub kernel_size: Option<u64>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct OtaJobState {
    pub running: bool,
    pub stage: String,
    pub message: String,
    pub build_id: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub error: Option<String>,
    pub log_lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OtaToolsCheck {
    pub ready: bool,
    pub patcher_exists: bool,
    pub tools: HashMap<String, bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OtaStatusResponse {
    pub enabled: bool,
    pub patcher_dir: String,
    pub work_dir: String,
    pub ssh_password_configured: bool,
    pub tools: OtaToolsCheck,
    pub job: OtaJobState,
    pub builds: Vec<OtaBuildInfo>,
}

pub struct OtaManager {
    http: reqwest::Client,
    config_dir: PathBuf,
    repack_lock: Arc<Mutex<()>>,
    job: Arc<RwLock<OtaJobState>>,
}

impl OtaManager {
    pub fn new(http: reqwest::Client, config_path: &Path) -> Self {
        let config_dir = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            http,
            config_dir,
            repack_lock: Arc::new(Mutex::new(())),
            job: Arc::new(RwLock::new(OtaJobState::default())),
        }
    }

    pub fn resolve_patcher_dir(&self, cfg: &OtaConfig) -> PathBuf {
        let primary = resolve_rel(&self.config_dir, &cfg.patcher_dir, "../firmware/patcher");
        if primary.join("src/repack-ota.sh").is_file() {
            return primary;
        }
        // Fallback for standalone Release tarballs where firmware/patcher sits beside xiaoai-hub or config.yaml
        let local_cand = self.config_dir.join("firmware/patcher");
        if local_cand.join("src/repack-ota.sh").is_file() {
            return std::fs::canonicalize(&local_cand).unwrap_or(local_cand);
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                let exe_cand = exe_dir.join("firmware/patcher");
                if exe_cand.join("src/repack-ota.sh").is_file() {
                    return std::fs::canonicalize(&exe_cand).unwrap_or(exe_cand);
                }
            }
        }
        primary
    }

    pub fn resolve_work_dir(&self, cfg: &OtaConfig) -> PathBuf {
        resolve_rel(&self.config_dir, &cfg.work_dir, "./data/ota")
    }

    pub async fn status(&self, cfg: &OtaConfig) -> OtaStatusResponse {
        let patcher_dir = self.resolve_patcher_dir(cfg);
        let work_dir = self.resolve_work_dir(cfg);
        let tools = check_host_tools(&patcher_dir);
        let ssh_password_configured = !cfg.ssh_password.trim().is_empty()
            || patcher_dir.join(".env").is_file();
        let builds = self.list_builds(cfg).await;
        let job = self.job.read().await.clone();
        OtaStatusResponse {
            enabled: cfg.enabled,
            patcher_dir: patcher_dir.display().to_string(),
            work_dir: work_dir.display().to_string(),
            ssh_password_configured,
            tools,
            job,
            builds,
        }
    }

    pub async fn list_builds(&self, cfg: &OtaConfig) -> Vec<OtaBuildInfo> {
        let builds_root = self.resolve_work_dir(cfg).join("builds");
        let mut out = Vec::new();
        let Ok(mut rd) = fs::read_dir(&builds_root).await else {
            return out;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let meta_path = entry.path().join("meta.json");
            let Ok(text) = fs::read_to_string(&meta_path).await else {
                continue;
            };
            let Ok(info) = serde_json::from_str::<OtaBuildInfo>(&text) else {
                continue;
            };
            if entry.path().join("root-patched.squashfs").is_file() {
                out.push(info);
            }
        }
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub async fn find_build_file(
        &self,
        cfg: &OtaConfig,
        build_id: &str,
        filename: &str,
    ) -> anyhow::Result<PathBuf> {
        if !is_safe_id(build_id) {
            bail!("非法的 build_id");
        }
        if !matches!(
            filename,
            "root-patched.squashfs" | "boot.img.encrypt" | "boot.img" | "meta.json"
        ) {
            bail!("不支持下载该文件");
        }
        let p = self
            .resolve_work_dir(cfg)
            .join("builds")
            .join(build_id)
            .join(filename);
        if !p.is_file() {
            bail!("文件不存在");
        }
        Ok(p)
    }

    pub async fn delete_build(&self, cfg: &OtaConfig, build_id: &str) -> anyhow::Result<()> {
        if !is_safe_id(build_id) {
            bail!("非法的 build_id");
        }
        let dir = self.resolve_work_dir(cfg).join("builds").join(build_id);
        if dir.is_dir() {
            fs::remove_dir_all(&dir).await?;
        }
        Ok(())
    }

    pub async fn check_official(
        &self,
        model: &str,
        current_version: &str,
    ) -> anyhow::Result<OfficialFirmwareInfo> {
        let model_clean = model.trim().to_ascii_uppercase();
        if model_clean.is_empty()
            || !model_clean
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            bail!("非法的机型名称");
        }
        let ver = if current_version.trim().is_empty() {
            "1.0.0"
        } else {
            current_version.trim()
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let raw = format!(
            "channel=release&filterID=&locale=zh_CN&model={model_clean}&time={ts}&version={ver}&{XIAOMI_OTA_SALT}"
        );
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
        let sig = format!("{:x}", md5::compute(b64.as_bytes()));
        let url = format!(
            "http://api.miwifi.com/rs/grayupgrade/v2/{model_clean}?model={model_clean}&version={ver}&channel=release&filterID=&locale=zh_CN&time={ts}&s={sig}"
        );

        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .context("请求小米 OTA 接口失败")?;
        if !resp.status().is_success() {
            bail!("小米 OTA 接口返回状态 {}", resp.status());
        }
        let val: serde_json::Value = resp.json().await.context("解析小米 OTA 响应失败")?;
        let code = val.get("code").and_then(|v| v.as_str()).unwrap_or("");
        if code != "0" {
            bail!("小米 OTA 查询返回错误 code={code}");
        }
        let data = val
            .get("data")
            .ok_or_else(|| anyhow!("小米 OTA 响应缺少 data 字段"))?;
        let (info, is_upgrade) = if let Some(u) = data.get("upgradeInfo").filter(|v| v.is_object())
        {
            (u, true)
        } else if let Some(c) = data.get("currentInfo").filter(|v| v.is_object()) {
            (c, false)
        } else {
            bail!("未查询到 {model_clean} 的固件信息");
        };

        let link = info
            .get("link")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if link.is_empty() {
            bail!("官方响应未包含固件下载链接");
        }
        let filename = url::Url::parse(&link)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|mut segs| segs.next_back().map(str::to_string))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{model_clean}_ota.bin"));

        let version = info
            .get("toVersion")
            .or_else(|| info.get("version"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let version = if version.is_empty() {
            extract_version_from_filename(&filename).unwrap_or_else(|| ver.to_string())
        } else {
            version
        };

        Ok(OfficialFirmwareInfo {
            model: model_clean,
            version,
            size: info.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
            hash: info
                .get("hash")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            link,
            filename,
            release_date: info
                .get("releaseDate")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            changelog_url: info
                .get("changelogUrl")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            description: info
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            is_upgrade,
        })
    }

    pub async fn spawn_build_from_official(
        self: &Arc<Self>,
        cfg: OtaConfig,
        model: String,
        version: String,
        url_override: Option<String>,
        expected_md5: Option<String>,
        ssh_password_override: Option<String>,
    ) -> anyhow::Result<()> {
        self.set_job_stage("checking", &format!("正在获取 {} 官方固件信息...", model))
            .await;
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let res: anyhow::Result<OtaBuildInfo> = async {
                let (download_url, filename, md5_opt) = if let Some(u) = url_override
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let fname = url::Url::parse(u)
                        .ok()
                        .and_then(|parsed| {
                            parsed
                                .path_segments()
                                .and_then(|mut segs| segs.next_back().map(str::to_string))
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "firmware.bin".to_string());
                    (u.to_string(), fname, expected_md5)
                } else {
                    let info = this.check_official(&model, &version).await?;
                    this.append_log(format!(
                        "发现固件: {} {} ({:.2} MB, {})",
                        info.model,
                        info.version,
                        info.size as f64 / (1024.0 * 1024.0),
                        info.filename
                    ))
                    .await;
                    let md5 = if info.hash.is_empty() {
                        None
                    } else {
                        Some(info.hash)
                    };
                    (info.link, info.filename, md5)
                };

                let bin_path = this
                    .download_firmware(&cfg, &download_url, &filename, md5_opt.as_deref())
                    .await?;
                this.repack_bin_file(&cfg, &bin_path, ssh_password_override.as_deref())
                    .await
            }
            .await;

            this.finish_job(res).await;
        });
        Ok(())
    }

    pub async fn spawn_build_from_local(
        self: &Arc<Self>,
        cfg: OtaConfig,
        bin_path: PathBuf,
        ssh_password_override: Option<String>,
    ) -> anyhow::Result<()> {
        if !bin_path.is_file() {
            bail!("固件文件不存在: {}", bin_path.display());
        }
        let fname = bin_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("firmware.bin");
        self.set_job_stage("repacking", &format!("准备解包并重打包 {fname}..."))
            .await;
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let res = this
                .repack_bin_file(&cfg, &bin_path, ssh_password_override.as_deref())
                .await;
            this.finish_job(res).await;
        });
        Ok(())
    }

    pub async fn save_uploaded_bin(
        &self,
        cfg: &OtaConfig,
        filename: &str,
        bytes: &[u8],
    ) -> anyhow::Result<PathBuf> {
        if bytes.len() < 1024 {
            bail!("上传的固件文件过小（{} 字节）", bytes.len());
        }
        let downloads_dir = self.resolve_work_dir(cfg).join("downloads");
        fs::create_dir_all(&downloads_dir).await?;
        let sha = sha256_bytes(bytes);
        let safe_raw = sanitize_filename(filename);
        let stem = safe_raw.strip_suffix(".bin").unwrap_or(&safe_raw);
        let unique_name = format!("{}_{}.bin", stem, &sha[..12]);
        let dst = downloads_dir.join(&unique_name);
        if !dst.is_file() {
            let tmp = downloads_dir.join(format!(
                ".{}.{}.part",
                unique_name,
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::write(&tmp, bytes).await?;
            fs::rename(&tmp, &dst).await?;
        }
        Ok(dst)
    }

    /// Synchronous repack for speaker `/data/ota-hook.sh`: returns cached or freshly patched rootfs.
    pub async fn repack_sync_for_speaker(
        &self,
        cfg: &OtaConfig,
        filename: &str,
        bytes: &[u8],
    ) -> anyhow::Result<(OtaBuildInfo, PathBuf)> {
        if !cfg.enabled {
            bail!("OTA 重打包服务已在配置中禁用");
        }
        let source_sha256 = sha256_bytes(bytes);
        if let Some(hit) = self.find_cached_by_source_sha(cfg, &source_sha256).await {
            return Ok(hit);
        }

        let bin_path = self.save_uploaded_bin(cfg, filename, bytes).await?;
        self.set_job_stage(
            "repacking",
            &format!("收到音箱 OTA 升级包 {filename}，正在自动打补丁重打包..."),
        )
        .await;
        let res = self.repack_bin_file(cfg, &bin_path, None).await;
        match res {
            Ok(info) => {
                self.finish_job(Ok(info.clone())).await;
                let rootfs_path = self
                    .resolve_work_dir(cfg)
                    .join("builds")
                    .join(&info.id)
                    .join("root-patched.squashfs");
                Ok((info, rootfs_path))
            }
            Err(err) => {
                let msg = err.to_string();
                self.finish_job(Err(anyhow!("{msg}"))).await;
                Err(err)
            }
        }
    }

    async fn find_cached_by_source_sha(
        &self,
        cfg: &OtaConfig,
        source_sha256: &str,
    ) -> Option<(OtaBuildInfo, PathBuf)> {
        for existing in self.list_builds(cfg).await {
            if existing.source_sha256 == source_sha256 {
                let p = self
                    .resolve_work_dir(cfg)
                    .join("builds")
                    .join(&existing.id)
                    .join("root-patched.squashfs");
                if p.is_file() {
                    info!(
                        build_id = %existing.id,
                        model = %existing.model,
                        version = %existing.version,
                        "reusing cached patched OTA rootfs"
                    );
                    return Some((existing, p));
                }
            }
        }
        None
    }

    async fn download_firmware(
        &self,
        cfg: &OtaConfig,
        url: &str,
        filename: &str,
        expected_md5: Option<&str>,
    ) -> anyhow::Result<PathBuf> {
        let downloads_dir = self.resolve_work_dir(cfg).join("downloads");
        fs::create_dir_all(&downloads_dir).await?;
        let safe = sanitize_filename(filename);
        let dst = downloads_dir.join(if safe.ends_with(".bin") {
            safe
        } else {
            format!("{safe}.bin")
        });

        if dst.is_file() {
            if let Some(exp) = expected_md5.filter(|s| !s.is_empty()) {
                let actual = md5_file(&dst).await?;
                if actual.eq_ignore_ascii_case(exp) {
                    self.append_log(format!("复用已缓存固件: {}", dst.display()))
                        .await;
                    return Ok(dst);
                }
            } else {
                self.append_log(format!("复用已缓存固件: {}", dst.display()))
                    .await;
                return Ok(dst);
            }
        }

        self.set_job_stage("downloading", &format!("正在下载固件 {filename}..."))
            .await;
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .context("下载固件请求失败")?;
        if !resp.status().is_success() {
            bail!("下载固件失败: HTTP {}", resp.status());
        }
        let total = resp.content_length().unwrap_or(0);
        let tmp = dst.with_extension("bin.part");
        let mut file = fs::File::create(&tmp).await?;
        let mut stream = resp.bytes_stream();
        let mut received: u64 = 0;
        let mut last_pct: u64 = 0;

        while let Some(chunk) = stream.next().await {
            let data = chunk.context("读取固件下载流失败")?;
            file.write_all(&data).await?;
            received += data.len() as u64;
            if total > 0 {
                let pct = received * 100 / total;
                if pct >= last_pct + 20 || pct == 100 {
                    last_pct = pct;
                    self.append_log(format!(
                        "下载进度: {pct}% ({:.2}/{:.2} MB)",
                        received as f64 / (1024.0 * 1024.0),
                        total as f64 / (1024.0 * 1024.0)
                    ))
                    .await;
                }
            }
        }
        file.flush().await?;
        drop(file);

        if let Some(exp) = expected_md5.filter(|s| !s.is_empty()) {
            let actual = md5_file(&tmp).await?;
            if !actual.eq_ignore_ascii_case(exp) {
                let _ = fs::remove_file(&tmp).await;
                bail!("固件 MD5 校验失败 (期望 {exp}, 实际 {actual})");
            }
            self.append_log(format!("MD5 校验通过: {actual}")).await;
        }
        fs::rename(&tmp, &dst).await?;
        Ok(dst)
    }

    pub async fn repack_bin_file(
        &self,
        cfg: &OtaConfig,
        bin_path: &Path,
        ssh_password_override: Option<&str>,
    ) -> anyhow::Result<OtaBuildInfo> {
        let _guard = self.repack_lock.lock().await;
        let patcher_dir = self.resolve_patcher_dir(cfg);
        let script = patcher_dir.join("src/repack-ota.sh");
        if !script.is_file() {
            bail!("未找到打包脚本: {}", script.display());
        }

        let work_dir = self.resolve_work_dir(cfg);
        let builds_root = work_dir.join("builds");
        fs::create_dir_all(&builds_root).await?;

        let source_filename = bin_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("firmware.bin")
            .to_string();
        let source_sha256 = sha256_file(bin_path).await?;
        if ssh_password_override.is_none() {
            if let Some((cached, _)) = self.find_cached_by_source_sha(cfg, &source_sha256).await {
                return Ok(cached);
            }
        }
        let stem = bin_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("firmware");
        let build_id = format!(
            "{}_{}",
            sanitize_filename(stem),
            &source_sha256[..8]
        );
        let out_dir = builds_root.join(&build_id);
        fs::create_dir_all(&out_dir).await?;

        self.set_job_stage(
            "repacking",
            &format!("正在解包、应用补丁并重打包 {source_filename}..."),
        )
        .await;

        let mut cmd = Command::new("bash");
        cmd.arg(&script)
            .arg(bin_path)
            .arg(&out_dir)
            .current_dir(&patcher_dir)
            .env("PATH", enriched_path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Ok(exe) = std::env::current_exe() {
            cmd.env("XIAOAI_HUB_BIN", exe);
        }

        let effective_pass = ssh_password_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let s = cfg.ssh_password.trim();
                if s.is_empty() {
                    None
                } else {
                    Some(s)
                }
            });
        if let Some(pass) = effective_pass {
            cmd.env("SSH_PASSWORD", pass);
        }

        let mut child = cmd.spawn().context("启动 repack-ota.sh 失败")?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let job_out = self.job.clone();
        let h_out = tokio::spawn(async move {
            if let Some(s) = stdout {
                let mut lines = BufReader::new(s).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    push_log_line(&job_out, line).await;
                }
            }
        });
        let job_err = self.job.clone();
        let h_err = tokio::spawn(async move {
            if let Some(s) = stderr {
                let mut lines = BufReader::new(s).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    push_log_line(&job_err, format!("[stderr] {line}")).await;
                }
            }
        });

        let status = child.wait().await.context("等待 repack-ota.sh 退出失败")?;
        let _ = h_out.await;
        let _ = h_err.await;

        if !status.success() {
            bail!("repack-ota.sh 执行失败 (exit={:?})", status.code());
        }

        let rootfs_path = out_dir.join("root-patched.squashfs");
        if !rootfs_path.is_file() {
            bail!("打包脚本未生成 root-patched.squashfs");
        }
        let rootfs_size = fs::metadata(&rootfs_path).await?.len();
        let rootfs_sha256 = sha256_file(&rootfs_path).await?;

        let (kernel_file, kernel_size) = if out_dir.join("boot.img.encrypt").is_file() {
            let sz = fs::metadata(out_dir.join("boot.img.encrypt")).await?.len();
            (Some("boot.img.encrypt".to_string()), Some(sz))
        } else if out_dir.join("boot.img").is_file() {
            let sz = fs::metadata(out_dir.join("boot.img")).await?.len();
            (Some("boot.img".to_string()), Some(sz))
        } else {
            (None, None)
        };

        let (model, version) = read_build_env(&out_dir.join("build.env")).await;
        let info = OtaBuildInfo {
            id: build_id.clone(),
            model: if model.is_empty() {
                "UNKNOWN".to_string()
            } else {
                model
            },
            version: if version.is_empty() {
                extract_version_from_filename(&source_filename).unwrap_or_else(|| "unknown".into())
            } else {
                version
            },
            source_filename,
            source_sha256,
            rootfs_size,
            rootfs_sha256,
            kernel_file,
            kernel_size,
            created_at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        };

        let meta_json = serde_json::to_string_pretty(&info)?;
        fs::write(out_dir.join("meta.json"), meta_json).await?;
        info!(
            build_id = %info.id,
            model = %info.model,
            version = %info.version,
            rootfs_size = info.rootfs_size,
            "OTA repack succeeded"
        );
        Ok(info)
    }

    async fn set_job_stage(&self, stage: &str, message: &str) {
        let mut j = self.job.write().await;
        if !j.running {
            j.running = true;
            j.started_at = Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
            j.finished_at = None;
            j.error = None;
            j.build_id = None;
            j.log_lines.clear();
        }
        j.stage = stage.to_string();
        j.message = message.to_string();
        j.log_lines.push(format!("[{stage}] {message}"));
        if j.log_lines.len() > MAX_JOB_LOG_LINES {
            let excess = j.log_lines.len() - MAX_JOB_LOG_LINES;
            j.log_lines.drain(..excess);
        }
    }

    async fn append_log(&self, line: String) {
        push_log_line(&self.job, line).await;
    }

    async fn finish_job(&self, res: anyhow::Result<OtaBuildInfo>) {
        let mut j = self.job.write().await;
        j.running = false;
        j.finished_at = Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
        match res {
            Ok(info) => {
                j.stage = "done".to_string();
                j.message = format!(
                    "打包完成: {} {} ({:.2} MB)",
                    info.model,
                    info.version,
                    info.rootfs_size as f64 / (1024.0 * 1024.0)
                );
                j.build_id = Some(info.id);
                j.error = None;
            }
            Err(e) => {
                warn!(error = %e, "OTA build job failed");
                j.stage = "error".to_string();
                j.message = format!("打包失败: {e}");
                j.error = Some(e.to_string());
            }
        }
    }
}

pub fn render_speaker_ota_hook_script(public_base_url: &str, admin_token: &str) -> String {
    let base = public_base_url.trim().trim_end_matches('/');
    let fallback_endpoint = if base.is_empty() {
        "http://127.0.0.1:8080/api/ota/repack".to_string()
    } else {
        format!("{base}/api/ota/repack")
    };
    let http_port = url::Url::parse(base)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(8080);
    let token_escaped = admin_token.trim().replace('\'', "'\\''");
    format!(
        r#"#!/bin/sh
# Installed at /data/ota-hook.sh on Xiaomi LX06 / OH2P.
# Called by patched /bin/boardupgrade.sh: /data/ota-hook.sh <ota.bin> <mtd_target> <out_root_patched.squashfs>
set -eu

IN_BIN="${{1:-}}"
OUT_ROOTFS="${{3:-}}"
HUB_URL="{fallback_endpoint}"
if [ -s /tmp/xiaoai_bridge_nas ]; then
    LIVE_IP=$(awk -F: '{{print $1; exit}}' /tmp/xiaoai_bridge_nas 2>/dev/null || true)
    if [ -n "$LIVE_IP" ] && [ "$LIVE_IP" != "unset" ]; then
        HUB_URL="http://${{LIVE_IP}}:{http_port}/api/ota/repack"
    fi
fi
ADMIN_TOKEN='{token_escaped}'
HDR_FILE="/tmp/ota-repack.hdr"
TMP_OUT="${{OUT_ROOTFS}}.part"

[ -f "$IN_BIN" ] || {{ echo "missing input bin: $IN_BIN" >&2; exit 1; }}
[ -n "$OUT_ROOTFS" ] || {{ echo "missing output path" >&2; exit 1; }}

rm -f "$HDR_FILE" "$TMP_OUT" /tmp/system_upgrade/*.part 2>/dev/null || true
sync
echo 3 >/proc/sys/vm/drop_caches 2>/dev/null || true
if [ -n "$ADMIN_TOKEN" ]; then
    /usr/bin/curl -fsS --max-time 360 -D "$HDR_FILE" \
        -H "X-Admin-Token: $ADMIN_TOKEN" \
        -H "Content-Type: application/octet-stream" \
        --data-binary "@$IN_BIN" \
        -o "$TMP_OUT" \
        "$HUB_URL?filename=$(basename "$IN_BIN")"
else
    /usr/bin/curl -fsS --max-time 360 -D "$HDR_FILE" \
        -H "Content-Type: application/octet-stream" \
        --data-binary "@$IN_BIN" \
        -o "$TMP_OUT" \
        "$HUB_URL?filename=$(basename "$IN_BIN")"
fi

EXPECTED=$(awk -F': ' 'tolower($1)=="x-ota-sha256"{{gsub(/\r/,"",$2); print tolower($2); exit}}' "$HDR_FILE")
[ -n "$EXPECTED" ] || {{ echo "missing X-OTA-SHA256 header" >&2; rm -f "$TMP_OUT"; exit 1; }}
ACTUAL=$(/usr/bin/sha256sum "$TMP_OUT" | awk '{{print tolower($1)}}')
if [ "$ACTUAL" != "$EXPECTED" ]; then
    echo "sha256 mismatch: expected=$EXPECTED actual=$ACTUAL" >&2
    rm -f "$TMP_OUT"
    exit 1
fi

mv -f "$TMP_OUT" "$OUT_ROOTFS"
rm -f "$HDR_FILE"
"#
    )
}

async fn push_log_line(job: &Arc<RwLock<OtaJobState>>, line: String) {
    // Take only the last segment after '\r' so mksquashfs/unsquashfs progress bars stay readable.
    let cleaned = line.rsplit('\r').next().unwrap_or("").trim_end().to_string();
    if cleaned.is_empty() {
        return;
    }
    let mut j = job.write().await;
    j.log_lines.push(cleaned);
    if j.log_lines.len() > MAX_JOB_LOG_LINES {
        let excess = j.log_lines.len() - MAX_JOB_LOG_LINES;
        j.log_lines.drain(..excess);
    }
}

fn resolve_rel(base: &Path, raw: &str, default_val: &str) -> PathBuf {
    let val = if raw.trim().is_empty() {
        default_val
    } else {
        raw.trim()
    };
    let p = PathBuf::from(val);
    let joined = if p.is_absolute() { p } else { base.join(p) };
    std::fs::canonicalize(&joined).unwrap_or(joined)
}

fn enriched_path() -> String {
    let cur = std::env::var("PATH").unwrap_or_default();
    let extras = [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
        "/usr/bin",
        "/bin",
    ];
    let mut parts: Vec<&str> = cur.split(':').filter(|s| !s.is_empty()).collect();
    for e in extras {
        if !parts.contains(&e) {
            parts.push(e);
        }
    }
    parts.join(":")
}

fn has_tool(name: &str) -> bool {
    for dir in enriched_path().split(':') {
        let p = Path::new(dir).join(name);
        if p.is_file() {
            return true;
        }
    }
    false
}

fn check_host_tools(patcher_dir: &Path) -> OtaToolsCheck {
    let required = ["unsquashfs", "mksquashfs", "patch"];
    let mut tools = HashMap::new();
    let mut all_ok = true;
    for t in required {
        let ok = has_tool(t);
        if !ok {
            all_ok = false;
        }
        tools.insert(t.to_string(), ok);
    }
    let patcher_exists = patcher_dir.join("src/repack-ota.sh").is_file();
    OtaToolsCheck {
        ready: all_ok && patcher_exists,
        patcher_exists,
        tools,
    }
}

fn is_safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("firmware.bin");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') {
        "firmware.bin".to_string()
    } else {
        cleaned
    }
}

fn extract_version_from_filename(name: &str) -> Option<String> {
    let stem = name.strip_suffix(".bin").unwrap_or(name);
    let last = stem.rsplit('_').next()?;
    if last.chars().next()?.is_ascii_digit() && last.contains('.') {
        Some(last.to_string())
    } else {
        None
    }
}

async fn read_build_env(path: &Path) -> (String, String) {
    let Ok(text) = fs::read_to_string(path).await else {
        return (String::new(), String::new());
    };
    let mut model = String::new();
    let mut version = String::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("MODEL=") {
            model = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("VERSION=") {
            version = v.trim().to_string();
        }
    }
    (model, version)
}

async fn md5_file(path: &Path) -> anyhow::Result<String> {
    use tokio::io::AsyncReadExt;
    let mut f = fs::File::open(path).await?;
    let mut ctx = md5::Context::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        ctx.consume(&buf[..n]);
    }
    Ok(format!("{:x}", ctx.compute()))
}

async fn sha256_file(path: &Path) -> anyhow::Result<String> {
    use tokio::io::AsyncReadExt;
    let mut f = fs::File::open(path).await?;
    let mut hasher = Sha256State::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

/// Self-contained streaming RFC 6234 SHA-256 (zero extra crate dependencies, constant 64 KB RAM).
pub fn sha256_bytes(data: &[u8]) -> String {
    let mut st = Sha256State::new();
    st.update(data);
    st.finalize_hex()
}

struct Sha256State {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256State {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(h: &mut [u32; 8], chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            Self::compress(&mut self.h, &self.buf);
            self.buf_len = 0;
            data = &data[need..];
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let arr: &[u8; 64] = chunk.try_into().unwrap();
            Self::compress(&mut self.h, arr);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            Self::compress(&mut self.h, &self.buf);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress(&mut self.h, &self.buf);

        let mut hex = String::with_capacity(64);
        for word in self.h {
            hex.push_str(&format!("{word:08x}"));
        }
        hex
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Multi-block streaming boundary check (>128 bytes)
        let mut st = Sha256State::new();
        st.update(&[b'a'; 50]);
        st.update(&[b'a'; 50]);
        st.update(&[b'a'; 50]);
        assert_eq!(st.finalize_hex(), sha256_bytes(&[b'a'; 150]));
    }

    #[test]
    fn extracts_version_from_xiaomi_bin_name() {
        assert_eq!(
            extract_version_from_filename("mico_all_e51e9b43e_1.94.41.bin").as_deref(),
            Some("1.94.41")
        );
        assert_eq!(
            extract_version_from_filename("mico_all_3c21565bd_1.62.41.bin").as_deref(),
            Some("1.62.41")
        );
    }

    #[test]
    fn renders_safe_hook_script() {
        let s = render_speaker_ota_hook_script("http://10.0.0.8:8080/", "");
        assert!(s.contains("http://10.0.0.8:8080/api/ota/repack"));
        assert!(s.contains("sha256sum"));
        assert!(s.contains("x-ota-sha256"));
    }
}
