//! Log file: `%LOCALAPPDATA%\opencloud-rs\logs\opencloud-rs.log`, rotated by size so that a
//! runaway error loop can never fill the disk (5 files of 10 MiB at most).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::writer::MakeWriterExt;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const KEPT_OLD_FILES: u32 = 4;

/// Default verbosity: our crates at info, noisy dependencies at warn. `RUST_LOG` overrides it.
fn filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,reqwest=warn,hyper=warn,hyper_util=warn,h2=warn,h3=warn,quinn=warn,rustls=warn")
    })
}

pub fn log_dir() -> PathBuf {
    oc_core::config::AppConfig::default_db_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join("logs")
}

/// Logs to the rotating file (and to stderr when `also_stderr`), and records panics there.
/// Falls back to stderr only if the log folder cannot be created.
pub fn init(also_stderr: bool) {
    let file = RotatingFile::open(&log_dir().join("opencloud-rs.log")).ok();
    let builder = tracing_subscriber::fmt().with_env_filter(filter());
    match file {
        Some(f) if also_stderr => builder
            .with_ansi(false)
            .with_writer(f.and(std::io::stderr))
            .init(),
        Some(f) => builder.with_ansi(false).with_writer(f).init(),
        None => builder.init(),
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default_hook(info);
    }));
    tracing::info!("opencloud-rs {} started (pid {})", env!("CARGO_PKG_VERSION"), std::process::id());
}

/// Size-rotated log file: `x.log` -> `x.1.log` -> ... -> `x.{KEPT_OLD_FILES}.log` (dropped).
#[derive(Clone)]
pub struct RotatingFile {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    path: PathBuf,
    file: File,
    size: u64,
}

impl RotatingFile {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                path: path.to_path_buf(),
                file,
                size,
            })),
        })
    }
}

fn numbered(path: &Path, n: u32) -> PathBuf {
    path.with_extension(format!("{n}.log"))
}

impl Inner {
    fn rotate(&mut self) -> std::io::Result<()> {
        let _ = std::fs::remove_file(numbered(&self.path, KEPT_OLD_FILES));
        for n in (1..KEPT_OLD_FILES).rev() {
            let _ = std::fs::rename(numbered(&self.path, n), numbered(&self.path, n + 1));
        }
        std::fs::rename(&self.path, numbered(&self.path, 1))?;
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.size + buf.len() as u64 > MAX_FILE_BYTES && g.size > 0 {
            // Rotation failing (file locked by a viewer...) must not lose the line.
            let _ = g.rotate();
        }
        g.file.write_all(buf)?;
        g.size += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).file.flush()
    }
}

impl<'a> MakeWriter<'a> for RotatingFile {
    type Writer = RotatingFile;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_is_rotated_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.log");
        let mut f = RotatingFile::open(&path).unwrap();
        let line = vec![b'x'; 1024 * 1024];
        for _ in 0..80 {
            f.write_all(&line).unwrap();
        }
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["t.1.log", "t.2.log", "t.3.log", "t.4.log", "t.log"]);
        for n in &names {
            assert!(std::fs::metadata(dir.path().join(n)).unwrap().len() <= MAX_FILE_BYTES);
        }
    }
}
