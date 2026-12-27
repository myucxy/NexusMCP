//! 按大小滚动的日志文件写入器：当前文件超过上限就改名为 `.1`（只保留一份旧日志）。
//! 无人值守常驻时日志不会无限增长。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing_subscriber::fmt::MakeWriter;

/// 单个日志文件的上限（5 MB），加一份 `.1`，最多占 10 MB
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
/// rename 失败（如杀毒软件短暂占用）时的滚动退避时间，避免每条日志都反复关开文件
const ROTATE_BACKOFF: Duration = Duration::from_secs(30);

struct RollingState {
    file: Option<File>,
    current_bytes: u64,
    at_line_boundary: bool,
    backoff_until: Option<Instant>,
}

#[derive(Clone)]
pub struct RollingFile {
    path: PathBuf,
    max_bytes: u64,
    state: Arc<Mutex<RollingState>>,
}

impl RollingFile {
    pub fn new(path: impl Into<PathBuf>, max_bytes: u64) -> io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let current_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            max_bytes,
            state: Arc::new(Mutex::new(RollingState {
                file: Some(file),
                current_bytes,
                at_line_boundary: true,
                backoff_until: None,
            })),
        })
    }

    /// 整行一次写入，确保不会在正文与换行符之间触发滚动导致行中截断
    pub fn append_line(&self, line: &str) -> io::Result<()> {
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        let mut w = self.make_writer();
        w.write_all(buf.as_bytes())
    }

    /// `omni-fs-mcp.log` → `omni-fs-mcp.log.1`
    fn backup_path(&self) -> PathBuf {
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(".1");
        self.path.with_file_name(name)
    }

    fn rotate_locked(&self, state: &mut RollingState) -> io::Result<()> {
        if let Some(until) = state.backoff_until {
            if Instant::now() < until {
                return Ok(());
            }
            state.backoff_until = None;
        }
        // Windows 下重命名打开中的文件会触发共享冲突，先 drop 关闭句柄再 rename
        let _ = state.file.take();
        let backup = self.backup_path();
        let _ = std::fs::remove_file(&backup);
        let rotated = std::fs::rename(&self.path, &backup).is_ok();
        if !rotated {
            state.backoff_until = Some(Instant::now() + ROTATE_BACKOFF);
        }
        let fresh = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        state.current_bytes = if rotated {
            0
        } else {
            fresh.metadata().map(|m| m.len()).unwrap_or(state.current_bytes)
        };
        state.at_line_boundary = true;
        state.file = Some(fresh);
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for RollingFile {
    type Writer = RollingWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        RollingWriter {
            state: self.state.lock().unwrap_or_else(|e| e.into_inner()),
            owner: self,
            at_event_start: true,
        }
    }
}

pub struct RollingWriter<'a> {
    state: std::sync::MutexGuard<'a, RollingState>,
    owner: &'a RollingFile,
    at_event_start: bool,
}

impl Write for RollingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.state.file.is_none() {
            let fresh = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.owner.path)?;
            self.state.current_bytes = fresh.metadata().map(|m| m.len()).unwrap_or(0);
            self.state.file = Some(fresh);
        }
        // 仅在事件边界（新一次 make_writer）或行边界（上一次以 \n 结尾）时滚动，
        // 避免同一次 tracing 事件的多段 write() 在一行中间触发滚动。
        let len = self.state.current_bytes;
        let would_exceed = len > 0 && len + buf.len() as u64 > self.owner.max_bytes;
        let hard_exceed = len >= self.owner.max_bytes.saturating_mul(2);
        let can_rotate_here = self.at_event_start || self.state.at_line_boundary;
        if (would_exceed && can_rotate_here) || hard_exceed {
            self.owner.rotate_locked(&mut self.state)?;
        }
        self.at_event_start = false;
        let written = self.state.file.as_mut().expect("file initialized").write(buf)?;
        self.state.current_bytes = self.state.current_bytes.saturating_add(written as u64);
        if written > 0 {
            self.state.at_line_boundary = buf[written - 1] == b'\n';
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = self.state.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolls_over_when_limit_is_reached() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("omni-fs-mcp.log");
        let file = RollingFile::new(&path, 100).unwrap();
        // 每条 30 字节：当前文件最多放 3 条，第 4 条触发滚动；只保留一份 .1，再滚动时最早的被丢弃
        let lines: Vec<String> = (1..=8).map(|i| format!("line-{i:02} {}\n", "x".repeat(21))).collect();
        assert!(lines.iter().all(|l| l.len() == 30));
        let mut writer = file.make_writer();
        for line in &lines {
            writer.write_all(line.as_bytes()).unwrap();
        }
        drop(writer);

        let current = std::fs::read_to_string(&path).unwrap();
        assert_eq!(current, lines[6..].concat(), "当前文件只留最近的记录");
        let backup = std::fs::read_to_string(dir.path().join("logs").join("omni-fs-mcp.log.1")).unwrap();
        assert_eq!(backup, lines[3..6].concat(), ".1 是上一轮的记录");
    }

    #[test]
    fn stays_under_limit_with_single_large_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omni-fs-mcp.log");
        let file = RollingFile::new(&path, 10).unwrap();
        file.make_writer().write_all(b"short").unwrap();
        file.make_writer().write_all(b"a very long line that exceeds the limit").unwrap();
        let current = std::fs::read(&path).unwrap();
        assert_eq!(current, b"a very long line that exceeds the limit");
    }

    #[test]
    fn does_not_split_single_event_across_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("event.log");
        let file = RollingFile::new(&path, 20).unwrap();
        // 同一次 make_writer() 内的多段写入（模拟 tracing 逐字段写入），即使中途超过 20 字节也不能行中切断
        let mut w = file.make_writer();
        w.write_all(b"123456789012345").unwrap();
        w.write_all(b"abcdefghij\n").unwrap();
        drop(w);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "123456789012345abcdefghij\n"
        );
        assert!(!dir.path().join("logs").join("event.log.1").exists());
    }
}
