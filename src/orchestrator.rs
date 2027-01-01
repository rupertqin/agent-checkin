//! 编排层：并行分批执行各应用签到，负责生命周期、缓存、超时、进程清理与结果汇总。

use std::time::{Duration, Instant};

use crate::cdp::CdpBackend;
use crate::config::{AutoCheckinConfig, Timeouts};
use crate::log;
use crate::model::CheckinOutcome;
use crate::present;
use crate::registry::AppEntry;
use crate::state::StateStore;
use crate::strategy::CheckinContext;
use crate::sys::SystemOps;
use crate::timeutil;

#[derive(Debug, Clone)]
pub struct AppRunResult {
    pub key: String,
    pub name: String,
    pub outcome: CheckinOutcome,
}

/// 本次拉起的客户端进程清理守卫：无论成功、失败还是提前返回都会触发 quit_by_port；
/// 仅当用户选择保留 CDP 实例继续作为客户端运行时才解除武装。
struct LaunchGuard<'a> {
    port: u16,
    ops: &'a dyn SystemOps,
    armed: bool,
}

impl Drop for LaunchGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !self.ops.quit_by_port(self.port) {
            log::warn(
                "sys",
                &format!(
                    "清理临时 CDP 实例失败（端口 {}），可能仍有客户端进程残留",
                    self.port
                ),
            );
        }
    }
}

/// 已打开客户端「退出 → 带 CDP 重启 → 签到」流程的恢复守卫：无论成功、失败还是提前返回，
/// 签到结束后都以正常方式（不带调试端口）重新打开客户端，恢复用户原先的状态。
/// 若保留带 CDP 的实例作为恢复后的客户端，则解除武装，避免重复打开。
struct RestoreGuard<'a> {
    app_path: &'a str,
    binary_path: &'a str,
    ops: &'a dyn SystemOps,
    armed: bool,
}

impl Drop for RestoreGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        const ATTEMPTS: usize = 3;
        for attempt in 1..=ATTEMPTS {
            match self.ops.open_app(self.app_path) {
                Ok(()) => {
                    // `open` 成功只代表已发起启动，等待应用进程真正出现，避免把「已请求打开」误判为恢复成功。
                    if wait_until_running(self.ops, self.binary_path, Duration::from_millis(2500)) {
                        return;
                    }
                    log::warn(
                        "sys",
                        &format!(
                            "重新打开客户端后未检测到进程（第 {attempt} 次）: {}",
                            self.app_path
                        ),
                    );
                }
                Err(e) => log::warn(
                    "sys",
                    &format!(
                        "重新打开客户端失败（第 {attempt} 次）{}: {e}",
                        self.app_path
                    ),
                ),
            }
            if attempt < ATTEMPTS {
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        let message = format!(
            "客户端原本处于打开状态，签到结束后自动恢复失败，请手动打开: {}",
            self.app_path
        );
        log::warn("sys", &message);
        self.ops.notify("agent-checkin", &message);
    }
}

/// 轮询等待应用进程出现（用于校验 `open_app` 是否真的把客户端恢复起来）。
fn wait_until_running(ops: &dyn SystemOps, binary_path: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if ops.is_running(binary_path) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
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
    let only: Option<Vec<String>> = only.map(|key| vec![key.to_string()]);
    run_all_with(
        entries,
        force,
        only.as_deref(),
        ops,
        backend,
        state,
        timeouts,
        None,
        false,
        &|_| {},
    )
}

/// 与 `run_all` 行为一致，并在每个应用完成时回调 `on_result`（可能来自并行工作线程）。
/// CLI 传入空回调；UI 用它在后台任务中实时刷新各应用进度。
///
/// `only` 为要执行的应用 key 列表（`None` 表示全部）；`cycle` 提供自动打卡配置时，
/// 缓存判定按各应用生效的自动打卡时刻（`time_for`）作为打卡周期日界进行——周期起点
/// 之前的记录不再命中缓存，需要重新签到；为 `None` 时按自然日判定。
/// `allow_relaunch` 表示用户已确认允许退出并重启正在运行但未开 CDP 端口的客户端
/// （同时还需配置项 `auto_checkin_relaunch_running` 开启）；为 `false` 时保持旧行为，
/// 直接返回失败而不退出客户端。
pub fn run_all_with(
    entries: &[AppEntry],
    force: bool,
    only: Option<&[String]>,
    ops: &dyn SystemOps,
    backend: &dyn CdpBackend,
    state: &dyn StateStore,
    timeouts: &Timeouts,
    cycle: Option<&AutoCheckinConfig>,
    allow_relaunch: bool,
    on_result: &(dyn Fn(&AppRunResult) + Sync),
) -> Vec<AppRunResult> {
    let selected: Vec<&AppEntry> = entries
        .iter()
        .filter(|e| only.map_or(true, |keys| keys.iter().any(|k| k == &e.spec.key)))
        .collect();
    if selected.is_empty() {
        if let Some(keys) = only {
            log::warn("main", &format!("未找到应用: {}", keys.join(", ")));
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
                        let result = run_app(
                            entry,
                            force,
                            ops,
                            backend,
                            state,
                            timeouts,
                            cycle,
                            allow_relaunch,
                            run_deadline,
                        );
                        on_result(&result);
                        result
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
    cycle: Option<&AutoCheckinConfig>,
    allow_relaunch: bool,
    run_deadline: Instant,
) -> AppRunResult {
    let started = Instant::now();
    let spec = &entry.spec;
    // 打卡周期内已成功签到才命中缓存：过了该应用的自动打卡时刻后，周期起点之前的记录需要重新签到。
    let cached = !force
        && match cycle {
            Some(auto) => {
                let (hour, minute) = auto.time_for(&spec.key);
                state.already_done_in_cycle(&spec.key, hour, minute)
            }
            None => state.already_done_today(&spec.key),
        };
    let outcome = if cached {
        CheckinOutcome::already_with_note("缓存命中")
    } else {
        let outcome = if !ops.app_exists(&spec.app_path) {
            CheckinOutcome::failed("未安装客户端")
        } else {
            // 只有到达该应用自己的打卡时间，且用户已确认允许重启时，才可能退出已打开的客户端。
            // 未到打卡时间的应用即使被上层传入 allow_relaunch=true，也绝不退出。
            let due = cycle.map_or(true, |auto| {
                let (hour, minute) = auto.time_for(&spec.key);
                timeutil::local_minutes() >= hour * 60 + minute
            });
            let relaunch_running =
                allow_relaunch && due && cycle.is_some_and(|auto| auto.relaunch_running);
            let keep_cdp = cycle.is_some_and(|auto| auto.keep_cdp);
            run_checkin(
                entry,
                ops,
                backend,
                timeouts,
                run_deadline,
                relaunch_running,
                keep_cdp,
            )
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
    relaunch_running: bool,
    keep_cdp: bool,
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
    // 声明顺序：restore 在前、guard 在后。Rust 局部变量按声明逆序析构，因此提前返回或
    // panic 展开时也会先由 guard 关闭带 CDP 的临时实例，再由 restore 重新打开客户端，
    // 避免在临时实例仍占用单实例锁时重开导致恢复失败。
    let mut restore: Option<RestoreGuard> = None;
    let mut guard: Option<LaunchGuard> = None;

    if ws_url.is_none() {
        if ops.is_running(&spec.binary_path) {
            if !relaunch_running {
                return CheckinOutcome::failed(
                    "客户端已运行但未开 CDP 端口，需退出后由脚本重拉（或手动加 --remote-debugging-port）",
                );
            }
            // 已打开的客户端无法事后开启 CDP 端口：先退出它，再带调试端口重启完成签到，
            // 签到结束后由 RestoreGuard 以正常方式重新打开。
            log::info(
                &spec.key,
                &format!("[{}] 客户端已运行但未开 CDP 端口，退出后带调试端口重启打卡", spec.name),
            );
            if !ops.quit_running(&spec.binary_path) {
                return CheckinOutcome::failed("无法退出已运行的客户端，请手动退出后重试");
            }
            restore = Some(RestoreGuard {
                app_path: &spec.app_path,
                binary_path: &spec.binary_path,
                ops,
                armed: true,
            });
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
        guard = Some(LaunchGuard {
            port,
            ops,
            armed: true,
        });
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
            now_minutes: timeutil::local_minutes(),
            ops: Some(ops),
        };
        if remaining().is_zero() {
            CheckinOutcome::failed("执行超时")
        } else {
            entry.strategy.checkin(&mut ctx)
        }
    };

    drop(client);
    if keep_cdp && restore.is_some() {
        // 用户选择「保留 CDP 实例」：此带调试端口的实例就是恢复后的客户端，
        // 不再清理端口，也不再以正常方式重复打开（只对原本已打开的客户端生效）。
        if let Some(g) = guard.as_mut() {
            g.armed = false;
        }
        if let Some(r) = restore.as_mut() {
            r.armed = false;
        }
    }
    drop(guard);
    drop(restore);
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
        /// `quit_running` 模拟：是否退出失败（默认成功退出并把 `stopped` 置真）。
        quit_fails: bool,
        stopped: std::sync::atomic::AtomicBool,
        quit_running_calls: Mutex<Vec<String>>,
        reopened: Mutex<Vec<String>>,
    }

    impl SystemOps for MockOps {
        fn app_exists(&self, _app_path: &str) -> bool {
            self.app_exists
        }
        fn is_running(&self, _binary_path: &str) -> bool {
            self.running && !self.stopped.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn launch_with_cdp(&self, _app_path: &str, port: u16) -> Result<(), String> {
            if self.launch_fails {
                return Err("boom".into());
            }
            self.launched.lock().unwrap().push(port);
            // 新拉起的实例在运行中，覆盖此前 quit_running 的 stopped 标记。
            self.stopped
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn quit_by_port(&self, port: u16) -> bool {
            self.quit.lock().unwrap().push(port);
            true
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
        fn quit_running(&self, binary_path: &str) -> bool {
            self.quit_running_calls
                .lock()
                .unwrap()
                .push(binary_path.to_string());
            if self.quit_fails {
                return false;
            }
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
            true
        }
        fn open_app(&self, app_path: &str) -> Result<(), String> {
            self.reopened.lock().unwrap().push(app_path.to_string());
            self.stopped
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(())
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
                bundle_ids: vec![],
                aliases: vec![],
            },
            strategy: Box::new(TestStrategy(outcome)),
            source: crate::model::AppSource::Default,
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
    fn cycle_cache_rechecks_records_before_scheduled_time() {
        struct CycleState {
            today_done: bool,
            cycle_done: bool,
        }
        impl StateStore for CycleState {
            fn today(&self) -> String {
                "2026-12-31".into()
            }
            fn already_done_today(&self, _key: &str) -> bool {
                self.today_done
            }
            fn mark_done(&self, _key: &str, _outcome: &CheckinOutcome) {}
            fn already_done_in_cycle(&self, key: &str, hour: u32, minute: u32) -> bool {
                // 使用应用级覆盖时间（workbuddy 单独设置为 10:05），而非全局 09:00。
                assert_eq!(key, "workbuddy");
                assert_eq!((hour, minute), (10, 5));
                self.cycle_done
            }
        }

        let ops = MockOps {
            app_exists: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            wait_target: None,
            connect_fails: false,
        };
        let e = entry("workbuddy", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let mut auto = AutoCheckinConfig {
            enabled: true,
            hour: 9,
            minute: 0,
            on_start: true,
            app_times: Default::default(),
            relaunch_running: true,
            keep_cdp: false,
        };
        auto.app_times.insert("workbuddy".into(), (10, 5));

        // 当日有成功记录但不在当前周期内（早于自动打卡时刻）：忽略缓存重新签到。
        let state = CycleState {
            today_done: true,
            cycle_done: false,
        };
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto),
            false,
            &|_| {},
        );
        assert!(matches!(results[0].outcome.kind, OutcomeKind::Claimed));

        // 当前周期内已签到：命中缓存，不启动客户端。
        let state = CycleState {
            today_done: true,
            cycle_done: true,
        };
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto),
            false,
            &|_| {},
        );
        assert!(matches!(
            &results[0].outcome.kind,
            OutcomeKind::AlreadyClaimed { note: Some(note) } if note == "缓存命中"
        ));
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
        assert!(ops.quit_running_calls.lock().unwrap().is_empty());
        assert!(ops.reopened.lock().unwrap().is_empty());
    }

    fn auto_config(relaunch_running: bool) -> AutoCheckinConfig {
        auto_config_with(relaunch_running, false)
    }

    fn auto_config_with(relaunch_running: bool, keep_cdp: bool) -> AutoCheckinConfig {
        AutoCheckinConfig {
            enabled: true,
            hour: 0,
            minute: 0,
            on_start: true,
            app_times: Default::default(),
            relaunch_running,
            keep_cdp,
        }
    }

    #[test]
    fn relaunch_running_restarts_open_client_then_restores_it() {
        let ops = MockOps {
            app_exists: true,
            running: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto_config(true)),
            true,
            &|_| {},
        );
        assert!(matches!(results[0].outcome.kind, OutcomeKind::Claimed));
        // 已运行客户端先被退出，再带 CDP 端口重启，签到后清理并用正常方式重新打开。
        assert_eq!(*ops.quit_running_calls.lock().unwrap(), vec![e.spec.binary_path.clone()]);
        assert_eq!(*ops.launched.lock().unwrap(), vec![19000]);
        assert_eq!(*ops.quit.lock().unwrap(), vec![19000]);
        assert_eq!(*ops.reopened.lock().unwrap(), vec![e.spec.app_path.clone()]);
    }

    #[test]
    fn keep_cdp_leaves_relaunched_client_running_without_second_quit() {
        let ops = MockOps {
            app_exists: true,
            running: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto_config_with(true, true)),
            true,
            &|_| {},
        );
        assert!(matches!(results[0].outcome.kind, OutcomeKind::Claimed));
        // 只退出原本已打开的实例一次；CDP 实例保留继续运行（不清理端口、不重复正常重开）。
        assert_eq!(*ops.quit_running_calls.lock().unwrap(), vec![e.spec.binary_path.clone()]);
        assert_eq!(*ops.launched.lock().unwrap(), vec![19000]);
        assert!(ops.quit.lock().unwrap().is_empty());
        assert!(ops.reopened.lock().unwrap().is_empty());
    }

    #[test]
    fn keep_cdp_still_cleans_up_client_that_was_not_originally_open() {
        let ops = MockOps {
            app_exists: true,
            running: false,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto_config_with(true, true)),
            true,
            &|_| {},
        );
        assert!(matches!(results[0].outcome.kind, OutcomeKind::Claimed));
        assert!(ops.quit_running_calls.lock().unwrap().is_empty());
        assert_eq!(*ops.quit.lock().unwrap(), vec![19000]);
        assert!(ops.reopened.lock().unwrap().is_empty());
    }

    #[test]
    fn relaunch_running_reopens_client_even_when_launch_fails() {
        let ops = MockOps {
            app_exists: true,
            running: true,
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
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto_config(true)),
            true,
            &|_| {},
        );
        assert_eq!(present::render(&results[0].outcome), "启动客户端失败");
        assert_eq!(*ops.reopened.lock().unwrap(), vec![e.spec.app_path.clone()]);
    }

    #[test]
    fn relaunch_running_reports_when_quit_fails() {
        let ops = MockOps {
            app_exists: true,
            running: true,
            quit_fails: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto_config(true)),
            true,
            &|_| {},
        );
        assert_eq!(
            present::render(&results[0].outcome),
            "无法退出已运行的客户端，请手动退出后重试"
        );
        assert!(ops.launched.lock().unwrap().is_empty());
        assert!(ops.reopened.lock().unwrap().is_empty());
    }

    #[test]
    fn relaunch_running_disabled_keeps_failure_without_quitting() {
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
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto_config(false)),
            true,
            &|_| {},
        );
        assert!(matches!(results[0].outcome.kind, OutcomeKind::Failed { .. }));
        assert!(ops.quit_running_calls.lock().unwrap().is_empty());
        assert!(ops.launched.lock().unwrap().is_empty());
        assert!(ops.reopened.lock().unwrap().is_empty());
    }

    #[test]
    fn relaunch_requires_user_confirmation() {
        // 配置允许重启，但本次运行未获用户确认（allow_relaunch = false）：不退出客户端，保持失败。
        let ops = MockOps {
            app_exists: true,
            running: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto_config(true)),
            false,
            &|_| {},
        );
        assert!(matches!(results[0].outcome.kind, OutcomeKind::Failed { .. }));
        assert!(ops.quit_running_calls.lock().unwrap().is_empty());
        assert!(ops.launched.lock().unwrap().is_empty());
        assert!(ops.reopened.lock().unwrap().is_empty());
    }

    #[test]
    fn relaunch_never_quits_before_scheduled_time() {
        let now_minutes = crate::timeutil::local_minutes();
        if now_minutes >= 23 * 60 + 59 {
            return; // 临近午夜无法构造当日更晚的打卡时刻
        }
        let ops = MockOps {
            app_exists: true,
            running: true,
            ..Default::default()
        };
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let state = MockState::new(&[]);
        let e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        let mut auto = auto_config(true);
        auto.hour = 23;
        auto.minute = 59;
        let results = run_all_with(
            std::slice::from_ref(&e),
            true,
            None,
            &ops,
            &backend,
            &state,
            &fast_timeouts(),
            Some(&auto),
            true,
            &|_| {},
        );
        assert!(matches!(results[0].outcome.kind, OutcomeKind::Failed { .. }));
        assert!(ops.quit_running_calls.lock().unwrap().is_empty());
        assert!(ops.launched.lock().unwrap().is_empty());
        assert!(ops.reopened.lock().unwrap().is_empty());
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
                        extra: None,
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

    struct PanicStrategy;

    impl CheckinStrategy for PanicStrategy {
        fn checkin(&self, _ctx: &mut CheckinContext) -> CheckinOutcome {
            panic!("策略内部 panic（测试用）");
        }
    }

    /// 记录调用顺序并模拟单实例锁行为的系统适配器：已有实例在运行时 `open_app` 只会激活
    /// 现有实例，不会新起进程（与 Electron 单实例锁行为一致）。
    struct StateOps {
        running: std::sync::atomic::AtomicBool,
        open_failures: std::sync::atomic::AtomicUsize,
        log: Mutex<Vec<&'static str>>,
        notifications: Mutex<Vec<String>>,
    }

    impl StateOps {
        fn new(running: bool) -> Self {
            Self {
                running: std::sync::atomic::AtomicBool::new(running),
                open_failures: std::sync::atomic::AtomicUsize::new(0),
                log: Mutex::new(Vec::new()),
                notifications: Mutex::new(Vec::new()),
            }
        }
        fn is_up(&self) -> bool {
            self.running.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn take_log(&self) -> Vec<&'static str> {
            self.log.lock().unwrap().clone()
        }
    }

    impl SystemOps for StateOps {
        fn app_exists(&self, _app_path: &str) -> bool {
            true
        }
        fn is_running(&self, _binary_path: &str) -> bool {
            self.is_up()
        }
        fn launch_with_cdp(&self, _app_path: &str, _port: u16) -> Result<(), String> {
            self.log.lock().unwrap().push("launch_with_cdp");
            self.running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn quit_by_port(&self, _port: u16) -> bool {
            self.log.lock().unwrap().push("quit_by_port");
            self.running
                .store(false, std::sync::atomic::Ordering::SeqCst);
            true
        }
        fn notify(&self, _title: &str, message: &str) {
            self.notifications.lock().unwrap().push(message.to_string());
        }
        fn port_in_use(&self, _port: u16) -> bool {
            false
        }
        fn free_port(&self) -> Option<u16> {
            Some(0)
        }
        fn quit_running(&self, _binary_path: &str) -> bool {
            self.log.lock().unwrap().push("quit_running");
            self.running
                .store(false, std::sync::atomic::Ordering::SeqCst);
            true
        }
        fn open_app(&self, _app_path: &str) -> Result<(), String> {
            self.log.lock().unwrap().push("open_app");
            let remaining = self.open_failures.load(std::sync::atomic::Ordering::SeqCst);
            if remaining > 0 {
                self.open_failures
                    .store(remaining - 1, std::sync::atomic::Ordering::SeqCst);
                return Err("boom".into());
            }
            // 单实例锁：已有实例（带 CDP 的临时实例）仍在运行时不会新起进程。
            if !self.is_up() {
                self.running
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        }
    }

    fn run_originally_open(
        backend: &MockBackend,
        strategy: Option<Box<dyn CheckinStrategy>>,
        ops: &StateOps,
    ) -> AppRunResult {
        let mut e = entry("trae_cn", CheckinOutcome::claimed(1, PointsUnit::Credits));
        if let Some(s) = strategy {
            e.strategy = s;
        }
        let state = MockState::new(&[]);
        let mut results = run_all_with(
            std::slice::from_ref(&e),
            false,
            None,
            ops,
            backend,
            &state,
            &fast_timeouts(),
            Some(&auto_config(true)),
            true,
            &|_| {},
        );
        results.remove(0)
    }

    #[test]
    fn relaunch_wait_timeout_cleans_up_before_restoring_and_ends_open() {
        let ops = StateOps::new(true);
        let backend = MockBackend {
            initial_target: None,
            wait_target: None,
            connect_fails: false,
        };
        let result = run_originally_open(&backend, None, &ops);
        assert_eq!(present::render(&result.outcome), "CDP 端口 19000 就绪超时");
        // 必须先在临时实例存活时完成清理，再重新打开客户端（否则单实例锁会导致重开失败）。
        assert_eq!(
            ops.take_log(),
            vec!["quit_running", "launch_with_cdp", "quit_by_port", "open_app"]
        );
        assert!(ops.is_up(), "原本已打开的应用在异常路径后必须保持打开");
    }

    #[test]
    fn relaunch_connect_failure_cleans_up_before_restoring_and_ends_open() {
        let ops = StateOps::new(true);
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: true,
        };
        let result = run_originally_open(&backend, None, &ops);
        assert_eq!(present::render(&result.outcome), "CDP WebSocket 连接失败");
        assert_eq!(
            ops.take_log(),
            vec!["quit_running", "launch_with_cdp", "quit_by_port", "open_app"]
        );
        assert!(ops.is_up());
    }

    #[test]
    fn relaunch_strategy_panic_cleans_up_before_restoring_and_ends_open() {
        let ops = StateOps::new(true);
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let result = run_originally_open(&backend, Some(Box::new(PanicStrategy)), &ops);
        assert_eq!(present::render(&result.outcome), "执行异常");
        assert_eq!(
            ops.take_log(),
            vec!["quit_running", "launch_with_cdp", "quit_by_port", "open_app"]
        );
        assert!(ops.is_up());
    }

    #[test]
    fn relaunch_restore_retries_after_transient_open_failure() {
        let ops = StateOps::new(true);
        ops.open_failures
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let result = run_originally_open(&backend, None, &ops);
        assert!(matches!(result.outcome.kind, OutcomeKind::Claimed));
        assert_eq!(
            ops.take_log(),
            vec![
                "quit_running",
                "launch_with_cdp",
                "quit_by_port",
                "open_app",
                "open_app"
            ]
        );
        assert!(ops.is_up());
        assert!(ops.notifications.lock().unwrap().is_empty());
    }

    #[test]
    fn relaunch_restore_failure_notifies_user() {
        let ops = StateOps::new(true);
        ops.open_failures
            .store(10, std::sync::atomic::Ordering::SeqCst);
        let backend = MockBackend {
            initial_target: None,
            wait_target: Some("ws://127.0.0.1:19000/devtools/page/1".into()),
            connect_fails: false,
        };
        let _ = run_originally_open(&backend, None, &ops);
        let notes = ops.notifications.lock().unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("自动恢复失败"), "note: {}", notes[0]);
    }
}
