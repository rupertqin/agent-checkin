//! 服务门面：CLI 与外部界面（如 CPUI 子项目）共用的稳定入口。
//! 负责装配配置、应用注册表、状态存储与真实适配器，并暴露只读查询与签到执行两类能力；
//! 调用方无需了解 orchestrator / strategy / cdp / sys 等内部模块。

use std::path::{Path, PathBuf};

use crate::cdp::{CdpBackend, RealCdpBackend};
use crate::config::{self, AutoCheckinConfig, Config, Timeouts};
use crate::discovery::{self, AppPathsStore};
use crate::model::{AppSource, AppSpec};
use crate::orchestrator::{self, AppRunResult};
use crate::registry::{self, AppEntry};
use crate::state::{resolve_state_dir, DayRecord, FileStateStore, StateStore};
use crate::sys::{RealSystemOps, SystemOps};
use crate::timeutil;

/// 供界面展示的应用信息：基础规格 + 安装状态 + 路径来源 + 当日签到记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    pub key: String,
    pub name: String,
    pub app_path: String,
    pub installed: bool,
    /// 当前路径的来源：手动选择 / 配置文件 / 自动扫描 / 默认路径。
    pub source: AppSource,
    pub today: Option<DayRecord>,
}

/// 一次签到请求。`app` 为 `None` 表示全部应用；`apps` 可指定要执行的应用集合（`None` 表示不限制，
/// 用于按应用自动打卡时间只执行到点的应用）；`force` 为 `true` 时忽略当前打卡周期缓存。
/// `allow_relaunch` 表示用户已确认允许退出并重启正在运行但未开 CDP 端口的客户端
/// （还需配置 `auto_checkin_relaunch_running` 开启）；为 `false` 时不退出客户端。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunRequest {
    pub force: bool,
    pub app: Option<String>,
    pub apps: Option<Vec<String>>,
    pub allow_relaunch: bool,
}

/// 一次签到执行的汇总结果。
#[derive(Debug, Clone)]
pub struct RunReport {
    pub results: Vec<AppRunResult>,
    pub state_dir: PathBuf,
    pub today: String,
}

/// 已装配好的签到服务。内部使用真实系统适配器，可跨线程共享（`Send + Sync`）。
pub struct Service {
    entries: Vec<AppEntry>,
    timeouts: Timeouts,
    state: FileStateStore,
    ops: RealSystemOps,
    backend: RealCdpBackend,
    config: Config,
    paths: AppPathsStore,
    scan_dirs: Vec<PathBuf>,
}

impl Service {
    /// 加载配置并装配服务。
    /// 优先级与 CLI 一致：显式 `state_dir` > 环境变量 > 配置 `state_dir` > 旧版 `./logs` > 应用支持目录。
    /// 应用路径按「手动选择 > 配置文件 > 自动扫描 > 内置默认路径」解析。
    /// 配置加载失败返回可读错误，调用方可据此决定退出码或界面提示。
    pub fn open(
        config_path: Option<&Path>,
        state_dir: Option<&Path>,
        max_concurrency: Option<usize>,
    ) -> Result<Service, String> {
        if max_concurrency == Some(0) {
            return Err("max_concurrency 必须大于 0".into());
        }
        let mut cfg = config::load(config_path)?;
        let mut timeouts = cfg.timeouts.clone();
        if let Some(n) = max_concurrency {
            timeouts.max_concurrency = n;
        }
        let state_dir = resolve_state_dir(state_dir, cfg.state_dir.as_deref());
        crate::log::set_log_dir(&state_dir);
        // 状态目录中的界面设置覆盖配置文件中的自动打卡选项。
        if let Some(auto) = config::load_ui_settings(&state_dir) {
            cfg.auto_checkin = auto;
        }
        crate::log::debug("service", &format!("状态目录: {}", state_dir.display()));
        let paths = AppPathsStore::new(&state_dir);
        let (entries, scan_dirs) = build_resolved_entries(&cfg, &paths);
        for entry in &entries {
            crate::log::debug(
                "service",
                &format!(
                    "[{}] app={} binary={}",
                    entry.spec.key, entry.spec.app_path, entry.spec.binary_path
                ),
            );
        }
        Ok(Service {
            entries,
            timeouts,
            state: FileStateStore::new(state_dir),
            ops: RealSystemOps,
            backend: RealCdpBackend,
            config: cfg,
            paths,
            scan_dirs,
        })
    }

    pub fn state_dir(&self) -> &Path {
        self.state.dir()
    }

    /// 当日日期（本地时区，`YYYY-MM-DD`）。
    pub fn today(&self) -> String {
        self.state.today()
    }

    /// 界面常驻运行时的每日自动打卡设置（来自配置，可被界面设置覆盖）。
    pub fn auto_checkin(&self) -> AutoCheckinConfig {
        self.config.auto_checkin.clone()
    }

    /// 保存界面设置（每日自动打卡开关、时间、启动补签），持久化到状态目录 `ui_settings.json`，
    /// 下次启动优先于配置文件生效。
    pub fn set_auto_checkin(&mut self, auto: AutoCheckinConfig) -> Result<(), String> {
        config::save_ui_settings(self.state.dir(), &auto)?;
        self.config.auto_checkin = auto;
        Ok(())
    }

    /// 本次解析实际使用的应用扫描目录（用于界面提示）。
    pub fn scan_dirs(&self) -> Vec<String> {
        self.scan_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    /// 列出全部应用及其安装状态、路径来源、当前打卡周期内的签到记录。
    /// 只读，不触发客户端启动。每个应用的打卡周期以该应用生效的自动打卡时间为日界
    /// （应用单独设置优先，否则使用全局时间），周期起点之前的旧记录不会返回（界面会显示为未签到）。
    pub fn apps(&self) -> Vec<AppInfo> {
        let auto = &self.config.auto_checkin;
        self.entries
            .iter()
            .map(|entry| {
                let (hour, minute) = auto.time_for(&entry.spec.key);
                AppInfo {
                    key: entry.spec.key.clone(),
                    name: entry.spec.name.clone(),
                    app_path: entry.spec.app_path.clone(),
                    installed: self.ops.app_exists(&entry.spec.app_path),
                    source: entry.source,
                    today: self
                        .state
                        .cycle_record(&entry.spec.key, hour, minute),
                }
            })
            .collect()
    }

    /// 在 `keys` 中筛出「此刻真正需要打卡」的应用：已安装、已到各自生效的自动打卡时间、
    /// 且（`force` 或本打卡周期尚未成功签到）。未到时间的应用即使 `force=true` 也不执行，
    /// 已在本周期成功的应用仅在 `force=true` 时重新执行。
    pub fn due_keys(&self, keys: &[String], force: bool) -> Vec<String> {
        let auto = &self.config.auto_checkin;
        let now_minutes = timeutil::local_minutes();
        self.entries
            .iter()
            .filter(|entry| keys.iter().any(|k| k == &entry.spec.key))
            .filter(|entry| {
                let spec = &entry.spec;
                if !self.ops.app_exists(&spec.app_path) {
                    return false;
                }
                let (hour, minute) = auto.time_for(&spec.key);
                if now_minutes < hour * 60 + minute {
                    return false;
                }
                force || !self.state.already_done_in_cycle(&spec.key, hour, minute)
            })
            .map(|entry| entry.spec.key.clone())
            .collect()
    }

    /// 在 `due_keys` 指定的应用中找出「客户端正在运行但未开 CDP 端口」、需要先退出重启才能打卡的应用。
    /// 已打卡（未强制）、未到打卡时间、未安装或 CDP 端口已就绪的应用一律不会返回，因此不会被退出。
    /// 界面据此在退出客户端前向用户确认；CLI 据此跳过需要确认的应用或提示加 `--relaunch-running`。
    pub fn running_without_cdp(&self, keys: &[String], force: bool) -> Vec<String> {
        let due = self.due_keys(keys, force);
        self.entries
            .iter()
            .filter(|entry| due.iter().any(|k| k == &entry.spec.key))
            .filter(|entry| {
                let spec = &entry.spec;
                let has_cdp = self
                    .backend
                    .find_target_ws(spec.port, &spec.url_keywords, self.timeouts.http_timeout())
                    .ok()
                    .flatten()
                    .is_some();
                if has_cdp {
                    return false;
                }
                self.ops.is_running(&spec.binary_path)
            })
            .map(|entry| entry.spec.key.clone())
            .collect()
    }

    /// 手动选择某应用的应用包路径：先校验应用包完整性以及与目标应用的身份匹配
    /// （Bundle ID / 别名），通过后持久化到状态目录 `app_paths.json`。
    pub fn set_app_path(&mut self, key: &str, path: &Path) -> Result<(), String> {
        let spec = self
            .entries
            .iter()
            .find(|e| e.spec.key == key)
            .map(|e| e.spec.clone())
            .ok_or_else(|| format!("未知应用: {key}"))?;
        let normalized = discovery::validate_app_for_spec(path, &spec)?;
        self.paths.set(key, &normalized)?;
        self.reload_entries();
        Ok(())
    }

    /// 清除某应用的手动选择，恢复配置文件 / 自动扫描 / 默认路径。
    pub fn reset_app_path(&mut self, key: &str) -> Result<(), String> {
        if !self.entries.iter().any(|e| e.spec.key == key) {
            return Err(format!("未知应用: {key}"));
        }
        self.paths.remove(key)?;
        self.reload_entries();
        Ok(())
    }

    /// 重新扫描默认应用目录并重新加载手动选择（应用被移动后调用）。
    pub fn rescan(&mut self) {
        self.reload_entries();
    }

    fn reload_entries(&mut self) {
        let (entries, scan_dirs) = build_resolved_entries(&self.config, &self.paths);
        self.entries = entries;
        self.scan_dirs = scan_dirs;
    }

    /// 执行签到。`on_result` 在每个应用完成时回调（可能来自并行工作线程），
    /// 返回结果顺序与注册表一致。未强制时按当前打卡周期（各应用以自己生效的自动打卡
    /// 时刻为日界）判断缓存：周期起点之前的记录不命中缓存，会重新签到。
    pub fn run(
        &self,
        request: &RunRequest,
        on_result: &(dyn Fn(&AppRunResult) + Sync),
    ) -> RunReport {
        let only: Option<Vec<String>> = match (&request.app, &request.apps) {
            (Some(key), _) => Some(vec![key.clone()]),
            (None, Some(keys)) => Some(keys.clone()),
            (None, None) => None,
        };
        let results = orchestrator::run_all_with(
            &self.entries,
            request.force,
            only.as_deref(),
            &self.ops,
            &self.backend,
            &self.state,
            &self.timeouts,
            Some(&self.config.auto_checkin),
            request.allow_relaunch,
            on_result,
        );
        RunReport {
            results,
            state_dir: self.state.dir().to_path_buf(),
            today: self.state.today(),
        }
    }
}

/// 按配置与手动选择解析所有应用的路径与来源。
fn build_resolved_entries(cfg: &Config, paths: &AppPathsStore) -> (Vec<AppEntry>, Vec<PathBuf>) {
    let default_specs: Vec<AppSpec> = registry::default_entries()
        .into_iter()
        .map(|e| e.spec)
        .collect();
    let mut entries = registry::build_entries(cfg);
    let manual = paths.load();
    let mut specs: Vec<AppSpec> = entries.iter().map(|e| e.spec.clone()).collect();
    let (sources, scan_dirs) =
        discovery::resolve_app_paths(&mut specs, &default_specs, cfg, &manual);
    for (entry, spec) in entries.iter_mut().zip(specs.into_iter()) {
        entry.source = sources.get(&spec.key).copied().unwrap_or(AppSource::Default);
        entry.spec = spec;
    }
    (entries, scan_dirs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::OutcomeKind;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "agent-checkin-service-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn missing_apps_config(dir: &Path) -> PathBuf {
        let path = dir.join("config.json");
        let text = r#"{
          "auto_discover": false,
          "apps": {
            "workbuddy": {"app_path": "/nonexistent/workbuddy.app"},
            "workbuddy_intl": {"app_path": "/nonexistent/workbuddy_intl.app"},
            "trae_cn": {"app_path": "/nonexistent/trae_cn.app"},
            "qoder_cn": {"app_path": "/nonexistent/qoder_cn.app"},
            "qoder_intl": {"app_path": "/nonexistent/qoder_intl.app"}
          }
        }"#;
        std::fs::write(&path, text).unwrap();
        path
    }

    fn fake_app(dir: &Path, name: &str, bundle_id: &str, executable: &str) -> PathBuf {
        let app = dir.join(format!("{name}.app"));
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleExecutable</key>
    <string>{executable}</string>
    <key>CFBundleName</key>
    <string>{name}</string>
</dict>
</plist>"#
        );
        std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        let exe_path = app.join("Contents/MacOS").join(executable);
        std::fs::write(&exe_path, b"#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        app
    }

    #[test]
    fn auto_discovers_apps_and_manual_selection_overrides() {
        let dir = temp_dir("discover");
        let scan_dir = dir.join("Applications");
        std::fs::create_dir_all(&scan_dir).unwrap();
        let moved = fake_app(&scan_dir, "WorkBuddy AI", "com.workbuddy.workbuddy-ai", "Electron");
        let picked = fake_app(&dir, "手动选择", "com.qodercn.app", "Qoder CN");
        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            format!(r#"{{"scan_dirs": ["{}"]}}"#, scan_dir.display()),
        )
        .unwrap();

        let mut svc = Service::open(Some(&cfg_path), Some(&dir), None).unwrap();
        let apps = svc.apps();
        let intl = apps.iter().find(|a| a.key == "workbuddy_intl").unwrap();
        assert!(intl.installed);
        assert_eq!(intl.source, AppSource::Scanned);
        assert_eq!(intl.app_path, moved.to_string_lossy());

        // 手动选择 Qoder CN：覆盖默认路径并持久化。
        svc.set_app_path("qoder_cn", &picked).unwrap();
        let apps = svc.apps();
        let qoder_cn = apps.iter().find(|a| a.key == "qoder_cn").unwrap();
        assert!(qoder_cn.installed);
        assert_eq!(qoder_cn.source, AppSource::Manual);
        assert_eq!(qoder_cn.app_path, picked.to_string_lossy());
        assert!(dir.join("app_paths.json").exists());

        // 重新打开服务仍保留手动选择。
        let reopened = Service::open(Some(&cfg_path), Some(&dir), None).unwrap();
        let qoder_cn = reopened
            .apps()
            .into_iter()
            .find(|a| a.key == "qoder_cn")
            .unwrap();
        assert_eq!(qoder_cn.source, AppSource::Manual);

        // 恢复自动检测后不再使用手动路径（按扫描结果或默认路径解析）。
        svc.reset_app_path("qoder_cn").unwrap();
        let qoder_cn = svc
            .apps()
            .into_iter()
            .find(|a| a.key == "qoder_cn")
            .unwrap();
        assert!(matches!(qoder_cn.source, AppSource::Scanned | AppSource::Default));
        assert_ne!(qoder_cn.app_path, picked.to_string_lossy());

        // 校验错误路径、选错应用与未知应用。
        assert!(svc.set_app_path("qoder_cn", Path::new("/missing.app")).is_err());
        let wrong = fake_app(&dir, "WrongApp", "com.tencent.workbuddy.mac", "Electron");
        let err = svc.set_app_path("qoder_cn", &wrong).unwrap_err();
        assert!(err.contains("不匹配"), "err: {err}");
        assert!(svc.set_app_path("nope", &picked).is_err());
        assert!(svc.reset_app_path("nope").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lists_registry_apps_with_install_state() {
        let dir = temp_dir("list");
        let cfg = missing_apps_config(&dir);
        let svc = Service::open(Some(&cfg), Some(&dir), None).unwrap();
        let apps = svc.apps();
        let keys: Vec<&str> = apps.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["workbuddy", "workbuddy_intl", "trae_cn", "qoder_cn", "qoder_intl"]
        );
        assert!(apps.iter().all(|a| !a.installed && a.today.is_none()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_reports_progress_and_persists_records() {
        let dir = temp_dir("run");
        let cfg = missing_apps_config(&dir);
        let svc = Service::open(Some(&cfg), Some(&dir), Some(2)).unwrap();
        let seen = AtomicUsize::new(0);
        let keys = Mutex::new(Vec::new());
        let report = svc.run(
            &RunRequest {
                force: false,
                app: None,
                apps: None,
                allow_relaunch: false,
            },
            &|result| {
                seen.fetch_add(1, Ordering::SeqCst);
                keys.lock().unwrap().push(result.key.clone());
            },
        );
        assert_eq!(seen.load(Ordering::SeqCst), 5);
        assert_eq!(report.results.len(), 5);
        let mut got = keys.into_inner().unwrap();
        got.sort();
        assert_eq!(
            got,
            vec!["qoder_cn", "qoder_intl", "trae_cn", "workbuddy", "workbuddy_intl"]
        );
        for result in &report.results {
            assert!(matches!(result.outcome.kind, OutcomeKind::Failed { .. }));
        }
        let apps = svc.apps();
        for app in &apps {
            let rec = app.today.as_ref().expect("record written");
            assert!(!rec.ok);
            assert_eq!(rec.status, "failed");
            assert_eq!(rec.message, "未安装客户端");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_run_hits_cache_without_force() {
        let dir = temp_dir("cache");
        let cfg = missing_apps_config(&dir);
        let svc = Service::open(Some(&cfg), Some(&dir), None).unwrap();
        // 第一次失败不会写入可命中的成功缓存；这里直接写入一条成功记录模拟已签到。
        let store = FileStateStore::new(&dir);
        store.mark_done(
            "workbuddy",
            &crate::model::CheckinOutcome::claimed(100, crate::model::PointsUnit::Points),
        );
        let report = svc.run(
            &RunRequest {
                force: false,
                app: Some("workbuddy".into()),
                apps: None,
                allow_relaunch: false,
            },
            &|_| {},
        );
        assert_eq!(report.results.len(), 1);
        assert!(matches!(
            &report.results[0].outcome.kind,
            OutcomeKind::AlreadyClaimed { note: Some(note) } if note == "缓存命中"
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycle_cache_rechecks_records_before_auto_time() {
        let dir = temp_dir("cycle");
        let cfg_path = dir.join("config.json");
        let text = r#"{
          "auto_discover": false,
          "auto_checkin_time": "00:00",
          "apps": {
            "workbuddy": {"app_path": "/nonexistent/workbuddy.app"},
            "workbuddy_intl": {"app_path": "/nonexistent/workbuddy_intl.app"},
            "trae_cn": {"app_path": "/nonexistent/trae_cn.app"},
            "qoder_cn": {"app_path": "/nonexistent/qoder_cn.app"},
            "qoder_intl": {"app_path": "/nonexistent/qoder_intl.app"}
          }
        }"#;
        std::fs::write(&cfg_path, text).unwrap();
        let svc = Service::open(Some(&cfg_path), Some(&dir), None).unwrap();
        assert_eq!(svc.auto_checkin().time_label(), "00:00");

        // 旧周期（今天 00:00 之前）的成功记录：列表不返回，执行不命中缓存。
        let today = svc.today();
        let stale = serde_json::json!({
            today.clone(): {
                "workbuddy": { "ok": true, "status": "claimed", "message": "旧周期", "timestamp": "2000-01-01 00:00:00" }
            }
        });
        std::fs::write(
            dir.join("checkin_history.json"),
            serde_json::to_string_pretty(&stale).unwrap(),
        )
        .unwrap();
        let wb = svc
            .apps()
            .into_iter()
            .find(|a| a.key == "workbuddy")
            .unwrap();
        assert!(wb.today.is_none(), "旧周期记录不应作为当前周期记录返回");
        let report = svc.run(
            &RunRequest {
                force: false,
                app: Some("workbuddy".into()),
                apps: None,
                allow_relaunch: false,
            },
            &|_| {},
        );
        assert!(
            matches!(report.results[0].outcome.kind, OutcomeKind::Failed { .. }),
            "旧周期记录不应命中缓存"
        );

        // 新周期内的成功记录：列表返回，执行命中缓存。
        let store = FileStateStore::new(&dir);
        store.mark_done(
            "workbuddy",
            &crate::model::CheckinOutcome::claimed(100, crate::model::PointsUnit::Points),
        );
        let wb = svc
            .apps()
            .into_iter()
            .find(|a| a.key == "workbuddy")
            .unwrap();
        assert!(wb.today.as_ref().is_some_and(|r| r.ok));
        let report = svc.run(
            &RunRequest {
                force: false,
                app: Some("workbuddy".into()),
                apps: None,
                allow_relaunch: false,
            },
            &|_| {},
        );
        assert!(matches!(
            &report.results[0].outcome.kind,
            OutcomeKind::AlreadyClaimed { note: Some(note) } if note == "缓存命中"
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_app_auto_time_controls_cycle_and_subset_filter() {
        let dir = temp_dir("per-app");
        let cfg_path = dir.join("config.json");
        let text = r#"{
          "auto_discover": false,
          "auto_checkin_time": "00:00",
          "auto_checkin_app_times": {"workbuddy": "00:01"},
          "apps": {
            "workbuddy": {"app_path": "/nonexistent/workbuddy.app"},
            "workbuddy_intl": {"app_path": "/nonexistent/workbuddy_intl.app"},
            "trae_cn": {"app_path": "/nonexistent/trae_cn.app"},
            "qoder_cn": {"app_path": "/nonexistent/qoder_cn.app"},
            "qoder_intl": {"app_path": "/nonexistent/qoder_intl.app"}
          }
        }"#;
        std::fs::write(&cfg_path, text).unwrap();
        let svc = Service::open(Some(&cfg_path), Some(&dir), None).unwrap();
        assert_eq!(svc.auto_checkin().time_for("workbuddy"), (0, 1));
        assert_eq!(svc.auto_checkin().time_for("trae_cn"), (0, 0));

        // 今天 00:00:30 的记录：对全局 00:00 周期有效，对 workbuddy 单独的 00:01 周期已过期。
        let today = svc.today();
        let record = serde_json::json!({
            today.clone(): {
                "workbuddy": {"ok": true, "status": "claimed", "message": "刚签", "timestamp": format!("{today} 00:00:30")},
                "trae_cn": {"ok": true, "status": "claimed", "message": "刚签", "timestamp": format!("{today} 00:00:30")}
            }
        });
        std::fs::write(
            dir.join("checkin_history.json"),
            serde_json::to_string_pretty(&record).unwrap(),
        )
        .unwrap();

        // 仅在已过 00:01（新周期已开始）时可区分两个应用的周期起点。
        if crate::timeutil::local_minutes() >= 1 {
            let apps = svc.apps();
            let wb = apps.iter().find(|a| a.key == "workbuddy").unwrap();
            let trae = apps.iter().find(|a| a.key == "trae_cn").unwrap();
            assert!(
                wb.today.is_none(),
                "workbuddy 周期从 00:01 开始，00:00:30 的记录已过期"
            );
            assert!(
                trae.today.is_some(),
                "trae_cn 周期从 00:00 开始，00:00:30 的记录仍有效"
            );
            // 执行时缓存判定同样按应用时间，且只执行 apps 指定的子集。
            let report = svc.run(
                &RunRequest {
                    force: false,
                    app: None,
                    apps: Some(vec!["workbuddy".into(), "trae_cn".into()]),
                    allow_relaunch: false,
                },
                &|_| {},
            );
            assert_eq!(report.results.len(), 2);
            let wb = report.results.iter().find(|r| r.key == "workbuddy").unwrap();
            let trae = report.results.iter().find(|r| r.key == "trae_cn").unwrap();
            assert!(
                matches!(wb.outcome.kind, OutcomeKind::Failed { .. }),
                "workbuddy 旧周期记录应重新签到"
            );
            assert!(matches!(
                &trae.outcome.kind,
                OutcomeKind::AlreadyClaimed { note: Some(note) } if note == "缓存命中"
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_auto_checkin_settings_persist_and_override_config() {
        let dir = temp_dir("ui-settings");
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"auto_checkin_time": "07:15"}"#).unwrap();
        let mut svc = Service::open(Some(&cfg_path), Some(&dir), None).unwrap();
        assert_eq!(svc.auto_checkin().time_label(), "07:15");
        assert!(svc.auto_checkin().enabled);

        let mut app_times = std::collections::BTreeMap::new();
        app_times.insert("workbuddy".to_string(), (10, 5));
        let custom = AutoCheckinConfig {
            enabled: false,
            hour: 9,
            minute: 40,
            on_start: false,
            app_times,
            relaunch_running: false,
            keep_cdp: true,
        };
        svc.set_auto_checkin(custom.clone()).unwrap();
        assert_eq!(svc.auto_checkin(), custom);
        assert!(config::ui_settings_path(&dir).exists());

        // 重新打开服务：界面设置（含按应用时间）优先于配置文件。
        let reopened = Service::open(Some(&cfg_path), Some(&dir), None).unwrap();
        assert_eq!(reopened.auto_checkin(), custom);
        assert_eq!(reopened.auto_checkin().time_for("workbuddy"), (10, 5));
        assert_eq!(reopened.auto_checkin().time_for("trae_cn"), (9, 40));
        assert!(!reopened.auto_checkin().relaunch_running);
        assert!(reopened.auto_checkin().keep_cdp);

        // 越界时间被拒绝，不改变当前设置。
        let bad = AutoCheckinConfig {
            enabled: true,
            hour: 23,
            minute: 60,
            on_start: true,
            app_times: Default::default(),
            relaunch_running: true,
            keep_cdp: false,
        };
        assert!(svc.set_auto_checkin(bad).is_err());
        let mut bad_app = custom.clone();
        bad_app.app_times.insert("trae_cn".into(), (24, 0));
        let err = svc.set_auto_checkin(bad_app).unwrap_err();
        assert!(err.contains("trae_cn"), "err: {err}");
        assert_eq!(svc.auto_checkin(), custom);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_missing_config_and_zero_concurrency() {
        let dir = temp_dir("bad");
        assert!(Service::open(Some(Path::new("/nonexistent/config.json")), Some(&dir), None).is_err());
        let cfg = missing_apps_config(&dir);
        assert!(Service::open(Some(&cfg), Some(&dir), Some(0)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
