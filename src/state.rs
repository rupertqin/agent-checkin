//! 状态持久化：显式状态目录、文件锁、原子写入（临时文件 + rename），
//! 数据结构向后兼容原有 `checkin_history.json`（保留 ok/message/timestamp，并新增 status）。

use std::fs::{self, File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::model::CheckinOutcome;
use crate::present;
use crate::timeutil;

/// 当日某应用的签到记录（只读视图），供 UI / 服务门面展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayRecord {
    pub ok: bool,
    pub status: String,
    pub message: String,
    pub timestamp: String,
}

pub trait StateStore: Send + Sync {
    fn today(&self) -> String;
    fn already_done_today(&self, key: &str) -> bool;
    fn mark_done(&self, key: &str, outcome: &CheckinOutcome);

    /// 读取当日某应用的签到记录；默认实现返回 `None`，不要求所有实现都支持读取。
    fn today_record(&self, key: &str) -> Option<DayRecord> {
        let _ = key;
        None
    }

    /// 当前打卡周期内某应用的最新记录（周期以每日 `hour:minute` 为日界）。
    /// 默认实现退化为当日记录，方便只关心当日状态的测试替身。
    fn cycle_record(&self, key: &str, hour: u32, minute: u32) -> Option<DayRecord> {
        let _ = (hour, minute);
        self.today_record(key)
    }

    /// 当前打卡周期内是否已成功签到：只有周期起点（含）之后的成功记录才算数。
    /// 默认实现退化为 `already_done_today`，由支持周期的实现覆盖。
    fn already_done_in_cycle(&self, key: &str, hour: u32, minute: u32) -> bool {
        let _ = (hour, minute);
        self.already_done_today(key)
    }
}

pub struct FileStateStore {
    dir: PathBuf,
}

impl FileStateStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let _ = fs::create_dir_all(&dir);
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn history_path(&self) -> PathBuf {
        self.dir.join("checkin_history.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join("checkin_history.json.lock")
    }

    fn lock(&self) -> Option<FileLock> {
        let _ = fs::create_dir_all(&self.dir);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(self.lock_path())
            .ok()?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Some(FileLock(file));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
    }

    fn read_root(&self) -> Value {
        fs::read_to_string(self.history_path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| json!({}))
    }

    fn write_root_atomic(&self, root: &Value) {
        let tmp = self
            .dir
            .join(format!(".checkin_history.{}.tmp", std::process::id()));
        if let Ok(text) = serde_json::to_string_pretty(root) {
            if fs::write(&tmp, text).is_ok() {
                if let Err(e) = fs::rename(&tmp, self.history_path()) {
                    crate::log::warn("state", &format!("写入状态文件失败: {e}"));
                    let _ = fs::remove_file(&tmp);
                }
            }
        }
    }
}

impl StateStore for FileStateStore {
    /// 每次调用按当前本地日期计算，常驻进程跨天后不会继续读写昨天的记录。
    fn today(&self) -> String {
        timeutil::local_date()
    }

    fn already_done_today(&self, key: &str) -> bool {
        let _guard = self.lock();
        let root = self.read_root();
        root.get(&timeutil::local_date())
            .and_then(|d| d.get(key))
            .and_then(|r| r.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn mark_done(&self, key: &str, outcome: &CheckinOutcome) {
        let _guard = self.lock();
        let mut root = self.read_root();
        let today = timeutil::local_date();
        root[today.as_str()][key] = json!({
            "ok": outcome.ok(),
            "status": outcome.status_str(),
            "message": present::render(outcome),
            // 时间戳记录到秒，供打卡周期判断记录是否早于自动打卡时刻。
            "timestamp": timeutil::local_datetime(),
        });
        self.write_root_atomic(&root);
    }

    fn today_record(&self, key: &str) -> Option<DayRecord> {
        let _guard = self.lock();
        let root = self.read_root();
        root.get(&timeutil::local_date())
            .and_then(|d| d.get(key))
            .map(parse_record)
    }

    fn cycle_record(&self, key: &str, hour: u32, minute: u32) -> Option<DayRecord> {
        let _guard = self.lock();
        let root = self.read_root();
        let (_, cycle_start) = timeutil::checkin_cycle(hour, minute);
        cycle_record_from(
            &root,
            key,
            &timeutil::local_date(),
            &timeutil::yesterday_date(),
            &cycle_start,
        )
    }

    fn already_done_in_cycle(&self, key: &str, hour: u32, minute: u32) -> bool {
        self.cycle_record(key, hour, minute)
            .is_some_and(|record| record.ok)
    }
}

/// 将历史文件中的单条记录解析为 `DayRecord`（兼容缺少 status / timestamp 的旧记录）。
fn parse_record(entry: &Value) -> DayRecord {
    let ok = entry.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let status = entry
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if ok {
                "claimed".to_string()
            } else {
                "failed".to_string()
            }
        });
    DayRecord {
        ok,
        status,
        message: entry
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        timestamp: entry
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

/// 在 `today` / `yesterday` 两天的记录中挑选落在当前打卡周期（起点 `cycle_start`）内、
/// 时间戳最新的一条：周期跨自然日（周期起点在昨天时，昨天起点之后的记录仍属于当前周期）。
fn cycle_record_from(
    root: &Value,
    key: &str,
    today: &str,
    yesterday: &str,
    cycle_start: &str,
) -> Option<DayRecord> {
    let mut best: Option<DayRecord> = None;
    for date in [today, yesterday] {
        let Some(entry) = root.get(date).and_then(|d| d.get(key)) else {
            continue;
        };
        let record = parse_record(entry);
        if !timeutil::timestamp_in_cycle(&record.timestamp, cycle_start) {
            continue;
        }
        let newer = best.as_ref().map_or(true, |current| {
            timeutil::normalize_timestamp(&record.timestamp)
                > timeutil::normalize_timestamp(&current.timestamp)
        });
        if newer {
            best = Some(record);
        }
    }
    best
}

struct FileLock(File);

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// 状态目录优先级：--state-dir > AGENT_CHECKIN_HOME > 配置文件 state_dir
/// > 兼容旧版 `./logs/checkin_history.json`（存在时）> 默认应用支持目录。
pub fn resolve_state_dir(cli: Option<&Path>, config: Option<&str>) -> PathBuf {
    if let Some(p) = cli {
        return p.to_path_buf();
    }
    if let Ok(home) = std::env::var("AGENT_CHECKIN_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    if let Some(s) = config {
        if !s.trim().is_empty() {
            return expand_tilde(s);
        }
    }
    let legacy = Path::new("logs").join("checkin_history.json");
    if legacy.exists() {
        return PathBuf::from("logs");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Library/Application Support/agent-checkin")
}

fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CheckinOutcome, PointsUnit};
    use std::sync::Arc;

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "agent-checkin-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mark_and_check_cache() {
        let dir = temp_dir("cache");
        let store = FileStateStore::new(&dir);
        assert!(!store.already_done_today("workbuddy"));
        let outcome = CheckinOutcome::claimed(100, PointsUnit::Points)
            .with_progress(Some("201.05".into()), Some(73));
        store.mark_done("workbuddy", &outcome);
        assert!(store.already_done_today("workbuddy"));
        assert!(!store.already_done_today("trae_cn"));

        let root: Value = serde_json::from_str(&fs::read_to_string(store.history_path()).unwrap()).unwrap();
        let entry = &root[store.today()]["workbuddy"];
        assert_eq!(entry["ok"], json!(true));
        assert_eq!(entry["status"], json!("claimed"));
        assert_eq!(entry["message"], json!("签到成功 +100 积分 | 剩余 201.05 | 连签 73 天"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_outcome_not_treated_as_done() {
        let dir = temp_dir("failed");
        let store = FileStateStore::new(&dir);
        store.mark_done("trae_cn", &CheckinOutcome::failed("未安装客户端"));
        assert!(!store.already_done_today("trae_cn"));
        let root: Value = serde_json::from_str(&fs::read_to_string(store.history_path()).unwrap()).unwrap();
        assert_eq!(root[store.today()]["trae_cn"]["status"], json!("failed"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_history_without_status_is_readable() {
        let dir = temp_dir("legacy");
        let store = FileStateStore::new(&dir);
        let today = store.today();
        let legacy = json!({
            today.clone(): {
                "workbuddy": { "ok": true, "message": "今日已签 +100 积分", "timestamp": today }
            }
        });
        fs::write(store.history_path(), serde_json::to_string_pretty(&legacy).unwrap()).unwrap();
        assert!(store.already_done_today("workbuddy"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn today_record_reads_new_and_legacy_entries() {
        let dir = temp_dir("record");
        let store = FileStateStore::new(&dir);
        store.mark_done(
            "trae_cn",
            &CheckinOutcome::claimed(150, PointsUnit::Credits),
        );
        let rec = store.today_record("trae_cn").unwrap();
        assert!(rec.ok);
        assert_eq!(rec.status, "claimed");
        assert_eq!(rec.message, "签到成功 +150 Credits");
        // 新记录时间戳为本地日期时间（YYYY-MM-DD HH:MM:SS）。
        assert!(rec.timestamp.starts_with(&store.today()));
        assert_eq!(rec.timestamp.len(), 19, "timestamp: {}", rec.timestamp);
        assert!(store.today_record("workbuddy").is_none());

        let legacy = json!({
            store.today(): {
                "workbuddy": { "ok": true, "message": "今日已签 +100 积分", "timestamp": store.today() }
            }
        });
        fs::write(store.history_path(), serde_json::to_string_pretty(&legacy).unwrap()).unwrap();
        let rec = store.today_record("workbuddy").unwrap();
        assert!(rec.ok);
        assert_eq!(rec.status, "claimed");
        assert_eq!(rec.message, "今日已签 +100 积分");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycle_record_respects_scheduled_boundary() {
        let today = "2026-12-31";
        let yesterday = "2026-12-30";

        // 自动打卡时间 09:00：过了 09:00 后周期从今天 09:00 开始，今天 08:30 的记录已过期。
        let root = json!({
            today: {
                "workbuddy": { "ok": true, "status": "claimed", "message": "今日已签", "timestamp": "2026-12-31 08:30:00" }
            }
        });
        assert!(cycle_record_from(&root, "workbuddy", today, yesterday, "2026-12-31 09:00:00").is_none());
        let rec = cycle_record_from(&root, "workbuddy", today, yesterday, "2026-12-31 08:00:00").unwrap();
        assert!(rec.ok);
        assert_eq!(rec.timestamp, "2026-12-31 08:30:00");

        // 09:00 之前仍处于昨天 09:00 开始的周期：昨天 22:00 的记录属于当前周期。
        let root = json!({
            yesterday: {
                "trae_cn": { "ok": true, "status": "claimed", "message": "昨日已签", "timestamp": "2026-12-30 22:00:00" },
                "qoder_cn": { "ok": true, "status": "claimed", "message": "昨日已签", "timestamp": "2026-12-30 08:00:00" }
            }
        });
        let rec = cycle_record_from(&root, "trae_cn", today, yesterday, "2026-12-30 09:00:00").unwrap();
        assert_eq!(rec.timestamp, "2026-12-30 22:00:00");
        // 昨天 08:00 早于周期起点，不属于当前周期。
        assert!(cycle_record_from(&root, "qoder_cn", today, yesterday, "2026-12-30 09:00:00").is_none());

        // 周期内跨天取时间戳最新的一条：今天凌晨的失败记录覆盖昨天成功的旧记录。
        let root = json!({
            yesterday: {
                "workbuddy": { "ok": true, "status": "claimed", "message": "昨日已签", "timestamp": "2026-12-30 22:00:00" }
            },
            today: {
                "workbuddy": { "ok": false, "status": "failed", "message": "启动客户端失败", "timestamp": "2026-12-31 07:30:00" }
            }
        });
        let rec = cycle_record_from(&root, "workbuddy", today, yesterday, "2026-12-30 09:00:00").unwrap();
        assert!(!rec.ok);
        assert_eq!(rec.status, "failed");
        // 同一条记录在过了今天 09:00 之后不再属于当前周期。
        assert!(cycle_record_from(&root, "workbuddy", today, yesterday, "2026-12-31 09:00:00").is_none());
    }

    #[test]
    fn already_done_in_cycle_ignores_records_before_cycle_start() {
        let dir = temp_dir("cycle-cache");
        let store = FileStateStore::new(&dir);
        let today = store.today();
        // 今天 00:00 之前（旧周期）的成功记录：按自然日仍算当日已签，但不属于 00:00 起的新周期。
        let legacy = json!({
            today.clone(): {
                "workbuddy": { "ok": true, "status": "claimed", "message": "旧周期", "timestamp": "2000-01-01 00:00:00" }
            }
        });
        fs::write(store.history_path(), serde_json::to_string_pretty(&legacy).unwrap()).unwrap();
        assert!(store.already_done_today("workbuddy"));
        assert!(!store.already_done_in_cycle("workbuddy", 0, 0));
        assert!(store.cycle_record("workbuddy", 0, 0).is_none());

        // 新周期内的成功记录：命中缓存。
        store.mark_done("workbuddy", &CheckinOutcome::claimed(1, PointsUnit::Credits));
        assert!(store.already_done_in_cycle("workbuddy", 0, 0));
        let rec = store.cycle_record("workbuddy", 0, 0).unwrap();
        assert!(rec.ok);
        assert!(rec.timestamp.starts_with(&today));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writes_are_not_lost() {
        let dir = temp_dir("concurrent");
        let store = Arc::new(FileStateStore::new(&dir));
        let mut handles = Vec::new();
        for i in 0..8 {
            let s = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                let key = format!("app_{i}");
                s.mark_done(&key, &CheckinOutcome::claimed(1, PointsUnit::Credits));
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let root: Value = serde_json::from_str(&fs::read_to_string(store.history_path()).unwrap()).unwrap();
        let today = &root[store.today()];
        for i in 0..8 {
            assert_eq!(today[format!("app_{i}")]["ok"], json!(true));
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
