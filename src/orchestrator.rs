//! 编排层：并行分批执行各应用签到，负责生命周期、缓存、超时、进程清理与结果汇总。

use std::time::{Duration, Instant};

use crate::cdp::CdpBackend;
use crate::config::Timeouts;
use crate::log;
use crate::model::CheckinOutcome;
use crate::present;
use crate::registry::AppEntry;
use crate::state::StateStore;
use crate::strategy::CheckinContext;
use crate::sys::SystemOps;

#[derive(Debug, Clone)]
pub struct AppRunResult {
    pub key: String,
    pub name: String,
    pub outcome: CheckinOutcome,
}

/// 本次拉起的客户端进程清理守卫：无论成功、失败还是提前返回都会触发 quit_by_port。
struct LaunchGuard<'a> {
    port: u16,
    ops: &'a dyn SystemOps,
}

impl Drop for LaunchGuard<'_> {
    fn drop(&mut self) {
        self.ops.quit_by_port(self.port);
    }
}

pub fn run_all(
    entries: &[AppEntry],
    force: bool,
    only: Option<&str>,
    ops: &dyn SystemOps,
    backend: &dyn CdpBackend,
    state: &dyn StateStore,
    timeouts: &Timeouts,
) -> Vec<AppRunResult> {
    let selected: Vec<&AppEntry> = entries
        .iter()
        .filter(|e| only.map_or(true, |k| k == e.spec.key))
        .collect();
    if selected.is_empty() {
        if let Some(key) = only {
            log::warn("main", &format!("未找到应用: {key}"));
        }
        return Vec::new();
    }

    let run_deadline = Instant::now() + timeouts.global_timeout();
    let batch_size = timeouts.max_concurrency.max(1);
    let mut results = Vec::with_capacity(selected.len());

    for chunk in selected.chunks(batch_size) {
        let chunk_results: Vec<AppRunResult> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|entry| {
                    let entry: &AppEntry = entry;
                    scope.spawn(move || {
                        run_app(entry, force, ops, backend, state, timeouts, run_deadline)
                    })
                })
                .collect();
            handles
                .into_iter()
                .zip(chunk.iter())
                .map(|(handle, entry)| match handle.join() {
                    Ok(result) => result,
                    Err(_) => AppRunResult {
                        key: entry.spec.key.clone(),
                        name: entry.spec.name.clone(),
                        outcome: CheckinOutcome::failed("执行异常"),
                    },
                })
                .collect()
        });
        results.extend(chunk_results);
    }
    results
}

fn run_app(
    entry: &AppEntry,
    force: bool,
    ops: &dyn SystemOps,
    backend: &dyn CdpBackend,
    state: &dyn StateStore,
    timeouts: &Timeouts,
    run_deadline: Instant,
) -> AppRunResult {
    let started = Instant::now();
    let spec = &entry.spec;
    let outcome = if !force && state.already_done_today(&spec.key) {
        CheckinOutcome::already_with_note("缓存命中")
    } else {
        let outcome = if !ops.app_exists(&spec.app_path) {
            CheckinOutcome::failed("未安装客户端")
        } else {
            run_checkin(entry, ops, backend, timeouts, run_deadline)
        };
        state.mark_done(&spec.key, &outcome);
        outcome
    };
    let message = present::render(&outcome);
    log::info(
        &spec.name,
        &format!("{message} ({}ms)", started.elapsed().as_millis()),
    );
    AppRunResult {
        key: spec.key.clone(),
        name: spec.name.clone(),
        outcome,
    }
}

fn run_checkin(
    entry: &AppEntry,
    ops: &dyn SystemOps,
    backend: &dyn CdpBackend,
    timeouts: &Timeouts,
    run_deadline: Instant,
) -> CheckinOutcome {
    let spec = &entry.spec;
    let remaining = || run_deadline.saturating_duration_since(Instant::now());
    if remaining().is_zero() {
        return CheckinOutcome::failed("执行超时");
    }

    let mut port = spec.port;
    let mut ws_url = match backend.find_target_ws(port, &spec.url_keywords, timeouts.http_timeout())
    {
        Ok(v) => v,
        Err(e) => {
            log::debug(&spec.key, &format!("CDP 探测未就绪: {e}"));
            None
        }
    };
    let mut guard: Option<LaunchGuard> = None;

    if ws_url.is_none() {
        if ops.is_running(&spec.binary_path) {
            return CheckinOutcome::failed(
                "客户端已运行但未开 CDP 端口，需退出后由脚本重拉（或手动加 --remote-debugging-port）",
            );
        }
        if ops.port_in_use(port) {
            match ops.free_port() {
                Some(free) if free != port => {
                    log::info(
                        &spec.key,
                        &format!("端口 {port} 被占用，改用空闲端口 {free}"),
                    );
                    port = free;
                }
                Some(_) => {}
                None => return CheckinOutcome::failed("启动客户端失败"),
            }
        }
        log::info(
            &spec.key,
            &format!("[{}] 后台启动 (CDP {})...", spec.name, port),
        );
        if let Err(e) = ops.launch_with_cdp(&spec.app_path, port) {
            log::warn(&spec.key, &format!("启动客户端失败: {e}"));
            return CheckinOutcome::failed("启动客户端失败");
        }
        guard = Some(LaunchGuard { port, ops });
        let wait = timeouts.wait_ready().min(remaining());
        match backend.wait_for_target(port, &spec.url_keywords, wait, timeouts.poll_interval()) {
            Some(url) => ws_url = Some(url),
            None => return CheckinOutcome::failed(format!("CDP 端口 {} 就绪超时", port)),
        }
    }

    let ws_url = ws_url.expect("ws_url checked above");
    let connect_timeout = timeouts
        .cdp_connect_timeout()
        .min(remaining().max(Duration::from_millis(50)));
    let mut client = match backend.connect(&ws_url, connect_timeout, timeouts.cdp_call_timeout()) {
        Ok(client) => client,
        Err(e) => {
            log::warn(&spec.key, &format!("CDP WebSocket 连接失败: {e}"));
            return CheckinOutcome::failed("CDP WebSocket 连接失败");
        }
    };

    let outcome = {
        let mut ctx = CheckinContext {
            client: client.as_mut(),
            timeouts,
            deadline: run_deadline,
        };
        if remaining().is_zero() {
            CheckinOutcome::failed("执行超时")
        } else {
            entry.strategy.checkin(&mut ctx)
        }
    };

    drop(client);
    drop(guard);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdp::{CdpClient, CdpError};
    use crate::model::{OutcomeKind, PointsUnit};
    use crate::strategy::CheckinStrategy;
    use std::collections::HashSet;
    use std::sync::Mutex;

    struct DummyClient;

    impl CdpClient for DummyClient {
        fn evaluate(&mut self, _expr: &str) -> Result<Option<serde_json::Value>, CdpError> {
            Err(CdpError::NoValue)
        }
        fn evaluate_in(
            &mut self,
            _expr: &str,
            _context_id: Option<u64>,
        ) -> Result<Option<serde_json::Value>, CdpError> {
            Err(CdpError::NoValue)
        }
        fn frame_urls(&mut self) -> Result<Vec<(String, String)>, CdpError> {
            Ok(Vec::new())
        }
        fn isolated_context(
            &mut self,
            _frame_id: &str,
            _world_name: &str,
        ) -> Result<Option<u64>, CdpError> {
            Ok(None)
        }
        fn iframe_targets(&mut self) -> Result<Vec<(String, String)>, CdpError> {
            Ok(Vec::new())
        }
        fn evaluate_in_target(
            &mut self,
            _target_id: &str,
            _expr: &str,
        ) -> Result<Option<serde_json::Value>, CdpError> {
            Err(CdpError::NoValue)
        }
    }

    struct TestStrategy(CheckinOutcome);

    impl CheckinStrategy for TestStrategy {
        fn checkin(&self, _ctx: &mut CheckinContext) -> CheckinOutcome {
            self.0.clone()
        }
    }

    #[derive(Default)]
    struct MockOps {
        app_exists: bool,
        running: bool,
        launch_fails: bool,
        port_busy: bool,
        free_port: Option<u16>,
        launched: Mutex<Vec<u16>>,
        quit: Mutex<Vec<u16>>,
        notifications: Mutex<Vec<(String, String)>>,
    }

    impl SystemOps for MockOps {
        fn app_exists(&self, _app_path: &str) -> bool {
            self.app_exists
        }
        fn is_running(&self, _binary_path: &str) -> bool {
            self.running
        }
        fn launch_with_cdp(&self, _app_path: &str, port: u16) -> Result<(), String> {
            if self.launch_fails {
                return Err("boom".into());
            }
            self.launched.lock().unwrap().push(port);
            Ok(())
        }
        fn quit_by_port(&self, port: u16) {
            self.quit.lock().unwrap().push(port);
        }
        fn notify(&self, title: &str, message: &str) {
            self.notifications
                .lock()
                .unwrap()
                .push((title.to_string(), message.to_string()));
        }
        fn port_in_use(&self, _port: u16) -> bool {
            self.port_busy
        }
        fn free_port(&self) -> Option<u16> {
            self.free_port
        }
    }

    struct MockBackend {
        initial_target: Option<String>,
        wait_target: Option<String>,
        connect_fails: bool,
    }

    impl CdpBackend for MockBackend {
        fn find_target_ws(
            &self,
            _port: u16,
            _keywords: &[String],
            _timeout: Duration,
        ) -> Result<Option<String>, CdpError> {
            Ok(self.initial_target.clone())
        }
        fn wait_for_target(
            &self,
            _port: u16,
            _keywords: &[String],
            _timeout: Duration,
            _poll_interval: Duration,
        ) -> Option<String> {
            self.wait_target.clone()
        }
        fn connect(
            &self,
            _ws_url: &str,
            _connect_timeout: Duration,
            _call_timeout: Duration,
        ) -> Result<Box<dyn CdpClient>, CdpError> {
            if self.connect_fails {
                Err(CdpError::Connect("refused".into()))
            } else {
                Ok(Box::new(DummyClient))
            }
        }
    }

    struct MockState {
        done: Mutex<HashSet<String>>,
        marked: Mutex<Vec<(String, CheckinOutcome)>>,
    }

    impl MockState {
        fn new(done_keys: &[&str]) -> Self {
            let done = done_keys.iter().map(|s| s.to_string()).collect();
            Self {
                done: Mutex::new(done),
                marked: Mutex::new(Vec::new()),
            }
        }
    }

    impl StateStore for MockState {
        fn today(&self) -> String {
            "2026-12-30".into()
        }
        fn already_done_today(&self, key: &str) -> bool {
            self.done.lock().unwrap().contains(key)
        }
        fn mark_done(&self, key: &str, outcome: &CheckinOutcome) {
            self.marked
                .lock()
                .unwrap()
                .push((key.to_string(), outcome.clone()));
        }
    }

    fn entry(key: &str, outcome: CheckinOutcome) -> AppEntry {
        AppEntry {
            spec: crate::model::AppSpec {
                key: key.into(),
                name: format!("Name-{key}"),
                app_path: format!("/Applications/{key}.app"),
                binary_path: format!("/Applications/{key}.app/Contents/MacOS/Electron"),
                port: 19000,
                url_keywords: vec!["kw".into()],
            },
            strategy: Box::new(TestStrategy(outcome)),
        }
    }

    fn fast_timeouts() -> Timeouts {
        Timeouts {
            poll_interval_ms: 10,
            wait_ready_ms: 100,
            bridge_timeout_ms: 100,
            settle_timeout_ms: 100,
            ..Timeouts::default()
        }
    }

    fn run_one(
        entry: &AppEntry,
        force: bool,
        ops: &MockOps,
        backend: &MockBackend,
        state: &MockState,
    ) -> AppRunResult {
        let mut results = run_all(
            std::slice::from_ref(entry),
            force,
            None,
            ops,
            backend,
            state,
            &fast_timeouts(),
        );
        results.remove(0)
    }

    #[test]
    fn cache_hit_skips_app_check_and_launch() {
        let ops = MockOps::default();
        let backend = MockBackend {
            initial_target: None,
            wait_target: None,
            connect_fails: false,
        };
        let state = MockState::new(&["workbuddy"]);
        let e = entry("workbuddy", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let result = run_one(&e, false, &ops, &backend, &state);
        assert_eq!(present::render(&result.outcome), "今日已签（缓存命中）");
        assert!(ops.launched.lock().unwrap().is_empty());
        assert!(ops.quit.lock().unwrap().is_empty());
        assert!(state.marked.lock().unwrap().is_empty());
    }

    #[test]
    fn force_ignores_cache_and_runs_strategy() {
        let ops = MockOps {
            app_exists: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            wait_target: None,
            connect_fails: false,
        };
        let state = MockState::new(&["workbuddy"]);
        let e = entry("workbuddy", CheckinOutcome::claimed(100, PointsUnit::Points));
        let result = run_one(&e, true, &ops, &backend, &state);
        assert_eq!(present::render(&result.outcome), "签到成功 +100 积分");
        assert!(ops.quit.lock().unwrap().is_empty());
    }

    #[test]
    fn not_installed_returns_legacy_message() {
        let ops = MockOps::default();
        let backend = MockBackend {
            initial_target: None,
            wait_target: None,
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("workbuddy", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let result = run_one(&e, false, &ops, &backend, &state);
        assert_eq!(present::render(&result.outcome), "未安装客户端");
        let marked = state.marked.lock().unwrap();
        assert_eq!(marked.len(), 1);
        assert!(!marked[0].1.ok());
    }

    #[test]
    fn running_without_cdp_port_returns_legacy_message() {
        let ops = MockOps {
            app_exists: true,
            running: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: None,
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let result = run_one(&e, false, &ops, &backend, &state);
        assert_eq!(
            present::render(&result.outcome),
            "客户端已运行但未开 CDP 端口，需退出后由脚本重拉（或手动加 --remote-debugging-port）"
        );
    }

    #[test]
    fn launch_failure_does_not_quit() {
        let ops = MockOps {
            app_exists: true,
            launch_fails: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: None,
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let result = run_one(&e, false, &ops, &backend, &state);
        assert_eq!(present::render(&result.outcome), "启动客户端失败");
        assert!(ops.quit.lock().unwrap().is_empty());
    }

    #[test]
    fn wait_timeout_cleans_up_launched_process_via_guard() {
        let ops = MockOps {
            app_exists: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: None,
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("qoder_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let result = run_one(&e, false, &ops, &backend, &state);
        assert_eq!(present::render(&result.outcome), "CDP 端口 19000 就绪超时");
        assert_eq!(*ops.quit.lock().unwrap(), vec![19000]);
    }

    #[test]
    fn busy_port_picks_free_port_and_cleans_it_up() {
        let ops = MockOps {
            app_exists: true,
            port_busy: true,
            free_port: Some(20001),
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:20001/devtools/page/1".into()),
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("qoder_cn", CheckinOutcome::claimed(50, PointsUnit::Credits));
        let result = run_one(&e, false, &ops, &backend, &state);
        assert_eq!(present::render(&result.outcome), "签到成功 +50 Credits");
        assert_eq!(*ops.launched.lock().unwrap(), vec![20001]);
        assert_eq!(*ops.quit.lock().unwrap(), vec![20001]);
    }

    #[test]
    fn connect_failure_cleans_up_launched_process() {
        let ops = MockOps {
            app_exists: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: true,
        };
        let state = MockState::new(&[]);
        let e = entry("workbuddy", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let result = run_one(&e, false, &ops, &backend, &state);
        assert_eq!(present::render(&result.outcome), "CDP WebSocket 连接失败");
        assert_eq!(*ops.quit.lock().unwrap(), vec![19000]);
    }

    #[test]
    fn parallel_batches_preserve_registry_order_and_filter() {
        let ops = MockOps {
            app_exists: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            wait_target: None,
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let entries: Vec<AppEntry> = ["a", "b", "c", "d"]
            .iter()
            .map(|k| {
                entry(
                    k,
                    CheckinOutcome {
                        kind: OutcomeKind::Claimed,
                        points: Some(1),
                        streak_days: None,
                        remaining: None,
                        unit: Some(PointsUnit::Credits),
                    },
                )
            })
            .collect();
        let mut timeouts = fast_timeouts();
        timeouts.max_concurrency = 2;
        let results = run_all(&entries, false, None, &ops, &backend, &state, &timeouts);
        let keys: Vec<&str> = results.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, vec!["a", "b", "c", "d"]);

        let only = run_all(&entries, false, Some("c"), &ops, &backend, &state, &timeouts);
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].key, "c");

        let none = run_all(&entries, false, Some("missing"), &ops, &backend, &state, &timeouts);
        assert!(none.is_empty());
    }
}
