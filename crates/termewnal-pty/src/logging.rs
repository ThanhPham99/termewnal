//! Thread-safe terminal session output logger (plain ANSI-stripped or raw bytes).

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::vte::{Parser as VteParser, Perform};

const LOG_FLUSH_BYTES: usize = 4096;
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
static LOG_PATH_SEQ: AtomicU64 = AtomicU64::new(1);

/// Writes terminal session output to disk, optionally stripping ANSI/VT escape sequences.
pub struct SessionLogger {
    path: PathBuf,
    strip_ansi: bool,
    writer: BufWriter<File>,
    parser: VteParser,
    pending_bytes: usize,
    last_flush: Instant,
}

impl SessionLogger {
    /// Opens or creates a log file at `path`, appending any new output.
    pub fn start(path: impl Into<PathBuf>, strip_ansi: bool) -> io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            strip_ansi,
            writer: BufWriter::new(file),
            parser: VteParser::new(),
            pending_bytes: 0,
            last_flush: Instant::now(),
        })
    }

    /// Returns the filesystem path of the active log file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends terminal stream bytes to the log file, flushing on buffer/interval thresholds.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if !self.strip_ansi {
            self.writer.write_all(bytes)?;
            self.pending_bytes += bytes.len();
        } else {
            let mut sink = StripSink {
                out: Vec::with_capacity(bytes.len()),
            };
            self.parser.advance(&mut sink, bytes);
            if !sink.out.is_empty() {
                self.writer.write_all(&sink.out)?;
                self.pending_bytes += sink.out.len();
            }
        }
        if self.pending_bytes >= LOG_FLUSH_BYTES || self.last_flush.elapsed() >= LOG_FLUSH_INTERVAL
        {
            self.flush()?;
        }
        Ok(())
    }

    /// Flushes any buffered output to disk.
    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.pending_bytes = 0;
        self.last_flush = Instant::now();
        Ok(())
    }
}

impl Drop for SessionLogger {
    fn drop(&mut self) {
        let _ = self.writer.flush();
    }
}

/// Builds a sanitized, collision-free default log file path inside `logs_dir` for `session_title`.
pub fn default_session_log_path(logs_dir: &Path, session_title: &str) -> PathBuf {
    let clean: String = session_title
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = if clean.is_empty() {
        "session".to_string()
    } else {
        clean
    };
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = LOG_PATH_SEQ.fetch_add(1, Ordering::Relaxed);
    logs_dir.join(format!("{base}-{ts_ms}-{seq}.log"))
}

struct StripSink {
    out: Vec<u8>,
}

impl Perform for StripSink {
    fn print(&mut self, c: char) {
        let mut buf = [0_u8; 4];
        let s = c.encode_utf8(&mut buf);
        self.out.extend_from_slice(s.as_bytes());
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' | b'\t' => self.out.push(byte),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_session_log_path_is_unique_and_logger_flushes_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p1 = default_session_log_path(dir.path(), "prod ssh");
        let p2 = default_session_log_path(dir.path(), "prod ssh");
        assert_ne!(p1, p2);

        {
            let mut logger = SessionLogger::start(&p1, true).expect("start logger");
            logger
                .write_bytes(b"\x1b[31mhello world\x1b[0m\r\n")
                .expect("write buffered bytes");
        }
        let disk = fs::read_to_string(&p1).expect("read flushed log");
        assert_eq!(disk, "hello world\n");
    }
}
