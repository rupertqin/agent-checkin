//! 轻量分级日志：默认 info，可用 AGENT_CHECKIN_LOG=error|warn|info|debug 调整。
//! 保留原有 `[agent-checkin]` 前缀，并附加时间、级别、模块与启动以来的毫秒耗时。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
        }
    }
}

static START: OnceLock<Instant> = OnceLock::new();
static MAX_LEVEL: OnceLock<Level> = OnceLock::new();
static LOG_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// 单份日志文件上限（超过后轮转为 `checkin.log.1`），避免常驻运行无限增长。
const MAX_LOG_BYTES: u64 = 512 * 1024;

/// 设置持久化日志目录；双击 `.app` 时由 `AGENT_CHECKIN_HOME` 提供，
/// CLI / UI 解析出状态目录后也会显式调用，确保 GUI 启动时的日志不丢失。
pub fn set_log_dir(dir: &Path) {
    let slot = LOG_DIR.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        if guard.as_deref() == Some(dir) {
            return;
        }
        let _ = std::fs::create_dir_all(dir);
        *guard = Some(dir.to_path_buf());
    }
}

fn log_dir() -> Option<PathBuf> {
    LOG_DIR
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|guard| guard.clone()))
}

pub fn init() {
    let _ = START.set(Instant::now());
    let level = match std::env::var("AGENT_CHECKIN_LOG")
        .unwrap_or_default()
        .to_lowercase()
        .as_str()
    {
        "error" => Level::Error,
        "warn" => Level::Warn,
        "debug" => Level::Debug,
        _ => Level::Info,
    };
    let _ = MAX_LEVEL.set(level);
    if let Ok(home) = std::env::var("AGENT_CHECKIN_HOME") {
        if !home.trim().is_empty() {
            set_log_dir(Path::new(&home));
        }
    }
    info("main", &format!("启动 pid={}", std::process::id()));
}

fn max_level() -> Level {
    *MAX_LEVEL.get().unwrap_or(&Level::Info)
}

pub fn enabled(level: Level) -> bool {
    level <= max_level()
}

pub fn log(level: Level, target: &str, msg: &str) {
    if !enabled(level) {
        return;
    }
    let elapsed = START.get().map(|s| s.elapsed().as_millis()).unwrap_or(0);
    let line = format!(
        "[agent-checkin] {} {} [{}] (+{}ms) {}",
        crate::timeutil::local_time_hms(),
        level.as_str(),
        target,
        elapsed,
        msg
    );
    match level {
        Level::Error | Level::Warn => eprintln!("{line}"),
        _ => println!("{line}"),
    }
    let Some(dir) = log_dir() else {
        return;
    };
    let Ok(_guard) = FILE_LOCK.lock() else {
        return;
    };
    let path = dir.join("checkin.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > MAX_LOG_BYTES {
            let _ = std::fs::rename(&path, dir.join("checkin.log.1"));
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
}

pub fn error(target: &str, msg: &str) {
    log(Level::Error, target, msg);
}

pub fn warn(target: &str, msg: &str) {
    log(Level::Warn, target, msg);
}

pub fn info(target: &str, msg: &str) {
    log(Level::Info, target, msg);
}

pub fn debug(target: &str, msg: &str) {
    log(Level::Debug, target, msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_log_lines_to_state_dir_file() {
        let dir = std::env::temp_dir().join(format!("agent-checkin-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        set_log_dir(&dir);
        warn("test", "写入持久化日志测试");
        let content = std::fs::read_to_string(dir.join("checkin.log")).unwrap();
        assert!(content.contains("WARN"));
        assert!(content.contains("[test]"));
        assert!(content.contains("写入持久化日志测试"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
