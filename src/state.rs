//! 状态持久化：显式状态目录、文件锁、原子写入（临时文件 + rename），
//! 数据结构向后兼容原有 `checkin_history.json`（保留 ok/message/timestamp，并新增 status）。

use std::fs::{self, File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::model::CheckinOutcome;
use crate::present;
use crate::timeutil;

pub trait StateStore: Send + Sync {
    fn today(&self) -> String;
    fn already_done_today(&self, key: &str) -> bool;
    fn mark_done(&self, key: &str, outcome: &CheckinOutcome);
}

pub struct FileStateStore {
    dir: PathBuf,
    today: String,
}

impl FileStateStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let _ = fs::create_dir_all(&dir);
        Self {
            dir,
            today: timeutil::local_date(),
        }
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
    fn today(&self) -> String {
        self.today.clone()
    }

    fn already_done_today(&self, key: &str) -> bool {
        let _guard = self.lock();
        let root = self.read_root();
        root.get(&self.today)
            .and_then(|d| d.get(key))
            .and_then(|r| r.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn mark_done(&self, key: &str, outcome: &CheckinOutcome) {
        let _guard = self.lock();
        let mut root = self.read_root();
        root[self.today.as_str()][key] = json!({
            "ok": outcome.ok(),
            "status": outcome.status_str(),
            "message": present::render(outcome),
            "timestamp": self.today,
        });
        self.write_root_atomic(&root);
    }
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
