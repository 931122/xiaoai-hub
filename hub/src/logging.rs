use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

use crate::config::LoggingConfig;

struct BoundedInner {
    file: File,
    len: u64,
    limit: u64,
}

impl BoundedInner {
    fn open(path: &Path, limit: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let mut len = file.metadata()?.len();
        if len >= limit {
            file.set_len(0)?;
            len = 0;
        }
        file.flush()?;
        Ok(Self { file, len, limit })
    }

    fn write_all_bounded(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            if self.len >= self.limit {
                self.file.set_len(0)?;
                self.len = 0;
            }
            let avail = (self.limit - self.len) as usize;
            let take = data.len().min(avail.max(1));
            self.file.write_all(&data[..take])?;
            self.len += take as u64;
            data = &data[take..];
        }
        Ok(())
    }
}

#[derive(Clone)]
struct BoundedWriter {
    inner: Arc<Mutex<BoundedInner>>,
}

struct BoundedGuard {
    inner: Arc<Mutex<BoundedInner>>,
}

impl Write for BoundedGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Ok(mut g) = self.inner.lock() {
            g.write_all_bounded(buf)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Ok(mut g) = self.inner.lock() {
            g.file.flush()?;
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for BoundedWriter {
    type Writer = BoundedGuard;

    fn make_writer(&'a self) -> Self::Writer {
        BoundedGuard {
            inner: self.inner.clone(),
        }
    }
}

pub fn init_logging(cfg: &LoggingConfig) {
    let level = if cfg.level.trim().is_empty() {
        "info"
    } else {
        cfg.level.trim()
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let log_path = std::env::var("XIAOAI_HUB_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.path.trim().to_string());

    if !log_path.is_empty() {
        let limit = cfg.max_size_bytes.max(64 * 1024);
        if let Ok(inner) = BoundedInner::open(Path::new(&log_path), limit) {
            let writer = BoundedWriter {
                inner: Arc::new(Mutex::new(inner)),
            };
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(writer)
                .init();
            return;
        }
    }

    tracing_subscriber::fmt().with_env_filter(filter).init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_log_truncates_at_limit() {
        let path = std::env::temp_dir().join(format!(
            "xiaoai-hub-log-test-{}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let mut inner = BoundedInner::open(&path, 8).unwrap();
            inner.write_all_bounded(b"1234567890").unwrap();
            inner.file.flush().unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"90");
        let _ = std::fs::remove_file(&path);
    }
}
