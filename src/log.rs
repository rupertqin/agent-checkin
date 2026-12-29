//! 轻量分级日志：默认 info，可用 AGENT_CHECKIN_LOG=error|warn|info|debug 调整。
//! 保留原有 `[agent-checkin]` 前缀，并附加时间、级别、模块与启动以来的毫秒耗时。

use std::sync::OnceLock;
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
