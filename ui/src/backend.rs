//! 界面与主项目之间的适配层。
//! UI 只依赖 `agent_checkin::service` 门面；`Backend` trait 让真实服务与演示数据可互换，
//! 便于独立开发调试界面而无需启动真实客户端或改动账号状态。

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use agent_checkin::config::AutoCheckinConfig;
use agent_checkin::discovery;
use agent_checkin::model::{AppSource, CheckinOutcome, PointsUnit};
use agent_checkin::orchestrator::AppRunResult;
use agent_checkin::present;
use agent_checkin::service::{AppInfo, RunRequest, Service};
use agent_checkin::state::DayRecord;
use agent_checkin::timeutil;

/// 界面一次刷新所需的完整只读快照。
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub state_dir: String,
    pub today: String,
    pub apps: Vec<AppInfo>,
    /// 当前自动扫描使用的目录（用于未找到应用时的提示）。
    pub scan_dirs: Vec<String>,
    /// 界面常驻运行时的每日自动打卡配置。
    pub auto_checkin: AutoCheckinConfig,
}

/// 后台签到执行接口。实现必须可跨线程共享，`run` 会在工作线程中被调用。
pub trait Backend: Send + Sync {
    fn snapshot(&self) -> Result<Snapshot, String>;
    fn run(
        &self,
        request: &RunRequest,
        progress: &(dyn Fn(&AppRunResult) + Sync),
    ) -> Result<Vec<AppRunResult>, String>;

    /// 手动选择某应用的应用包路径并持久化；默认不支持。
    fn set_app_path(&self, _key: &str, _path: &Path) -> Result<(), String> {
        Err("当前后端不支持手动选择应用".into())
    }

    /// 清除手动选择，恢复配置文件 / 自动扫描 / 默认路径。
    fn reset_app_path(&self, _key: &str) -> Result<(), String> {
        Err("当前后端不支持恢复自动检测".into())
    }

    /// 重新扫描应用目录。
    fn rescan(&self) -> Result<(), String> {
        Ok(())
    }

    /// 保存界面设置（每日自动打卡开关、时间、启动补签）。
    fn set_auto_checkin(&self, _auto: &AutoCheckinConfig) -> Result<(), String> {
        Err("当前后端不支持保存设置".into())
    }

    /// 返回 `keys` 中此刻需要打卡的应用（已安装、已到各自打卡时间，且 `force=false` 时
    /// 本打卡周期尚未成功签到）。用于手动签到前的统一边界裁剪：已打卡或未到时间的应用
    /// 既不执行也不退出客户端。
    fn due_keys(&self, _keys: &[String], _force: bool) -> Vec<String> {
        _keys.to_vec()
    }

    /// 返回 `keys` 中「客户端正在运行但未开 CDP 端口」、需要用户确认退出重启才能打卡的应用。
    /// 未到打卡时间、已打卡（未强制）、未安装或 CDP 已就绪的应用不会返回。
    fn running_without_cdp(&self, _keys: &[String], _force: bool) -> Vec<String> {
        Vec::new()
    }
}

/// 真实后端：委托主项目的 `Service` 门面，不直接接触 CDP / 系统调用 / 状态文件格式。
pub struct CoreBackend {
    service: Mutex<Service>,
}

impl CoreBackend {
    pub fn open(
        config: Option<&Path>,
        state_dir: Option<&Path>,
        max_concurrency: Option<usize>,
    ) -> Result<Self, String> {
        Ok(Self {
            service: Mutex::new(Service::open(config, state_dir, max_concurrency)?),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Service> {
        self.service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Backend for CoreBackend {
    fn snapshot(&self) -> Result<Snapshot, String> {
        let svc = self.lock();
        Ok(Snapshot {
            state_dir: svc.state_dir().display().to_string(),
            today: svc.today(),
            apps: svc.apps(),
            scan_dirs: svc.scan_dirs(),
            auto_checkin: svc.auto_checkin(),
        })
    }

    fn run(
        &self,
        request: &RunRequest,
        progress: &(dyn Fn(&AppRunResult) + Sync),
    ) -> Result<Vec<AppRunResult>, String> {
        let svc = self.lock();
        let report = svc.run(request, progress);
        Ok(report.results)
    }

    fn set_app_path(&self, key: &str, path: &Path) -> Result<(), String> {
        self.lock().set_app_path(key, path)
    }

    fn reset_app_path(&self, key: &str) -> Result<(), String> {
        self.lock().reset_app_path(key)
    }

    fn rescan(&self) -> Result<(), String> {
        self.lock().rescan();
        Ok(())
    }

    fn set_auto_checkin(&self, auto: &AutoCheckinConfig) -> Result<(), String> {
        self.lock().set_auto_checkin(auto.clone())
    }

    fn due_keys(&self, keys: &[String], force: bool) -> Vec<String> {
        self.lock().due_keys(keys, force)
    }

    fn running_without_cdp(&self, keys: &[String], force: bool) -> Vec<String> {
        self.lock().running_without_cdp(keys, force)
    }
}

struct DemoApp {
    key: &'static str,
    name: &'static str,
    installed: bool,
    app_path: String,
    source: AppSource,
    outcome: Option<CheckinOutcome>,
    /// 最近一次签到结果的时间戳（本地日期时间），用于按应用打卡周期判断缓存。
    outcome_at: Option<String>,
}

struct DemoState {
    apps: Vec<DemoApp>,
    auto_checkin: AutoCheckinConfig,
}

/// 演示后端：使用内存数据模拟签到流程，不读写真实状态、不启动任何客户端。
/// 用于界面开发、调试与 `--demo` 演示。
pub struct DemoBackend {
    state: Mutex<DemoState>,
    delay_ms: u64,
    /// 模拟「客户端已打开但未开 CDP 端口」的应用 key（供界面确认/跳过流程测试）。
    blocked: Vec<String>,
    /// 记录收到的运行请求（供测试断言 allow_relaunch / apps 过滤）。
    requests: Mutex<Vec<RunRequest>>,
}

impl DemoBackend {
    pub fn new() -> Self {
        Self::with_delay_ms(450)
    }

    /// 模拟指定应用正在运行但未开 CDP 端口（用于测试退出确认与跳过逻辑）。
    #[cfg(test)]
    pub fn with_blocked(mut self, keys: &[&str]) -> Self {
        self.blocked = keys.iter().map(|k| k.to_string()).collect();
        self
    }

    pub fn with_delay_ms(delay_ms: u64) -> Self {
        let today_progress = |points: i64, unit: PointsUnit, remaining: &str, streak: i64| {
            CheckinOutcome::already_claimed(points, unit)
                .with_progress(Some(remaining.to_string()), Some(streak))
        };
        let seeded_at = timeutil::local_datetime();
        Self {
            delay_ms,
            blocked: Vec::new(),
            requests: Mutex::new(Vec::new()),
            state: Mutex::new(DemoState {
                apps: vec![
                    DemoApp {
                        key: "workbuddy",
                        name: "WorkBuddy（国内版）",
                        installed: true,
                        app_path: "/Applications/WorkBuddy.app".into(),
                        source: AppSource::Default,
                        outcome: Some(today_progress(100, PointsUnit::Points, "201.05", 73)),
                        outcome_at: Some(seeded_at),
                    },
                    DemoApp {
                        key: "workbuddy_intl",
                        name: "WorkBuddy（国际版）",
                        installed: true,
                        app_path: "/Applications/WorkBuddy AI.app".into(),
                        source: AppSource::Default,
                        outcome: None,
                        outcome_at: None,
                    },
                    DemoApp {
                        key: "trae_cn",
                        name: "TRAE CN",
                        installed: true,
                        app_path: "/Applications/Trae CN.app".into(),
                        source: AppSource::Default,
                        outcome: None,
                        outcome_at: None,
                    },
                    DemoApp {
                        key: "qoder_cn",
                        name: "Qoder（国内版）",
                        installed: true,
                        app_path: "/Applications/Qoder CN.app".into(),
                        source: AppSource::Default,
                        outcome: None,
                        outcome_at: None,
                    },
                    DemoApp {
                        key: "qoder_intl",
                        name: "Qoder（国际版）",
                        installed: false,
                        app_path: "/Applications/Qoder.app".into(),
                        source: AppSource::Default,
                        outcome: None,
                        outcome_at: None,
                    },
                ],
                auto_checkin: AutoCheckinConfig::default(),
            }),
        }
    }

    /// 记录到的运行请求（按调用顺序，供测试断言）。
    #[cfg(test)]
    pub fn recorded_requests(&self) -> Vec<RunRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn snapshot_locked(state: &DemoState, today: &str) -> Snapshot {
        Snapshot {
            state_dir: "（演示模式，不读写真实状态）".into(),
            today: today.to_string(),
            scan_dirs: vec!["/Applications".into(), "~/Applications".into()],
            auto_checkin: state.auto_checkin.clone(),
            apps: state
                .apps
                .iter()
                .map(|app| AppInfo {
                    key: app.key.to_string(),
                    name: app.name.to_string(),
                    app_path: app.app_path.clone(),
                    installed: app.installed,
                    source: app.source,
                    today: app.outcome.as_ref().map(|outcome| DayRecord {
                        ok: outcome.ok(),
                        status: outcome.status_str().to_string(),
                        message: present::render(outcome),
                        timestamp: app
                            .outcome_at
                            .clone()
                            .unwrap_or_else(timeutil::local_datetime),
                    }),
                })
                .collect(),
        }
    }

    fn demo_outcome(app: &DemoApp, force: bool, auto: &AutoCheckinConfig) -> CheckinOutcome {
        if !app.installed {
            return CheckinOutcome::failed("未安装客户端");
        }
        if !force {
            if let Some(existing) = &app.outcome {
                if existing.ok() {
                    // 与真实后端一致：只有落在当前打卡周期（以该应用生效的自动打卡时间为界）
                    // 内的成功记录才命中缓存。
                    let (hour, minute) = auto.time_for(app.key);
                    let (_, cycle_start) = timeutil::checkin_cycle(hour, minute);
                    let timestamp = app.outcome_at.as_deref().unwrap_or("");
                    if timeutil::timestamp_in_cycle(timestamp, &cycle_start) {
                        return CheckinOutcome::already_with_note("缓存命中");
                    }
                }
            }
        }
        match app.key {
            "workbuddy" | "workbuddy_intl" => {
                CheckinOutcome::claimed(100, PointsUnit::Points)
                    .with_progress(Some("201.05".into()), Some(73))
            }
            "trae_cn" => CheckinOutcome::claimed(150, PointsUnit::Credits),
            _ => CheckinOutcome::claimed(100, PointsUnit::Credits),
        }
    }
}

impl Default for DemoBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for DemoBackend {
    fn snapshot(&self) -> Result<Snapshot, String> {
        let today = timeutil::local_date();
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(Self::snapshot_locked(&state, &today))
    }

    fn run(
        &self,
        request: &RunRequest,
        progress: &(dyn Fn(&AppRunResult) + Sync),
    ) -> Result<Vec<AppRunResult>, String> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.clone());
        let keys: Vec<(String, String)> = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .apps
                .iter()
                .filter(|app| match (&request.app, &request.apps) {
                    (Some(key), _) => key == app.key,
                    (None, Some(keys)) => keys.iter().any(|k| k == app.key),
                    (None, None) => true,
                })
                .map(|app| (app.key.to_string(), app.name.to_string()))
                .collect()
        };

        let mut results = Vec::with_capacity(keys.len());
        for (key, name) in keys {
            if self.delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.delay_ms));
            }
            let outcome = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let auto = state.auto_checkin.clone();
                let Some(app) = state.apps.iter_mut().find(|a| a.key == key) else {
                    continue;
                };
                let outcome = Self::demo_outcome(app, request.force, &auto);
                if app.installed && outcome.ok() && !matches!(outcome.kind, agent_checkin::model::OutcomeKind::AlreadyClaimed { .. }) {
                    app.outcome = Some(outcome.clone());
                    app.outcome_at = Some(timeutil::local_datetime());
                }
                outcome
            };
            let result = AppRunResult { key, name, outcome };
            progress(&result);
            results.push(result);
        }
        Ok(results)
    }

    fn set_app_path(&self, key: &str, path: &Path) -> Result<(), String> {
        let spec = agent_checkin::registry::default_entries()
            .into_iter()
            .find(|e| e.spec.key == key)
            .map(|e| e.spec)
            .ok_or_else(|| format!("未知应用: {key}"))?;
        let normalized = discovery::validate_app_for_spec(path, &spec)?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(app) = state.apps.iter_mut().find(|a| a.key == key) else {
            return Err(format!("未知应用: {key}"));
        };
        app.app_path = normalized;
        app.installed = true;
        app.source = AppSource::Manual;
        Ok(())
    }

    fn reset_app_path(&self, key: &str) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(app) = state.apps.iter_mut().find(|a| a.key == key) else {
            return Err(format!("未知应用: {key}"));
        };
        app.app_path = format!("/Applications/{}.app", app.key);
        app.installed = app.key != "qoder_intl";
        app.source = AppSource::Default;
        Ok(())
    }

    fn set_auto_checkin(&self, auto: &AutoCheckinConfig) -> Result<(), String> {
        auto.validate()?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.auto_checkin = auto.clone();
        Ok(())
    }

    fn due_keys(&self, keys: &[String], force: bool) -> Vec<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now_minutes = timeutil::local_minutes();
        state
            .apps
            .iter()
            .filter(|app| app.installed && keys.iter().any(|k| k == app.key))
            .filter(|app| {
                let (hour, minute) = state.auto_checkin.time_for(app.key);
                if now_minutes < hour * 60 + minute {
                    return false;
                }
                if force {
                    return true;
                }
                if let Some(existing) = &app.outcome {
                    if existing.ok() {
                        let (_, cycle_start) = timeutil::checkin_cycle(hour, minute);
                        let timestamp = app.outcome_at.as_deref().unwrap_or("");
                        if timeutil::timestamp_in_cycle(timestamp, &cycle_start) {
                            return false;
                        }
                    }
                }
                true
            })
            .map(|app| app.key.to_string())
            .collect()
    }

    fn running_without_cdp(&self, keys: &[String], force: bool) -> Vec<String> {
        let due = self.due_keys(keys, force);
        due.iter()
            .filter(|key| self.blocked.iter().any(|b| b == *key))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_checkin::model::OutcomeKind;

    #[test]
    fn demo_snapshot_exposes_install_and_today_state() {
        let backend = DemoBackend::with_delay_ms(0);
        let snap = backend.snapshot().unwrap();
        assert_eq!(snap.apps.len(), 5);
        let wb = snap.apps.iter().find(|a| a.key == "workbuddy").unwrap();
        assert!(wb.installed);
        assert!(wb.today.as_ref().unwrap().ok);
        let intl = snap.apps.iter().find(|a| a.key == "qoder_intl").unwrap();
        assert!(!intl.installed);
        assert!(intl.today.is_none());
    }

    #[test]
    fn demo_run_reports_each_app_and_respects_force() {
        let backend = DemoBackend::with_delay_ms(0);
        let seen = Mutex::new(Vec::new());
        let results = backend
            .run(
                &RunRequest {
                    force: false,
                    app: None,
                    apps: None,
                    allow_relaunch: false,
                },
                &|r| seen.lock().unwrap().push(r.key.clone()),
            )
            .unwrap();
        assert_eq!(results.len(), 5);
        assert_eq!(seen.lock().unwrap().len(), 5);

        let wb = results.iter().find(|r| r.key == "workbuddy").unwrap();
        assert!(matches!(
            &wb.outcome.kind,
            OutcomeKind::AlreadyClaimed { note: Some(n) } if n == "缓存命中"
        ));
        let trae = results.iter().find(|r| r.key == "trae_cn").unwrap();
        assert!(matches!(trae.outcome.kind, OutcomeKind::Claimed));
        let qoder_intl = results.iter().find(|r| r.key == "qoder_intl").unwrap();
        assert!(matches!(qoder_intl.outcome.kind, OutcomeKind::Failed { .. }));

        // 第二次不强制：刚签成功的 TRAE 命中缓存。
        let again = backend
            .run(
                &RunRequest {
                    force: false,
                    app: Some("trae_cn".into()),
                    apps: None,
                    allow_relaunch: false,
                },
                &|_| {},
            )
            .unwrap();
        assert!(matches!(
            &again[0].outcome.kind,
            OutcomeKind::AlreadyClaimed { note: Some(n) } if n == "缓存命中"
        ));

        // 强制：重新签到。
        let forced = backend
            .run(
                &RunRequest {
                    force: true,
                    app: Some("trae_cn".into()),
                    apps: None,
                    allow_relaunch: false,
                },
                &|_| {},
            )
            .unwrap();
        assert!(matches!(forced[0].outcome.kind, OutcomeKind::Claimed));
    }

    #[test]
    fn core_backend_saves_auto_checkin_to_state_dir() {
        let dir = std::env::temp_dir().join(format!(
            "agent-checkin-ui-core-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");
        std::fs::write(&cfg, r#"{"auto_discover": false}"#).unwrap();

        let backend = CoreBackend::open(Some(&cfg), Some(&dir), None).unwrap();
        let mut app_times = std::collections::BTreeMap::new();
        app_times.insert("workbuddy".to_string(), (10, 5));
        let custom = AutoCheckinConfig {
            enabled: false,
            hour: 7,
            minute: 20,
            on_start: false,
            app_times,
            relaunch_running: false,
            keep_cdp: true,
        };
        backend.set_auto_checkin(&custom).unwrap();
        assert_eq!(backend.snapshot().unwrap().auto_checkin, custom);
        assert!(dir.join("ui_settings.json").exists());

        let reopened = CoreBackend::open(Some(&cfg), Some(&dir), None).unwrap();
        assert_eq!(reopened.snapshot().unwrap().auto_checkin, custom);
        assert_eq!(reopened.snapshot().unwrap().auto_checkin.time_for("workbuddy"), (10, 5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn demo_backend_persists_auto_checkin_settings() {
        let backend = DemoBackend::with_delay_ms(0);
        let mut app_times = std::collections::BTreeMap::new();
        app_times.insert("trae_cn".to_string(), (10, 15));
        let custom = AutoCheckinConfig {
            enabled: false,
            hour: 6,
            minute: 45,
            on_start: false,
            app_times,
            relaunch_running: true,
            keep_cdp: false,
        };
        backend.set_auto_checkin(&custom).unwrap();
        assert_eq!(backend.snapshot().unwrap().auto_checkin, custom);

        let bad = AutoCheckinConfig {
            enabled: true,
            hour: 24,
            minute: 0,
            on_start: true,
            app_times: Default::default(),
            relaunch_running: true,
            keep_cdp: false,
        };
        assert!(backend.set_auto_checkin(&bad).is_err());
        let mut bad_app = custom.clone();
        bad_app.app_times.insert("trae_cn".into(), (10, 60));
        assert!(backend.set_auto_checkin(&bad_app).is_err());
        assert_eq!(backend.snapshot().unwrap().auto_checkin, custom);
    }
}
