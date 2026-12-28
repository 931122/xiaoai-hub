//! Pure-Rust Xiaomi firmware toolkit built directly into `xiaoai-hub`:
//! - `fw extract`: verify & unpack Xiaomi HDR1/HDR2 `.bin` firmware images (replaces extract.py)
//! - `fw ssh-password`: parse `.env`, compute standard MD5-crypt (`$1$`), render/verify `/etc/shadow` (replaces ssh-password.mjs & openssl CLI)
//! - `fw download`: fetch latest official LX06/OH2P firmware via public Xiaomi OTA API (replaces ota.ts)
//! - `fw repack`: invoke `firmware/patcher/src/repack-ota.sh` using this exact binary as `XIAOAI_HUB_BIN`

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};

use crate::ota::OtaManager;

const DEFAULT_SSH_PASSWORD: &str = "open-xiaoai";
const SSH_SALT: &str = "openxiao";
const CRYPT_B64: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

#[derive(Debug, Args)]
pub struct FwArgs {
    #[command(subcommand)]
    pub action: FwCommand,
}

#[derive(Debug, Subcommand)]
pub enum FwCommand {
    /// Verify and extract a Xiaomi HDR1/HDR2 firmware .bin image
    Extract {
        /// Path to input Xiaomi firmware .bin file
        input: PathBuf,
        /// Destination directory to extract segments (omit to verify only)
        #[arg(short = 'd', long = "dest")]
        dest: Option<PathBuf>,
        /// Ignore filename MD5 suffix mismatch (still verifies magic, signature length, and CRC32)
        #[arg(short = 'i', long = "ignore-hash")]
        ignore_hash: bool,
    },
    /// Manage SSH password hashing, patch rendering, and /etc/shadow verification
    SshPassword {
        #[command(subcommand)]
        action: SshPasswordCmd,
    },
    /// Download official Xiaomi firmware .bin without Mi account login
    Download {
        /// Hardware model (LX06 or OH2P)
        #[arg(short = 'm', long = "model")]
        model: String,
        /// Current version hint used for OTA query (default 1.0.0 fetches latest release)
        #[arg(long = "version", default_value = "1.0.0")]
        version: String,
        /// Output directory for downloaded .bin, .model, and .version
        #[arg(short = 'o', long = "out-dir", default_value = "assets")]
        out_dir: PathBuf,
    },
    /// Unpack, patch, and repack a Xiaomi OTA .bin into root-patched.squashfs
    Repack {
        /// Path to input Xiaomi firmware .bin file
        input: PathBuf,
        /// Optional custom output directory (defaults to firmware/patcher/assets/<stem>)
        output_dir: Option<PathBuf>,
        /// Path to firmware/patcher directory (auto-detected if omitted)
        #[arg(long = "patcher-dir")]
        patcher_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SshPasswordCmd {
    /// Replace {SSH_PASSWORD} placeholders in a patch file and write to stdout
    Render {
        /// Path to unified diff patch file
        file: PathBuf,
        /// Path to .env file (default: ./.env)
        #[arg(long = "env-file")]
        env_file: Option<PathBuf>,
    },
    /// Verify /etc/shadow (read from stdin) contains the expected root MD5-crypt hash
    Verify {
        /// Path to .env file (default: ./.env)
        #[arg(long = "env-file")]
        env_file: Option<PathBuf>,
    },
    /// Print resolved plaintext SSH password to stdout (for deploy scripts)
    Get {
        /// Path to .env file (default: ./.env)
        #[arg(long = "env-file")]
        env_file: Option<PathBuf>,
    },
}

pub async fn run_cli(args: FwArgs) -> Result<()> {
    match args.action {
        FwCommand::Extract {
            input,
            dest,
            ignore_hash,
        } => {
            let summary = extract_firmware(&input, dest.as_deref(), ignore_hash)?;
            eprintln!(
                "[OK] Verified Xiaomi firmware: magic={:#x} crc32={:#010x} md5={} segments={}",
                summary.magic,
                summary.crc32,
                summary.md5,
                summary.segments.join(", ")
            );
            Ok(())
        }
        FwCommand::SshPassword { action } => run_ssh_password_cmd(action),
        FwCommand::Download {
            model,
            version,
            out_dir,
        } => run_download_cmd(&model, &version, &out_dir).await,
        FwCommand::Repack {
            input,
            output_dir,
            patcher_dir,
        } => run_repack_cmd(&input, output_dir.as_deref(), patcher_dir.as_deref()),
    }
}

fn default_env_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    PathBuf::from(".env")
}

fn run_ssh_password_cmd(action: SshPasswordCmd) -> Result<()> {
    match action {
        SshPasswordCmd::Render { file, env_file } => {
            let env_path = default_env_path(env_file.as_deref());
            let hash = resolve_ssh_password_hash(Some(&env_path), std::env::var("SSH_PASSWORD").ok().as_deref())?;
            let patch = std::fs::read_to_string(&file)
                .with_context(|| format!("无法读取补丁文件: {}", file.display()))?;
            let rendered = patch.replace("{SSH_PASSWORD}", &hash);
            io::stdout().write_all(rendered.as_bytes())?;
            Ok(())
        }
        SshPasswordCmd::Verify { env_file } => {
            let env_path = default_env_path(env_file.as_deref());
            let hash = resolve_ssh_password_hash(Some(&env_path), std::env::var("SSH_PASSWORD").ok().as_deref())?;
            let mut shadow = String::new();
            io::stdin().read_to_string(&mut shadow)?;
            verify_shadow_hash(&shadow, &hash)
        }
        SshPasswordCmd::Get { env_file } => {
            let env_path = default_env_path(env_file.as_deref());
            let pw = resolve_ssh_password(Some(&env_path), std::env::var("SSH_PASSWORD").ok().as_deref(), false)?;
            io::stdout().write_all(pw.as_bytes())?;
            Ok(())
        }
    }
}

async fn run_download_cmd(model: &str, version: &str, out_dir: &Path) -> Result<()> {
    let model_upper = model.trim().to_ascii_uppercase();
    if !matches!(model_upper.as_str(), "LX06" | "OH2P") {
        bail!("暂不支持机型 {model_upper}，仅支持 LX06 / OH2P");
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let ota = OtaManager::new(http.clone(), Path::new("."));
    let info = ota.check_official(&model_upper, version).await?;
    eprintln!(
        "发现官方固件: 机型={} 版本={} 大小={:.2} MB 文件={} MD5={}",
        info.model,
        info.version,
        info.size as f64 / (1024.0 * 1024.0),
        info.filename,
        info.hash
    );

    std::fs::create_dir_all(out_dir)?;
    let dst = out_dir.join(&info.filename);
    let mut need_download = true;
    if dst.is_file() && !info.hash.is_empty() {
        let existing = md5_file_sync(&dst)?;
        if existing.eq_ignore_ascii_case(&info.hash) {
            eprintln!("复用已存在固件: {}", dst.display());
            need_download = false;
        }
    }
    if need_download {
        eprintln!("开始下载: {}", info.link);
        let resp = http
            .get(&info.link)
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .context("下载固件请求失败")?;
        if !resp.status().is_success() {
            bail!("下载固件失败: HTTP {}", resp.status());
        }
        let bytes = resp.bytes().await.context("读取固件下载响应失败")?;
        let tmp = dst.with_extension("bin.part");
        std::fs::write(&tmp, &bytes)?;
        if !info.hash.is_empty() {
            let actual = format!("{:x}", md5::compute(&bytes));
            if !actual.eq_ignore_ascii_case(&info.hash) {
                let _ = std::fs::remove_file(&tmp);
                bail!("MD5 校验失败: 期望 {} 实际 {}", info.hash, actual);
            }
        }
        std::fs::rename(&tmp, &dst)?;
        eprintln!("下载完成: {}", dst.display());
    }

    std::fs::write(out_dir.join(".model"), &model_upper)?;
    std::fs::write(out_dir.join(".version"), &info.version)?;
    println!("{}", dst.display());
    Ok(())
}

fn find_patcher_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if p.join("src/repack-ota.sh").is_file() {
            return Ok(p.to_path_buf());
        }
        bail!("指定目录缺少 src/repack-ota.sh: {}", p.display());
    }
    let candidates = [
        PathBuf::from("firmware/patcher"),
        PathBuf::from("../firmware/patcher"),
        PathBuf::from("."),
    ];
    for c in candidates {
        if c.join("src/repack-ota.sh").is_file() {
            return Ok(std::fs::canonicalize(&c).unwrap_or(c));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(5) {
            let cand = ancestor.join("firmware/patcher");
            if cand.join("src/repack-ota.sh").is_file() {
                return Ok(cand);
            }
        }
    }
    bail!("未找到 firmware/patcher 目录，请通过 --patcher-dir 指定");
}

fn run_repack_cmd(
    input: &Path,
    output_dir: Option<&Path>,
    patcher_dir: Option<&Path>,
) -> Result<()> {
    let input_abs = std::fs::canonicalize(input)
        .with_context(|| format!("找不到输入固件文件: {}", input.display()))?;
    let pdir = find_patcher_dir(patcher_dir)?;
    let script = pdir.join("src/repack-ota.sh");
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;

    let mut cmd = Command::new("bash");
    cmd.arg(&script)
        .arg(&input_abs)
        .current_dir(&pdir)
        .env("XIAOAI_HUB_BIN", &exe);
    if let Some(out) = output_dir {
        let out_abs = if out.is_absolute() {
            out.to_path_buf()
        } else {
            std::env::current_dir()?.join(out)
        };
        cmd.arg(out_abs);
    }
    let status = cmd.status().context("执行 repack-ota.sh 失败")?;
    if !status.success() {
        bail!("repack-ota.sh 退出码异常: {:?}", status.code());
    }
    Ok(())
}

// ============================================================================
// SSH Password resolution + pure-Rust standard MD5-crypt ($1$)
// ============================================================================

pub fn resolve_ssh_password(
    env_file: Option<&Path>,
    env_override: Option<&str>,
    warn_on_default: bool,
) -> Result<String> {
    let mut password = env_override.map(str::to_string);
    if password.is_none() {
        if let Some(path) = env_file {
            match std::fs::read(path) {
                Ok(raw) => {
                    let parsed = parse_dotenv_bytes(&raw)?;
                    password = parsed.get("SSH_PASSWORD").cloned();
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => bail!("无法读取 .env，请确认它是 UTF-8 文本文件"),
            }
        }
    }
    let password = match password {
        Some(p) => p,
        None => {
            if warn_on_default {
                eprintln!("未设置 SSH_PASSWORD，将使用公开的默认密码。");
            }
            DEFAULT_SSH_PASSWORD.to_string()
        }
    };
    validate_ssh_password(&password)?;
    Ok(password)
}

pub fn resolve_ssh_password_hash(
    env_file: Option<&Path>,
    env_override: Option<&str>,
) -> Result<String> {
    let pw = resolve_ssh_password(env_file, env_override, true)?;
    let hash = md5_crypt(&pw, SSH_SALT);
    if !is_valid_md5_crypt_hash(&hash, SSH_SALT) {
        bail!("无法生成 SSH 密码哈希");
    }
    Ok(hash)
}

pub fn validate_ssh_password(password: &str) -> Result<()> {
    if password.is_empty() || password.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        bail!("SSH_PASSWORD 不能为空或包含换行符、NUL");
    }
    if password.len() > 256 {
        bail!("SSH_PASSWORD 不能超过 256 字节");
    }
    Ok(())
}

pub fn verify_shadow_hash(shadow_content: &str, expected_hash: &str) -> Result<()> {
    let roots: Vec<&str> = shadow_content
        .lines()
        .filter(|line| line.starts_with("root:"))
        .collect();
    if roots.len() != 1 || roots[0].split(':').nth(1) != Some(expected_hash) {
        bail!("/etc/shadow 中的 root 密码与 SSH_PASSWORD 配置不一致");
    }
    Ok(())
}

fn parse_dotenv_bytes(raw: &[u8]) -> Result<HashMap<String, String>> {
    if raw.contains(&0) {
        bail!("无法读取 .env，请确认它是 UTF-8 文本文件");
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| anyhow!("无法读取 .env，请确认它是 UTF-8 文本文件"))?;
    Ok(parse_dotenv(text))
}

/// Parse a `.env` file with Node `util.parseEnv` compatible semantics
/// (UTF-8 BOM, CRLF, optional `export`, single/double quotes, unquoted `#` comments).
pub fn parse_dotenv(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let content = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    for raw_line in content.lines() {
        let mut line = raw_line.trim_end_matches('\r').trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export") {
            if rest.starts_with(|c: char| c.is_ascii_whitespace()) {
                line = rest.trim_start();
            }
        }
        let Some((key_raw, val_raw)) = line.split_once('=') else {
            continue;
        };
        let key = key_raw.trim();
        if key.is_empty() {
            continue;
        }
        let val_trimmed = val_raw.trim_start();
        let value = if let Some(rest) = val_trimmed.strip_prefix('"') {
            parse_double_quoted(rest)
        } else if let Some(rest) = val_trimmed.strip_prefix('\'') {
            match rest.find('\'') {
                Some(idx) => rest[..idx].to_string(),
                None => rest.to_string(),
            }
        } else {
            let cut = val_trimmed.find('#').unwrap_or(val_trimmed.len());
            val_trimmed[..cut].trim().to_string()
        };
        map.insert(key.to_string(), value);
    }
    map
}

fn parse_double_quoted(rest: &str) -> String {
    let mut out = String::with_capacity(rest.len());
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            other => out.push(other),
        }
    }
    out
}

fn is_valid_md5_crypt_hash(hash: &str, salt: &str) -> bool {
    let prefix = format!("$1${salt}$");
    let Some(body) = hash.strip_prefix(&prefix) else {
        return false;
    };
    body.len() == 22 && body.bytes().all(|b| CRYPT_B64.contains(&b))
}

/// Pure-Rust standard MD5-crypt (`$1$<salt>$<22-char-hash>`), byte-for-byte identical
/// to `openssl passwd -1 -salt <salt>` and glibc `crypt(3)`.
pub fn md5_crypt(password: &str, salt: &str) -> String {
    let salt_clean = salt.split('$').next().unwrap_or("");
    let salt_bytes = &salt_clean.as_bytes()[..salt_clean.len().min(8)];
    let pw = password.as_bytes();

    // Alternate digest: MD5(password + salt + password)
    let mut alt_ctx = md5::Context::new();
    alt_ctx.consume(pw);
    alt_ctx.consume(salt_bytes);
    alt_ctx.consume(pw);
    let alt = alt_ctx.compute().0;

    // Initial digest: MD5(password + "$1$" + salt + ...)
    let mut ctx = md5::Context::new();
    ctx.consume(pw);
    ctx.consume(b"$1$");
    ctx.consume(salt_bytes);

    let mut remaining = pw.len();
    while remaining > 16 {
        ctx.consume(alt);
        remaining -= 16;
    }
    ctx.consume(&alt[..remaining]);

    let mut i = pw.len();
    while i != 0 {
        if (i & 1) != 0 {
            ctx.consume([0u8]);
        } else {
            ctx.consume([pw[0]]);
        }
        i >>= 1;
    }

    let mut digest = ctx.compute().0;

    // 1000 rounds of MD5 mixing
    for round in 0..1000usize {
        let mut r = md5::Context::new();
        if (round & 1) != 0 {
            r.consume(pw);
        } else {
            r.consume(digest);
        }
        if (round % 3) != 0 {
            r.consume(salt_bytes);
        }
        if (round % 7) != 0 {
            r.consume(pw);
        }
        if (round & 1) != 0 {
            r.consume(digest);
        } else {
            r.consume(pw);
        }
        digest = r.compute().0;
    }

    let mut encoded = String::with_capacity(22);
    encode_crypt_24(&mut encoded, digest[0], digest[6], digest[12], 4);
    encode_crypt_24(&mut encoded, digest[1], digest[7], digest[13], 4);
    encode_crypt_24(&mut encoded, digest[2], digest[8], digest[14], 4);
    encode_crypt_24(&mut encoded, digest[3], digest[9], digest[15], 4);
    encode_crypt_24(&mut encoded, digest[4], digest[10], digest[5], 4);
    encode_crypt_24(&mut encoded, 0, 0, digest[11], 2);

    let salt_str = std::str::from_utf8(salt_bytes).unwrap_or("");
    format!("$1${salt_str}${encoded}")
}

fn encode_crypt_24(out: &mut String, b2: u8, b1: u8, b0: u8, n: usize) {
    let mut v: u32 = ((b2 as u32) << 16) | ((b1 as u32) << 8) | (b0 as u32);
    for _ in 0..n {
        out.push(CRYPT_B64[(v & 0x3f) as usize] as char);
        v >>= 6;
    }
}

// ============================================================================
// Xiaomi HDR1 / HDR2 firmware verifier & extractor (replaces extract.py)
// ============================================================================

#[derive(Debug, Clone)]
pub struct FirmwareSummary {
    pub magic: u32,
    pub crc32: u32,
    pub md5: String,
    pub segments: Vec<String>,
}

const HDR1_MAGIC: u32 = 0x3152_4448; // "HDR1" LE
const HDR2_MAGIC: u32 = 0x3252_4448; // "HDR2" LE
const IMAGE_HEADER_SIZE: usize = 48;
const SEGMENT_HEADER_SIZE: usize = 48;

pub fn extract_firmware(
    input: &Path,
    dest: Option<&Path>,
    ignore_hash: bool,
) -> Result<FirmwareSummary> {
    let data = std::fs::read(input)
        .with_context(|| format!("读取固件文件失败: {}", input.display()))?;
    if data.len() < IMAGE_HEADER_SIZE {
        bail!("固件文件过小 ({} 字节)", data.len());
    }

    let magic = read_u32_le(&data, 0);
    if magic != HDR1_MAGIC && magic != HDR2_MAGIC {
        bail!("无效的 Xiaomi 固件魔数: {magic:#010x}");
    }
    let signature_offset = read_u32_le(&data, 4) as usize;
    let crc32_checksum = read_u32_le(&data, 8);
    let mut segment_offsets = [0u32; 8];
    for (idx, slot) in segment_offsets.iter_mut().enumerate() {
        *slot = read_u32_le(&data, 16 + idx * 4);
    }

    // Verify signature length field (16-byte little-endian integer at signature_offset)
    if signature_offset + 16 > data.len() {
        bail!("签名偏移越界: {signature_offset:#x}");
    }
    let sig_len_lo = u64::from_le_bytes(data[signature_offset..signature_offset + 8].try_into()?);
    let sig_len_hi =
        u64::from_le_bytes(data[signature_offset + 8..signature_offset + 16].try_into()?);
    if sig_len_hi != 0 {
        bail!("非法签名长度");
    }
    let actual_sig_len = (data.len() - (signature_offset + 16)) as u64;
    if actual_sig_len != sig_len_lo {
        bail!(
            "固件签名长度不匹配: 声明 {sig_len_lo} 字节, 实际 {actual_sig_len} 字节"
        );
    }

    // Verify Xiaomi inverted IEEE CRC32 over data[12..]
    let computed_crc = !ieee_crc32(&data[12..]);
    if computed_crc != crc32_checksum {
        bail!(
            "固件 CRC32 校验失败: 头部 {crc32_checksum:#010x}, 实际 {computed_crc:#010x}"
        );
    }

    // Verify MD5 (optional filename hash suffix check unless ignore_hash is set)
    let md5_hex = format!("{:x}", md5::compute(&data));
    if !ignore_hash {
        if let Some(fname) = input.file_name().and_then(|s| s.to_str()) {
            let parts: Vec<&str> = fname.split('_').collect();
            if parts.len() >= 2 {
                let filename_hash = parts[parts.len() - 2];
                if !filename_hash.is_empty() && !md5_hex.ends_with(filename_hash) {
                    bail!(
                        "固件文件名哈希不匹配: 期望后缀 {filename_hash}, 实际 MD5 {md5_hex}"
                    );
                }
            }
        }
    }

    if let Some(dir) = dest {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("创建解包目录失败: {}", dir.display()))?;
    }

    let mut segments = Vec::new();
    for &addr_u32 in &segment_offsets {
        if addr_u32 == 0 {
            continue;
        }
        let addr = addr_u32 as usize;
        if addr + SEGMENT_HEADER_SIZE > data.len() {
            bail!("分段头偏移越界: {addr:#x}");
        }
        let seg_len = read_u32_le(&data, addr + 8) as usize;
        let name_bytes = &data[addr + 16..addr + 48];
        let name_end = name_bytes.iter().position(|&b| b == 0).unwrap_or(32);
        let seg_name = std::str::from_utf8(&name_bytes[..name_end])
            .context("分段名不是有效 UTF-8")?
            .to_string();
        if seg_name.is_empty()
            || seg_name.contains('/')
            || seg_name.contains('\\')
            || seg_name.contains("..")
        {
            bail!("非法分段文件名: {seg_name:?}");
        }

        let payload_start = addr + SEGMENT_HEADER_SIZE;
        let payload_end = payload_start
            .checked_add(seg_len)
            .ok_or_else(|| anyhow!("分段长度溢出"))?;
        if payload_end > data.len() {
            bail!(
                "分段 {seg_name} 数据越界 (offset={payload_start:#x}, len={seg_len})"
            );
        }

        if let Some(dir) = dest {
            let out_path = dir.join(&seg_name);
            std::fs::write(&out_path, &data[payload_start..payload_end])
                .with_context(|| format!("写入分段失败: {}", out_path.display()))?;
            eprintln!("extracting segment: {seg_name} ({seg_len} bytes)");
        }
        segments.push(seg_name);
    }

    Ok(FirmwareSummary {
        magic,
        crc32: crc32_checksum,
        md5: md5_hex,
        segments,
    })
}

fn read_u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

/// Standard IEEE 802.3 CRC-32 (polynomial 0xEDB88320, identical to Python `binascii.crc32`).
pub fn ieee_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn md5_file_sync(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut ctx = md5::Context::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.consume(&buf[..n]);
    }
    Ok(format!("{:x}", ctx.compute()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "xiaoai_fw_test_{}_{}_{}",
            prefix,
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn md5_crypt_matches_openssl_reference_vectors() {
        // Exact bit-for-bit vectors verified against `openssl passwd -1`
        assert_eq!(
            md5_crypt("open-xiaoai", "openxiao"),
            "$1$openxiao$olOShRzdaUu0GXUIIExu//"
        );
        assert_eq!(
            md5_crypt("Hello world!", "12345678"),
            "$1$12345678$2PB9bKzcmmTSPe9wORyDk/"
        );
        assert_eq!(
            md5_crypt("test # $HOME & |", "openxiao"),
            "$1$openxiao$BinVHqs44VaLApoucYyPM/"
        );
        // Verify format & determinism for special characters and 256-byte password
        for pw in [
            "open-xiaoai",
            "test # $HOME & |",
            "from-file",
            "from-env",
            &"a".repeat(256),
        ] {
            let h = md5_crypt(pw, SSH_SALT);
            assert!(is_valid_md5_crypt_hash(&h, SSH_SALT), "invalid hash for {pw}: {h}");
            // If openssl is available on host, assert byte-for-byte parity!
            if let Ok(mut child) = Command::new("openssl")
                .args(["passwd", "-1", "-salt", SSH_SALT, "-stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = writeln!(stdin, "{pw}");
                }
                if let Ok(out) = child.wait_with_output() {
                    if out.status.success() {
                        let expected = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        assert_eq!(h, expected, "md5_crypt mismatch vs openssl for {pw:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn ssh_password_dotenv_and_validation_cases() {
        let dir = unique_temp_dir("dotenv");

        // 1. UTF-8 BOM + CRLF + quoted special chars
        let env_path = dir.join(".env");
        let special = "test # $HOME & |";
        std::fs::write(&env_path, format!("\u{FEFF}SSH_PASSWORD=\"{special}\"\r\n")).unwrap();
        assert_eq!(resolve_ssh_password(Some(&env_path), None, false).unwrap(), special);

        // 2. Environment variable takes precedence over .env
        std::fs::write(&env_path, "SSH_PASSWORD=from-file\n").unwrap();
        assert_eq!(
            resolve_ssh_password(Some(&env_path), Some("from-env"), false).unwrap(),
            "from-env"
        );

        // 3. Container without .env uses env var
        let missing = dir.join("missing.env");
        assert_eq!(
            resolve_ssh_password(Some(&missing), Some("from-env"), false).unwrap(),
            "from-env"
        );

        // 4. Missing .env & env var falls back to default password
        assert_eq!(
            resolve_ssh_password(Some(&missing), None, false).unwrap(),
            "open-xiaoai"
        );

        // 5. Explicit empty password errors
        std::fs::write(&env_path, "SSH_PASSWORD=\n").unwrap();
        assert!(resolve_ssh_password(Some(&env_path), None, false).is_err());
        assert!(resolve_ssh_password(Some(&missing), Some(""), false).is_err());

        // 6. Password > 256 bytes errors
        let too_long = "a".repeat(257);
        std::fs::write(&env_path, format!("SSH_PASSWORD={too_long}\n")).unwrap();
        assert!(resolve_ssh_password(Some(&env_path), None, false).is_err());

        // 7. Invalid encoding (UTF-16LE) must NOT fall back to default
        let utf16: Vec<u8> = "SSH_PASSWORD=from-file\r\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        std::fs::write(&env_path, utf16).unwrap();
        let err = resolve_ssh_password(Some(&env_path), None, false).unwrap_err();
        assert!(err.to_string().contains("UTF-8"));

        // 8. Shadow verification fails if root password wasn't updated
        let h = md5_crypt("from-env", SSH_SALT);
        assert!(verify_shadow_hash("root:!:0:0:99999:7:::\n", &h).is_err());
        assert!(verify_shadow_hash(&format!("root:{h}:0:0:99999:7:::\n"), &h).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hdr1_firmware_verify_and_extract_roundtrip() {
        let dir = unique_temp_dir("hdr1");
        let seg1_name = b"mico_version";
        let seg1_data = b"option HARDWARE 'LX06'\noption ROM '1.94.41'\n";
        let seg2_name = b"root.squashfs";
        let seg2_data = b"hsqs_dummy_payload_1234567890";

        let seg1_off: usize = IMAGE_HEADER_SIZE;
        let seg2_off: usize = seg1_off + SEGMENT_HEADER_SIZE + seg1_data.len();
        let sig_off: usize = seg2_off + SEGMENT_HEADER_SIZE + seg2_data.len();
        let fake_sig = vec![0xABu8; 32];

        let mut img = vec![0u8; sig_off + 16 + fake_sig.len()];
        // Header
        img[0..4].copy_from_slice(&HDR1_MAGIC.to_le_bytes());
        img[4..8].copy_from_slice(&(sig_off as u32).to_le_bytes());
        img[16..20].copy_from_slice(&(seg1_off as u32).to_le_bytes());
        img[20..24].copy_from_slice(&(seg2_off as u32).to_le_bytes());

        // Segment 1
        img[seg1_off + 8..seg1_off + 12].copy_from_slice(&(seg1_data.len() as u32).to_le_bytes());
        img[seg1_off + 16..seg1_off + 16 + seg1_name.len()].copy_from_slice(seg1_name);
        img[seg1_off + 48..seg1_off + 48 + seg1_data.len()].copy_from_slice(seg1_data);

        // Segment 2
        img[seg2_off + 8..seg2_off + 12].copy_from_slice(&(seg2_data.len() as u32).to_le_bytes());
        img[seg2_off + 16..seg2_off + 16 + seg2_name.len()].copy_from_slice(seg2_name);
        img[seg2_off + 48..seg2_off + 48 + seg2_data.len()].copy_from_slice(seg2_data);

        // Signature block
        img[sig_off..sig_off + 8].copy_from_slice(&(fake_sig.len() as u64).to_le_bytes());
        img[sig_off + 16..].copy_from_slice(&fake_sig);

        // CRC32 over data[12..], inverted
        let crc = !ieee_crc32(&img[12..]);
        img[8..12].copy_from_slice(&crc.to_le_bytes());

        let md5_hex = format!("{:x}", md5::compute(&img));
        let suffix = &md5_hex[md5_hex.len() - 9..];
        let bin_path = dir.join(format!("mico_all_{suffix}_1.94.41.bin"));
        std::fs::write(&bin_path, &img).unwrap();

        let out_dir = dir.join("extracted");
        let summary = extract_firmware(&bin_path, Some(&out_dir), false).unwrap();
        assert_eq!(summary.magic, HDR1_MAGIC);
        assert_eq!(summary.crc32, crc);
        assert_eq!(summary.md5, md5_hex);
        assert_eq!(summary.segments, vec!["mico_version", "root.squashfs"]);
        assert_eq!(std::fs::read(out_dir.join("mico_version")).unwrap(), seg1_data);
        assert_eq!(std::fs::read(out_dir.join("root.squashfs")).unwrap(), seg2_data);

        // Corrupt a byte -> CRC must reject
        img[seg1_off + 48] ^= 0xFF;
        let bad_bin = dir.join("bad.bin");
        std::fs::write(&bad_bin, &img).unwrap();
        assert!(extract_firmware(&bad_bin, None, true).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_ui_has_script_and_no_emojis() {
        let html = include_str!("../web/index.html");
        assert!(html.contains("<script>") && html.contains("</script>"));
        let has_emoji = html.chars().any(|c| {
            let cp = c as u32;
            (0x1F300..=0x1FAFF).contains(&cp) || (0x2600..=0x27BF).contains(&cp)
        });
        assert!(!has_emoji, "emoji found in hub/web/index.html");
    }
}
