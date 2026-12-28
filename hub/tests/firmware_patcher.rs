#![cfg(feature = "ota")]
//! End-to-end integration tests for `firmware/patcher/src/{patch.sh,squashfs.sh}` powered
//! purely by the built-in `xiaoai-hub fw` Rust commands (zero Node.js / Python 3 / OpenSSL CLI).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn hub_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xiaoai-hub")
}

fn patcher_src_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../firmware/patcher/src")
}

struct Fixture {
    dir: PathBuf,
    shadow: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "xiaoai_patcher_it_{}_{}_{}",
            name,
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        for f in ["hub-bin.sh", "patch.sh", "squashfs.sh"] {
            std::fs::copy(patcher_src_dir().join(f), dir.join("src").join(f)).unwrap();
        }
        for sub in [
            "patches",
            "assets",
            "temp/test",
            "temp/squashfs-root/etc",
            "temp/squashfs-root/dev",
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let shadow = dir.join("temp/squashfs-root/etc/shadow");
        std::fs::write(&shadow, "root:!:0:0:99999:7:::\n").unwrap();
        std::fs::write(dir.join("assets/.model"), "OH2P").unwrap();
        std::fs::write(dir.join("assets/test.bin"), "").unwrap();
        std::fs::write(
            dir.join("patches/login.patch"),
            "--- a/etc/shadow\n+++ b/etc/shadow\n@@ -1 +1 @@\n-root:!:0:0:99999:7:::\n+root:{SSH_PASSWORD}:0:0:99999:7:::\n",
        )
        .unwrap();
        Self { dir, shadow }
    }

    fn run_stage(&self, stage: &str, ssh_password_env: Option<&str>) -> (i32, String) {
        let mut cmd = Command::new("bash");
        cmd.arg(format!("src/{stage}.sh"))
            .current_dir(&self.dir)
            .env("XIAOAI_HUB_BIN", hub_bin());
        match ssh_password_env {
            Some(v) => {
                cmd.env("SSH_PASSWORD", v);
            }
            None => {
                cmd.env_remove("SSH_PASSWORD");
            }
        }
        let out = cmd.output().expect("failed to execute bash stage");
        let code = out.status.code().unwrap_or(-1);
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (code, log)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn has_tool(name: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {name} >/dev/null 2>&1"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn render_expected_hash(password: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "xiaoai_hash_helper_{}_{}",
        std::process::id(),
        TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let tpl = dir.join("tpl.patch");
    std::fs::write(&tpl, "{SSH_PASSWORD}").unwrap();
    let out = Command::new(hub_bin())
        .args(["fw", "ssh-password", "render"])
        .arg(&tpl)
        .env("SSH_PASSWORD", password)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn env_file_full_patch_and_squashfs_verify_pipeline() {
    if !has_tool("mksquashfs") || !has_tool("unsquashfs") {
        eprintln!("skipping squashfs integration test: mksquashfs/unsquashfs not installed");
        return;
    }

    let fx = Fixture::new("full_pipeline");
    let password = "test # $HOME & |";
    std::fs::write(
        fx.dir.join(".env"),
        format!("\u{FEFF}SSH_PASSWORD=\"{password}\"\r\n"),
    )
    .unwrap();

    let mk = Command::new("mksquashfs")
        .args([
            "temp/squashfs-root",
            "temp/test/root.squashfs",
            "-comp",
            "xz",
            "-noappend",
            "-no-xattrs",
        ])
        .current_dir(&fx.dir)
        .output()
        .unwrap();
    assert!(mk.status.success(), "mksquashfs fixture failed");

    let expected = render_expected_hash(password);
    for stage in ["patch", "squashfs"] {
        let (code, log) = fx.run_stage(stage, None);
        assert!(
            !log.contains(password) && !log.contains(&expected),
            "{stage} leaked secret into logs: {log}"
        );
        assert_eq!(code, 0, "{stage} failed: {log}");
    }

    let image = fx.dir.join("assets/test/root-patched.squashfs");
    let cat = Command::new("unsquashfs")
        .args(["-cat", image.to_str().unwrap(), "etc/shadow"])
        .output()
        .unwrap();
    assert!(cat.status.success());
    let packed = String::from_utf8(cat.stdout).unwrap();
    assert_eq!(packed.split(':').nth(1), Some(expected.as_str()));

    // Corrupt etc/shadow before squashfs stage -> must fail and NOT publish image
    std::fs::remove_file(&image).unwrap();
    std::fs::write(&fx.shadow, "root:!:0:0:99999:7:::\n").unwrap();
    let (code, log) = fx.run_stage("squashfs", None);
    assert_ne!(code, 0);
    assert!(log.contains("root 密码与 SSH_PASSWORD 配置不一致"), "log={log}");
    assert!(!Path::new(&image).exists());
}

#[test]
fn patch_stage_handles_precedence_defaults_and_error_cases() {
    let cases: &[(&str, Option<&str>, Option<&str>, Option<&str>)] = &[
        ("env_precedence", Some("from-file"), Some("from-env"), Some("from-env")),
        ("container_no_env_file", None, Some("from-env"), Some("from-env")),
        ("default_password", None, None, Some("open-xiaoai")),
        ("explicit_empty_fails", Some(""), None, None),
        ("over_256_bytes_fails", Some("a_257"), None, None),
    ];

    for (name, file_pw, env_pw, expected) in cases {
        let fx = Fixture::new(name);
        if let Some(fp) = file_pw {
            let val = if *fp == "a_257" {
                "a".repeat(257)
            } else {
                (*fp).to_string()
            };
            std::fs::write(fx.dir.join(".env"), format!("SSH_PASSWORD={val}\n")).unwrap();
        }
        let (code, log) = fx.run_stage("patch", *env_pw);
        match expected {
            None => assert_ne!(code, 0, "{name} should have failed: {log}"),
            Some(exp) => {
                assert_eq!(code, 0, "{name} failed: {log}");
                let shadow = std::fs::read_to_string(&fx.shadow).unwrap();
                let exp_hash = render_expected_hash(exp);
                assert_eq!(shadow.split(':').nth(1), Some(exp_hash.as_str()));
            }
        }
    }

    // UTF-16LE .env must fail loudly and not fall back to default password
    let fx_utf16 = Fixture::new("utf16_env");
    let utf16: Vec<u8> = "SSH_PASSWORD=from-file\r\n"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    std::fs::write(fx_utf16.dir.join(".env"), utf16).unwrap();
    let (code, log) = fx_utf16.run_stage("patch", None);
    assert_ne!(code, 0);
    assert!(log.contains("UTF-8"), "log={log}");

    // Missing login patch must fail verify
    let fx_missing = Fixture::new("missing_login_patch");
    std::fs::remove_file(fx_missing.dir.join("patches/login.patch")).unwrap();
    let (code, log) = fx_missing.run_stage("patch", Some("from-env"));
    assert_ne!(code, 0);
    assert!(log.contains("root 密码与 SSH_PASSWORD 配置不一致"), "log={log}");
}
