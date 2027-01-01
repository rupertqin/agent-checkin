//! CPUI 应用状态与界面：立即模式界面只描述状态，后台签到通过线程 + 通道 + Waker 驱动。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_checkin::config::AutoCheckinConfig;
use agent_checkin::model::AppSource;
use agent_checkin::orchestrator::AppRunResult;
use agent_checkin::present;
use agent_checkin::service::{AppInfo, RunRequest};
use agent_checkin::state::DayRecord;
use agent_checkin::timeutil;
use cpui::{
    App, AppControl, FileDialog, FileDialogOutcome, IconName, Options, Scrollbar, Style, Time, Ui,
    Waker, Window,
};

use crate::backend::Backend;
#[cfg(target_os = "macos")]
use crate::macos_menu;

/// 主窗口选项（主程序启动与从状态项菜单重新打开共用）。
pub fn main_options() -> Options {
    Options::new("agent-checkin 签到面板")
        .size(780, 640)
        .min_size(560, 480)
        .locale(cpui::Locale::zh_cn())
}

/// 设置面板窗口标识。
fn settings_window() -> Window {
    Window::named("settings")
}

/// 设置面板的窗口选项。
fn settings_options() -> Options {
    Options::new("设置").size(440, 680).min_size(380, 460)
}

/// 「关于」窗口标识。
fn about_window() -> Window {
    Window::named("about")
}

/// 「关于」窗口的选项。
fn about_options() -> Options {
    Options::new("关于 agent-checkin")
        .size(420, 340)
        .resizable(false)
}

/// 后台线程发回界面的消息。
pub enum UiEvent {
    /// 某个应用已完成，可用于逐项刷新列表。
    Progress(AppRunResult),
    /// 整次任务结束（Ok 为全部结果，Err 为适配层错误）。
    Finished(Result<Vec<AppRunResult>, String>),
}

/// 自动打卡任务在界面上的标签，也用于结果汇总前缀。
const AUTO_LABEL: &str = "每日自动打卡";

/// 「是否退出已打开客户端并打卡」模态确认框的标识。
const CONFIRM_DIALOG: &str = "relaunch-confirm";

/// 主窗口关闭、应用常驻菜单栏状态项且没有窗口时，后台唤醒线程的检查间隔。
const RESIDENT_TICK: Duration = Duration::from_secs(30);

/// 主窗口的展示方式：已打开则前置，已关闭则重新打开。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainWindowAction {
    Focus,
    Open,
}

/// 根据当前窗口列表决定如何展示主窗口（状态项菜单「打开签到面板」与点击 Dock 图标共用）。
fn main_window_action(windows: &[Window]) -> MainWindowAction {
    if windows.contains(&Window::MAIN) {
        MainWindowAction::Focus
    } else {
        MainWindowAction::Open
    }
}

struct RunningJob {
    rx: Receiver<UiEvent>,
    total: usize,
    completed: usize,
    started: Instant,
    label: String,
    pending: HashSet<String>,
}

/// 等待用户确认是否退出并重启的已打开客户端（确认前不会退出任何客户端）。
struct PendingRelaunch {
    /// 原始运行请求（`apps` 为本次计划执行的应用集合；`allow_relaunch` 为 false）。
    request: RunRequest,
    /// 本次计划执行的应用 key。
    keys: Vec<String>,
    /// 其中客户端已打开但未开 CDP 端口、需要先退出重启的应用 key。
    needs_quit: Vec<String>,
    /// 任务标签（自动打卡 / 全部应用 / 应用名等）。
    label: String,
}

/// 确认框上用户的选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelaunchDecision {
    /// 确认退出并重启这些客户端后打卡。
    Confirm,
    /// 跳过这些已打开的应用（不退出、不打卡），仅执行其余应用。
    Skip,
    /// 稍后再说：取消本次执行，保留漏打卡提醒。
    Cancel,
}

enum Action {
    All,
    One(String),
    /// 重新打卡当前周期漏打卡（未完成）的应用。
    Missed,
    Refresh,
    Rescan,
    Pick(String),
    ResetPath(String),
    OpenSettings,
}

/// 签到面板状态。
pub struct CheckinApp {
    backend: Arc<dyn Backend>,
    demo: bool,
    apps: Vec<AppInfo>,
    today: String,
    state_dir: String,
    scan_dirs: Vec<String>,
    force: bool,
    running: Option<RunningJob>,
    /// 当前正在等待原生文件选择框结果的应用 key。
    pick_target: Option<String>,
    error: Option<String>,
    summary: Option<(String, bool)>,
    /// 每日自动打卡配置（来自配置文件 / 界面设置，含各应用单独设置的时间）。
    auto: AutoCheckinConfig,
    /// 界面运行期开关（启动时取配置默认值，可在工具栏临时关闭）。
    auto_enabled: bool,
    /// 各应用已处理（已触发自动打卡或已确认完成）的打卡周期标识（周期起始日期 YYYY-MM-DD）。
    /// 每个应用以自己生效的自动打卡时间为打卡周期日界；同一周期最多自动触发一次。
    auto_cycles: HashMap<String, String>,
    /// 等待用户确认「退出并重启已打开客户端」的待办任务；确认前不会退出任何客户端。
    pending_relaunch: Option<PendingRelaunch>,
    /// 跳过部分已打开应用（未退出、未打卡）的提示文案，展示在主窗口。
    skip_notice: Option<String>,
    /// 启动后是否自动打开设置面板（`--settings`）。
    start_with_settings: bool,
    /// 常驻状态栏的后台唤醒线程是否已启动。
    ticker_started: bool,
    /// 当前是否有窗口打开：有窗口时由界面重绘定时器负责调度，常驻线程不额外唤醒。
    window_open: Arc<AtomicBool>,
    /// 上次同步到 macOS 系统菜单栏的状态，用于避免重复重建菜单。
    #[cfg(target_os = "macos")]
    last_menu_state: Option<macos_menu::MenuState>,
}

impl CheckinApp {
    pub fn new(backend: Arc<dyn Backend>, demo: bool) -> Self {
        let mut app = Self {
            backend,
            demo,
            apps: Vec::new(),
            today: String::new(),
            state_dir: String::new(),
            scan_dirs: Vec::new(),
            force: false,
            running: None,
            pick_target: None,
            error: None,
            summary: None,
            auto: AutoCheckinConfig::default(),
            auto_enabled: true,
            auto_cycles: HashMap::new(),
            pending_relaunch: None,
            skip_notice: None,
            start_with_settings: false,
            ticker_started: false,
            window_open: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "macos")]
            last_menu_state: None,
        };
        app.refresh();
        app.auto_enabled = app.auto.enabled;
        app
    }

    /// 启动后自动打开设置面板（对应 `--settings`）。
    pub fn open_settings_on_start(mut self) -> Self {
        self.start_with_settings = true;
        self
    }

    /// 主窗口关闭后应用常驻系统菜单栏状态项：启动后台唤醒线程，在没有窗口时定期唤醒
    /// `App::update`，使每日自动打卡与后台任务进度在常驻期间照常运行（界面无窗口时没有重绘定时器）。
    fn ensure_ticker(&mut self, waker: Waker) {
        if self.ticker_started {
            return;
        }
        self.ticker_started = true;
        let window_open = Arc::clone(&self.window_open);
        std::thread::spawn(move || loop {
            std::thread::sleep(RESIDENT_TICK);
            if !window_open.load(Ordering::Relaxed) {
                waker.wake();
            }
        });
    }

    /// 打开或前置主窗口（状态项菜单「打开签到面板」与点击 Dock 图标共用）。
    fn show_main(&mut self, app: &mut AppControl<'_>) {
        if self.running.is_none() {
            self.refresh();
        }
        // 重新打开应用界面时重新评估当前打卡周期：过了自动打卡时间后再次打开会重新签到，
        // 上一次自动打卡有失败项时也会在这里重试（是否真正触发由 maybe_auto_checkin 判断）。
        self.rearm_cycle();
        match main_window_action(app.windows()) {
            MainWindowAction::Focus => app.focus_window(Window::MAIN),
            MainWindowAction::Open => app.open_window(Window::MAIN, main_options()),
        }
    }

    /// 重新打开界面时重新评估当前打卡周期：开启「启动补签」时清除各应用的周期已处理标记，
    /// 使当前周期尚未完成（或记录早于周期起点）的应用在界面重新打开后再次补签。
    /// 关闭「启动补签」时只在到达各应用自动打卡时刻触发，因此不清除周期标记。
    fn rearm_cycle(&mut self) {
        if self.auto_enabled && self.auto.on_start {
            self.auto_cycles.clear();
        }
    }

    /// 读取最新快照（安装状态 + 当日签到记录）。只读，不启动客户端。
    pub fn refresh(&mut self) {
        match self.backend.snapshot() {
            Ok(snap) => {
                // 自动打卡配置（含按应用时间）变化时重新评估各应用的打卡周期。
                if snap.auto_checkin != self.auto {
                    self.auto_cycles.clear();
                }
                self.apps = snap.apps;
                self.today = snap.today;
                self.state_dir = snap.state_dir;
                self.scan_dirs = snap.scan_dirs;
                self.auto = snap.auto_checkin;
                self.auto_enabled = self.auto.enabled;
                self.error = None;
            }
            Err(e) => self.error = Some(format!("读取状态失败：{e}")),
        }
    }

    /// 手动选择应用路径并刷新快照。
    fn apply_set_path(&mut self, key: &str, path: &Path) {
        match self.backend.set_app_path(key, path) {
            Ok(()) => self.refresh(),
            Err(e) => self.error = Some(format!("设置应用路径失败：{e}")),
        }
    }

    /// 清除手动选择，恢复自动检测。
    fn reset_path(&mut self, key: &str) {
        match self.backend.reset_app_path(key) {
            Ok(()) => self.refresh(),
            Err(e) => self.error = Some(format!("恢复自动检测失败：{e}")),
        }
    }

    /// 重新扫描应用目录并刷新快照。
    fn rescan(&mut self) {
        match self.backend.rescan() {
            Ok(()) => {
                self.refresh();
                if self.error.is_none() {
                    self.summary = Some(("已重新扫描应用目录".into(), true));
                }
            }
            Err(e) => self.error = Some(format!("重新扫描失败：{e}")),
        }
    }

    /// 保存当前自动打卡设置（工具栏、菜单与设置面板共用）。
    fn persist_settings(&mut self) {
        let mut cfg = self.auto.clone();
        cfg.enabled = self.auto_enabled;
        match self.backend.set_auto_checkin(&cfg) {
            Ok(()) => {
                if self
                    .error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("保存设置失败"))
                {
                    self.error = None;
                }
            }
            Err(e) => self.error = Some(format!("保存设置失败：{e}")),
        }
    }

    /// 应用设置面板的修改：同步运行期状态并持久化。
    fn apply_settings(
        &mut self,
        enabled: bool,
        hour: u32,
        minute: u32,
        on_start: bool,
        app_times: BTreeMap<String, (u32, u32)>,
        relaunch_running: bool,
        keep_cdp: bool,
    ) {
        let next = AutoCheckinConfig {
            enabled,
            hour,
            minute,
            on_start,
            app_times,
            relaunch_running,
            keep_cdp,
        };
        if next == self.auto && enabled == self.auto_enabled {
            return;
        }
        self.auto = next;
        self.auto_enabled = enabled;
        // 打卡时间 / 开关变化后重新评估各应用当前周期（新时刻可能已经过去，需要重新签到）。
        self.auto_cycles.clear();
        self.persist_settings();
    }

    /// 收取原生文件选择框的结果（非阻塞，结果在关闭后的某一帧到达）。
    fn drain_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(key) = self.pick_target.clone() else {
            return;
        };
        let chosen = match ui.file_dialog_outcome(format!("pick-{key}")) {
            Some(FileDialogOutcome::Chosen(paths)) => Some(paths.first().cloned()),
            Some(FileDialogOutcome::Cancelled) => Some(None),
            Some(FileDialogOutcome::Unavailable) => {
                self.error = Some(
                    "系统文件选择框不可用，请使用 --app-path <key>=<path> 或配置文件指定路径".into(),
                );
                self.pick_target = None;
                return;
            }
            Some(_) => Some(None),
            None => return,
        };
        self.pick_target = None;
        if let Some(Some(path)) = chosen {
            self.apply_set_path(&key, &path);
        }
    }

    /// 某应用当前打卡周期的起点时刻（以该应用生效的自动打卡时间为日界）。
    fn app_cycle_start(&self, key: &str) -> String {
        let (hour, minute) = self.auto.time_for(key);
        timeutil::checkin_cycle(hour, minute).1
    }

    /// 应用在当前打卡周期内是否已成功签到。
    fn app_fresh(&self, app: &AppInfo) -> bool {
        record_fresh(app, &self.app_cycle_start(&app.key))
    }

    /// 应用记录的时间戳是否落在当前打卡周期内（不判断成功与否）。
    fn app_in_cycle(&self, app: &AppInfo) -> bool {
        record_in_cycle(app, &self.app_cycle_start(&app.key))
    }

    /// 已安装应用是否在各自当前打卡周期内全部签到成功（无已安装应用时视为已完成，避免空跑）。
    fn all_installed_fresh(&self) -> bool {
        self.apps
            .iter()
            .filter(|app| app.installed)
            .all(|app| self.app_fresh(app))
    }

    /// 本周期已到签到时间但尚未成功签到的已安装应用 key（漏打卡，按注册表顺序）。
    fn missed_keys(&self) -> Vec<String> {
        let now_minutes = timeutil::local_minutes();
        self.apps
            .iter()
            .filter(|app| app.installed)
            .filter(|app| {
                let (hour, minute) = self.auto.time_for(&app.key);
                now_minutes >= hour * 60 + minute && !self.app_fresh(app)
            })
            .map(|app| app.key.clone())
            .collect()
    }

    fn app_name(&self, key: &str) -> String {
        self.apps
            .iter()
            .find(|a| a.key == key)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| key.to_string())
    }

    /// 将给定应用标记为当前周期已处理（避免自动打卡在同一周期内反复触发/弹窗）。
    fn mark_handled(&mut self, keys: &[String]) {
        let today = timeutil::local_date();
        let yesterday = timeutil::yesterday_date();
        let now_minutes = timeutil::local_minutes();
        for key in keys {
            let (hour, minute) = self.auto.time_for(key);
            let (cycle_id, _) =
                timeutil::cycle_bounds(&today, &yesterday, now_minutes, hour, minute);
            self.auto_cycles.insert(key.clone(), cycle_id);
        }
    }

    /// 启动任务前检查「客户端已打开但未开 CDP 端口」的应用：
    /// - 已确认（`allow_relaunch = true`）或无需退出客户端：直接启动任务；
    /// - 开启「确认后退出重启」配置：挂起为待确认状态，由主窗口提示用户确认后才退出客户端；
    /// - 关闭该配置：跳过这些应用（不退出、不打卡、不写失败记录），仅执行其余应用。
    fn begin_job(&mut self, waker: Waker, mut request: RunRequest, keys: Vec<String>, label: String) {
        if self.running.is_some() || self.pending_relaunch.is_some() || keys.is_empty() {
            return;
        }
        // 统一边界：只处理「已安装 + 已到各自打卡时间 + 本周期未完成（或强制重签）」的应用。
        // 已打卡与未到时间的应用既不退出，也不重复执行。
        let keys = self.backend.due_keys(&keys, request.force);
        if keys.is_empty() {
            self.skip_notice = Some("当前没有需要打卡的应用（已打卡或未到各自的自动打卡时间）".into());
            return;
        }
        request.app = None;
        request.apps = Some(keys.clone());
        let needs_quit = if request.allow_relaunch {
            Vec::new()
        } else {
            self.backend.running_without_cdp(&keys, request.force)
        };
        if needs_quit.is_empty() {
            self.start_job(waker, request, keys, label);
            return;
        }
        if self.auto.relaunch_running {
            self.summary = None;
            self.pending_relaunch = Some(PendingRelaunch {
                request,
                keys,
                needs_quit,
                label,
            });
            return;
        }
        self.skip_and_run(waker, request, keys, label, needs_quit);
    }

    /// 跳过需要退出客户端才能打卡的应用，仅执行其余应用；没有其余应用时只给出跳过提示。
    fn skip_and_run(
        &mut self,
        waker: Waker,
        mut request: RunRequest,
        keys: Vec<String>,
        label: String,
        skipped: Vec<String>,
    ) {
        self.mark_handled(&skipped);
        let notice = self.skip_notice_text(&skipped);
        let remaining: Vec<String> = keys
            .iter()
            .filter(|k| !skipped.iter().any(|s| s == *k))
            .cloned()
            .collect();
        if remaining.is_empty() {
            self.skip_notice = Some(notice);
            return;
        }
        request.apps = Some(remaining.clone());
        self.start_job(waker, request, remaining, label);
        self.skip_notice = Some(notice);
    }

    fn skip_notice_text(&self, skipped: &[String]) -> String {
        let names: Vec<String> = skipped.iter().map(|k| self.app_name(k)).collect();
        format!(
            "已跳过 {} 个已打开的应用（客户端未退出，未打卡）：{}；稍后可点「重新打卡漏签应用」重试",
            names.len(),
            names.join("、")
        )
    }

    /// 处理确认框上的用户选择：确认退出 / 跳过 / 稍后再说。
    fn resolve_pending_relaunch(&mut self, waker: Waker, decision: RelaunchDecision) {
        let Some(mut pending) = self.pending_relaunch.take() else {
            return;
        };
        self.mark_handled(&pending.keys);
        match decision {
            RelaunchDecision::Confirm => {
                pending.request.allow_relaunch = true;
                self.start_job(waker, pending.request, pending.keys, pending.label);
            }
            RelaunchDecision::Skip => {
                let skipped = pending.needs_quit.clone();
                let notice = self.skip_notice_text(&skipped);
                let remaining: Vec<String> = pending
                    .keys
                    .iter()
                    .filter(|k| !skipped.iter().any(|s| s == *k))
                    .cloned()
                    .collect();
                if remaining.is_empty() {
                    self.skip_notice = Some(notice);
                } else {
                    pending.request.apps = Some(remaining.clone());
                    self.start_job(waker, pending.request, remaining, pending.label);
                    self.skip_notice = Some(notice);
                }
            }
            RelaunchDecision::Cancel => {
                self.skip_notice = Some(
                    "已取消本次退出，未执行打卡；稍后可点「重新打卡漏签应用」重试".into(),
                );
            }
        }
    }

    /// 每日自动打卡调度（按应用生效的自动打卡时间调度，该时间同时是该应用的打卡周期日界）：
    /// - 只有到达某应用的自动打卡时刻后才会自动打卡（不会在其时间之前触发）；
    /// - 该应用在当前周期内已成功签到：标记周期已处理，不重复触发；
    /// - 到达时刻且当前周期未处理：触发自动打卡（周期起点之前的记录不算完成，因此过了
    ///   自动打卡时间后再次打开应用或常驻运行到点都会重新签到）；
    /// - 同一周期最多自动触发一次；开启「启动补签」时重新打开界面（`rearm_cycle` 清除
    ///   周期标记）会对当前周期未完成的应用再次补签；
    /// - 到期的应用中有客户端已打开但未开 CDP 端口时：不直接退出，而是挂起为待确认状态并
    ///   返回 `true` 让调用方打开主窗口提示用户确认；确认前不会退出任何客户端。
    fn maybe_auto_checkin(&mut self, waker: Waker) -> bool {
        if !self.auto_enabled
            || self.running.is_some()
            || self.apps.is_empty()
            || self.pending_relaunch.is_some()
        {
            return false;
        }
        let today = timeutil::local_date();
        let yesterday = timeutil::yesterday_date();
        let now_minutes = timeutil::local_minutes();
        let (due, marks) = plan_auto_checkin(
            &self.apps,
            &self.auto,
            &today,
            &yesterday,
            now_minutes,
            &self.auto_cycles,
        );
        for (key, cycle_id) in marks {
            self.auto_cycles.insert(key, cycle_id);
        }
        if due.is_empty() {
            return false;
        }
        let needs_quit = self.backend.running_without_cdp(&due, false);
        if needs_quit.is_empty() {
            self.trigger_auto(waker, due);
            return false;
        }
        if self.auto.relaunch_running {
            self.pending_relaunch = Some(PendingRelaunch {
                request: RunRequest {
                    force: false,
                    app: None,
                    apps: Some(due.clone()),
                    allow_relaunch: false,
                },
                keys: due,
                needs_quit,
                label: AUTO_LABEL.into(),
            });
            return true;
        }
        self.skip_and_run(
            waker,
            RunRequest {
                force: false,
                app: None,
                apps: Some(due.clone()),
                allow_relaunch: false,
            },
            due,
            AUTO_LABEL.into(),
            needs_quit,
        );
        false
    }

    fn trigger_auto(&mut self, waker: Waker, due: Vec<String>) {
        let keys = due;
        self.start_job(
            waker,
            RunRequest {
                force: false,
                app: None,
                apps: Some(keys.clone()),
                allow_relaunch: false,
            },
            keys,
            AUTO_LABEL.into(),
        );
    }

    /// 工具栏自动打卡状态文案（按各应用自己的打卡周期判断完成情况）。
    fn auto_status_text(&self) -> String {
        if !self.auto_enabled {
            return "已关闭：仅手动签到".to_string();
        }
        if self.pending_relaunch.is_some() {
            return "等待确认是否退出已打开的客户端后打卡".to_string();
        }
        if self.all_installed_fresh() {
            return "本周期已完成签到".to_string();
        }
        let today = timeutil::local_date();
        let yesterday = timeutil::yesterday_date();
        let now_minutes = timeutil::local_minutes();
        let any_handled_current = self.apps.iter().filter(|app| app.installed).any(|app| {
            let (hour, minute) = self.auto.time_for(&app.key);
            let (cycle_id, _) =
                timeutil::cycle_bounds(&today, &yesterday, now_minutes, hour, minute);
            self.auto_cycles.get(&app.key) == Some(&cycle_id) && !self.app_fresh(app)
        });
        if any_handled_current {
            let missed = self.missed_keys().len();
            return format!("本周期已自动执行（仍有 {missed} 个应用漏打卡，可重新打卡）");
        }
        let on_start = if self.auto.on_start {
            "；启动时若本周期未完成会立即补签"
        } else {
            ""
        };
        if self.auto.app_times.is_empty() {
            format!(
                "每天 {} 为打卡周期分界，到点自动打卡{on_start}",
                self.auto.time_label()
            )
        } else {
            format!(
                "按应用设定的时间自动打卡（默认 {}）{on_start}",
                self.auto.time_label()
            )
        }
    }

    fn start_job(&mut self, waker: Waker, request: RunRequest, keys: Vec<String>, label: String) {
        let (tx, rx) = std::sync::mpsc::channel();
        let backend = Arc::clone(&self.backend);
        let total = keys.len();
        self.running = Some(RunningJob {
            rx,
            total,
            completed: 0,
            started: Instant::now(),
            label,
            pending: keys.into_iter().collect(),
        });
        self.error = None;
        self.summary = None;
        self.skip_notice = None;

        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let progress_waker = waker.clone();
            let progress = move |result: &AppRunResult| {
                let _ = progress_tx.send(UiEvent::Progress(result.clone()));
                progress_waker.wake();
            };
            let outcome = backend.run(&request, &progress);
            let _ = tx.send(UiEvent::Finished(outcome));
            waker.wake();
        });
    }

    /// 收取后台线程消息并更新界面状态；`App::ui` 每帧开头调用。
    pub fn drain_events(&mut self) {
        let mut events = Vec::new();
        {
            let Some(job) = self.running.as_ref() else {
                return;
            };
            loop {
                match job.rx.try_recv() {
                    Ok(event) => events.push(event),
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }
        for event in events {
            match event {
                UiEvent::Progress(result) => self.apply_progress(result),
                UiEvent::Finished(outcome) => {
                    self.finish(outcome);
                    break;
                }
            }
        }
    }

    fn apply_progress(&mut self, result: AppRunResult) {
        // 进度结果的时间戳取当前本地日期时间，保证刚完成的签到属于当前打卡周期。
        let timestamp = timeutil::local_datetime();
        if let Some(app) = self.apps.iter_mut().find(|a| a.key == result.key) {
            app.today = Some(DayRecord {
                ok: result.outcome.ok(),
                status: result.outcome.status_str().to_string(),
                message: present::render(&result.outcome),
                timestamp,
            });
        }
        if let Some(job) = self.running.as_mut() {
            if job.pending.remove(&result.key) {
                job.completed += 1;
            }
        }
    }

    fn finish(&mut self, outcome: Result<Vec<AppRunResult>, String>) {
        let was_auto = self
            .running
            .as_ref()
            .is_some_and(|job| job.label == AUTO_LABEL);
        match outcome {
            Ok(results) => {
                let total = results.len();
                let ok_count = results.iter().filter(|r| r.outcome.ok()).count();
                let fail = total - ok_count;
                for result in results {
                    self.apply_progress(result);
                }
                self.running = None;
                let prefix = if was_auto { "自动打卡：" } else { "" };
                let text = if total == 0 {
                    format!("{prefix}未找到可执行的应用")
                } else {
                    format!("{prefix}本次完成 {total} 个应用：成功 {ok_count}，失败 {fail}")
                };
                self.summary = Some((text, fail == 0));
                self.refresh();
            }
            Err(e) => {
                self.running = None;
                self.error = Some(format!("执行失败：{e}"));
            }
        }
    }

    fn header(&self, ui: &mut Ui<'_>) {
        ui.row().w_fill().justify_between().items_center().children(|ui| {
            ui.column().gap(4).children(|ui| {
                ui.heading("每日签到");
                ui.text("通过 CDP 自动完成 AI 客户端每日签到")
                    .text_sm()
                    .muted();
            });
            ui.column().gap(4).items_end().children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.badge(format!("共 {} 个应用", self.apps.len()));
                    if self.demo {
                        ui.badge("演示模式").warning();
                    }
                });
                ui.text(format!("状态目录：{}", self.state_dir))
                    .text_sm()
                    .muted();
                ui.text(format!("今日 {}", self.today)).text_sm().muted();
            });
        });
    }

    fn toolbar(&mut self, ui: &mut Ui<'_>, action: &mut Option<Action>) {
        let running = self.running.is_some();
        ui.card().children(|ui| {
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                let label = if self.force { "全部重新签到" } else { "全部签到" };
                if ui
                    .button(label)
                    .primary()
                    .loading(running)
                    .disabled(running)
                    .clicked()
                {
                    *action = Some(Action::All);
                }
                ui.checkbox(&mut self.force, "忽略今日缓存（强制重新签到）")
                    .disabled(running);
                ui.spacer();
                if ui
                    .button("重新扫描")
                    .icon(IconName::Search)
                    .ghost()
                    .disabled(running)
                    .clicked()
                {
                    *action = Some(Action::Rescan);
                }
                if ui
                    .button("刷新状态")
                    .icon(IconName::Refresh)
                    .ghost()
                    .disabled(running)
                    .clicked()
                {
                    *action = Some(Action::Refresh);
                }
                if ui
                    .button("设置")
                    .icon(IconName::Settings)
                    .ghost()
                    .clicked()
                {
                    *action = Some(Action::OpenSettings);
                }
            });
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                let auto_label = format!("每日自动打卡（默认 {}）", self.auto.time_label());
                let auto_changed = ui
                    .checkbox(&mut self.auto_enabled, auto_label)
                    .disabled(running)
                    .changed();
                if auto_changed {
                    self.auto.enabled = self.auto_enabled;
                    self.persist_settings();
                }
                let status = self.auto_status_text();
                ui.text(status).text_sm().muted();
            });
            if let Some(job) = self.running.as_ref() {
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.spinner();
                            ui.text(format!("正在签到「{}」…", job.label));
                            ui.text("完成后可关闭窗口").text_sm().muted();
                        });
                        ui.text(format!(
                            "{}/{} · {:.1}s",
                            job.completed,
                            job.total,
                            job.started.elapsed().as_secs_f32()
                        ))
                        .text_sm()
                        .muted();
                    });
                    ui.progress(job.completed as f64 / job.total.max(1) as f64);
                });
            }
        });
    }

    /// 模态确认框：客户端已打开但未开 CDP 端口时，独立弹窗让用户确认是否退出后打卡。
    /// Esc 或点击遮罩外的取消语义统一按「稍后再说」处理。
    fn pending_relaunch_dialog(&self, ui: &mut Ui<'_>, decision: &mut Option<RelaunchDecision>) {
        if self.pending_relaunch.is_some() && !ui.is_dialog_open(CONFIRM_DIALOG) {
            ui.open_dialog(CONFIRM_DIALOG);
        }
        ui.dialog(CONFIRM_DIALOG)
            .title("需要确认：退出已打开的客户端后打卡")
            .children(|ui| {
                let Some(pending) = self.pending_relaunch.as_ref() else {
                    return;
                };
                let names: Vec<String> = pending
                    .needs_quit
                    .iter()
                    .map(|k| self.app_name(k))
                    .collect();
                ui.text(format!(
                    "以下客户端正在运行但未开启调试端口，打卡前需要先退出（{}）：{}。是否现在退出并打卡？",
                    if self.auto.keep_cdp {
                        "签到后保留带调试端口的实例继续运行，不再重新打开"
                    } else {
                        "打卡结束后会自动重新打开"
                    },
                    names.join("、")
                ))
                .text_sm()
                .muted();
                ui.row().gap(8).items_center().children(|ui| {
                    if ui.button("退出并打卡").primary().clicked() {
                        *decision = Some(RelaunchDecision::Confirm);
                    }
                    if ui.button("跳过这些应用").outline().clicked() {
                        *decision = Some(RelaunchDecision::Skip);
                    }
                    if ui.button("稍后再说").ghost().clicked() {
                        *decision = Some(RelaunchDecision::Cancel);
                    }
                });
            });
        if decision.is_some() {
            ui.close_dialog(CONFIRM_DIALOG);
        } else if ui.dialog_dismissed(CONFIRM_DIALOG) && self.pending_relaunch.is_some() {
            *decision = Some(RelaunchDecision::Cancel);
        }
    }

    /// 漏打卡提醒卡片：本周期已到签到时间但尚未成功签到的应用，提供再次打卡入口。
    fn missed_card(&self, ui: &mut Ui<'_>, missed: &[String], action: &mut Option<Action>) {
        let names: Vec<String> = missed.iter().map(|k| self.app_name(k)).collect();
        ui.card().children(|ui| {
            ui.text("漏打卡提醒").font_medium();
            ui.text(format!(
                "本周期还有 {} 个应用未完成打卡：{}。可点击「重新打卡漏签应用」再次尝试（已打开的客户端会先询问是否退出重启）。",
                names.len(),
                names.join("、")
            ))
            .text_sm()
            .muted();
            ui.row().gap(8).items_center().children(|ui| {
                if ui
                    .button("重新打卡漏签应用")
                    .small()
                    .primary()
                    .disabled(self.running.is_some())
                    .clicked()
                {
                    *action = Some(Action::Missed);
                }
            });
        });
    }

    fn app_list(&self, ui: &mut Ui<'_>, action: &mut Option<Action>) {
        let apps = &self.apps;
        let running_job = self.running.as_ref();
        ui.scroll()
            .fill()
            .scrollbar(Scrollbar::Auto)
            .children(|ui| {
                ui.column().w_fill().gap(10).pb(4.0).children(|ui| {
                    if apps.is_empty() {
                        ui.text("暂无应用，请检查配置或状态目录。").muted();
                        return;
                    }
                    for app in apps {
                        let is_running =
                            running_job.is_some_and(|job| job.pending.contains(&app.key));
                        let busy = running_job.is_some();
                        let in_cycle = self.app_in_cycle(app);
                        let fresh = self.app_fresh(app);
                        let (target_hour, target_minute) = self.auto.time_for(&app.key);
                        let due = timeutil::local_minutes() >= target_hour * 60 + target_minute;
                        let mut clicked = false;
                        let mut pick = false;
                        let mut reset = false;
                        let t = ui.theme();
                        ui.container(
                            Style::column()
                                .w_fill()
                                .p(16)
                                .gap(8)
                                .bg(t.surface)
                                .border(1, t.border)
                                .rounded(t.radius_lg),
                        )
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .children(|ui| {
                                    ui.column().gap(2).children(|ui| {
                                        ui.text(&app.name).font_medium();
                                        ui.text(&app.key).text_sm().muted().mono();
                                    });
                                    ui.row().gap(8).items_center().children(|ui| {
                                        status_badge(
                                            ui,
                                            status_badge_text(app, is_running, in_cycle, fresh, due),
                                        );
                                        if ui
                                            .button("选择应用…")
                                            .small()
                                            .ghost()
                                            .icon(IconName::Folder)
                                            .disabled(busy)
                                            .clicked()
                                        {
                                            pick = true;
                                        }
                                        if app.source == AppSource::Manual
                                            && ui
                                                .button("自动检测")
                                                .small()
                                                .ghost()
                                                .icon(IconName::Undo)
                                                .disabled(busy)
                                                .clicked()
                                        {
                                            reset = true;
                                        }
                                        // 未到该应用打卡时间时禁用单项签到，避免与「未到时间不执行/不退出」边界冲突。
                                        let label = if !due {
                                            "未到时间"
                                        } else if fresh {
                                            "重新签到"
                                        } else {
                                            "签到"
                                        };
                                        if ui
                                            .button(label)
                                            .small()
                                            .outline()
                                            .disabled(busy || !app.installed || !due)
                                            .clicked()
                                        {
                                            clicked = true;
                                        }
                                    });
                                });
                            ui.text(detail_text(
                                app,
                                &self.scan_dirs,
                                in_cycle,
                                fresh,
                                due,
                                &self.auto,
                            ))
                            .text_sm()
                            .muted();
                        });
                        if clicked {
                            *action = Some(Action::One(app.key.clone()));
                        } else if pick {
                            *action = Some(Action::Pick(app.key.clone()));
                        } else if reset {
                            *action = Some(Action::ResetPath(app.key.clone()));
                        }
                    }
                });
            });
    }

    /// 将当前状态同步到 macOS 系统菜单栏与右侧状态项（仅在状态变化时重建菜单）。
    #[cfg(target_os = "macos")]
    fn sync_native_menu(&mut self) {
        let installed = self.apps.iter().filter(|a| a.installed).count();
        let done = self
            .apps
            .iter()
            .filter(|a| a.installed && self.app_fresh(a))
            .count();
        let state = macos_menu::MenuState {
            running: self.running.is_some(),
            force: self.force,
            auto_enabled: self.auto_enabled,
            auto_hour: self.auto.hour,
            auto_minute: self.auto.minute,
            done,
            installed,
            missed: self.missed_keys().len(),
        };
        if self.last_menu_state != Some(state) {
            self.last_menu_state = Some(state);
            macos_menu::install(&state);
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn sync_native_menu(&mut self) {}

    /// 处理系统菜单回调排队的命令（由 `App::update` 在主线程调用）。
    #[cfg(target_os = "macos")]
    fn handle_native_menu(&mut self, app: &mut AppControl<'_>) {
        macos_menu::set_waker(app.waker());
        for command in macos_menu::take_commands() {
            self.apply_menu_command(command, app);
        }
        self.sync_native_menu();
    }

    #[cfg(target_os = "macos")]
    fn apply_menu_command(&mut self, command: macos_menu::MenuCommand, app: &mut AppControl<'_>) {
        use macos_menu::MenuCommand;
        match command {
            MenuCommand::OpenSettings => app.open_window(settings_window(), settings_options()),
            MenuCommand::OpenAbout => app.open_window(about_window(), about_options()),
            MenuCommand::Quit => {
                if self.running.is_none() {
                    app.quit();
                }
            }
            MenuCommand::CheckinAll => {
                if self.running.is_none() {
                    let keys: Vec<String> = self.apps.iter().map(|a| a.key.clone()).collect();
                    self.begin_job(
                        app.waker(),
                        RunRequest {
                            force: self.force,
                            app: None,
                            apps: None,
                            allow_relaunch: false,
                        },
                        keys,
                        "全部应用".into(),
                    );
                    if self.pending_relaunch.is_some() {
                        // 需要确认退出已打开客户端：打开主窗口并弹出确认框。
                        self.show_main(app);
                    }
                }
            }
            MenuCommand::RetryMissed => {
                if self.running.is_none() && self.pending_relaunch.is_none() {
                    let keys = self.missed_keys();
                    if !keys.is_empty() {
                        self.begin_job(
                            app.waker(),
                            RunRequest {
                                force: false,
                                app: None,
                                apps: None,
                                allow_relaunch: false,
                            },
                            keys,
                            "漏签重试".into(),
                        );
                        if self.pending_relaunch.is_some() {
                            self.show_main(app);
                        }
                    }
                }
            }
            MenuCommand::Refresh => self.refresh(),
            MenuCommand::Rescan => self.rescan(),
            MenuCommand::ToggleForce => self.force = !self.force,
            MenuCommand::ToggleAuto => {
                self.auto_enabled = !self.auto_enabled;
                self.auto.enabled = self.auto_enabled;
                self.persist_settings();
            }
            MenuCommand::ShowMain => self.show_main(app),
        }
    }

    /// 设置面板（独立窗口）：自动打卡开关 / 全局与按应用时间 / 启动补签、强制重签、扫描目录与状态目录。
    fn settings_ui(&mut self, ui: &mut Ui<'_>) {
        let running = self.running.is_some();
        let mut auto = self.auto.clone();
        let mut enabled = self.auto_enabled;
        let mut time = Time::new(auto.hour.min(23) as u8, auto.minute.min(59) as u8);
        let mut force = self.force;
        let mut changed = false;
        let mut rescan = false;

        let installed = self.apps.iter().filter(|a| a.installed).count();
        let total = self.apps.len();
        let app_rows: Vec<(String, String)> = self
            .apps
            .iter()
            .map(|a| (a.key.clone(), a.name.clone()))
            .collect();
        let scan_dirs = if self.scan_dirs.is_empty() {
            "（未配置扫描目录）".to_string()
        } else {
            self.scan_dirs.join("、")
        };
        let state_dir = self.state_dir.clone();

        ui.set_title("设置");
        ui.column().fill().children(|ui| {
            ui.scroll()
                .fill()
                .scrollbar(Scrollbar::Auto)
                .children(|ui| {
                    ui.column().w_fill().p(20).gap(14).children(|ui| {
                        ui.column().gap(2).children(|ui| {
                            ui.heading("设置");
                            ui.text("每日自动打卡、签到行为与状态目录")
                                .text_sm()
                                .muted();
                        });

                        ui.card().children(|ui| {
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .children(|ui| {
                                    ui.column().gap(2).children(|ui| {
                                        ui.text("每日自动打卡").font_medium();
                                        ui.text("应用运行期间每天定时自动签到；签到时间同时是打卡周期的分界")
                                            .text_sm()
                                            .muted();
                                    });
                                    if ui.switch(&mut enabled, "启用").changed() {
                                        changed = true;
                                    }
                                });
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.text("默认签到时间（本地时间）").text_sm();
                                ui.row().gap(10).items_center().children(|ui| {
                                    if ui
                                        .time_input(&mut time)
                                        .w(120)
                                        .disabled(!enabled)
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                    ui.text("24 小时制；未单独设置的应用使用该时间")
                                        .text_sm()
                                        .muted();
                                });
                            });
                            if ui
                                .switch(&mut auto.on_start, "启动 / 打开界面时若本周期未完成，立即补签一次")
                                .disabled(!enabled)
                                .changed()
                            {
                                changed = true;
                            }
                            if ui
                                .switch(
                                    &mut auto.relaunch_running,
                                    "客户端已打开时：先询问确认，再退出并重启打卡（完成后恢复打开）",
                                )
                                .disabled(!enabled)
                                .changed()
                            {
                                changed = true;
                            }
                            ui.text(
                                "开启后，打卡前若发现客户端已打开但未启用 CDP 调试端口，会先在主窗口提示并等待确认：确认后才退出该客户端、带调试端口重启完成签到，结束后再以正常方式重新打开；选择「跳过」的应用本次不打卡、不写失败记录，会保留漏打卡提醒以便稍后重试。关闭该开关时此类应用直接跳过。",
                            )
                            .text_sm()
                            .muted();
                            if ui
                                .switch(
                                    &mut auto.keep_cdp,
                                    "签到后保留调试端口实例（少退出一次，不再正常重开）",
                                )
                                .disabled(!enabled || !auto.relaunch_running)
                                .changed()
                            {
                                changed = true;
                            }
                            ui.text(
                                "默认关闭：签到后关掉临时 CDP 实例并以正常方式重开客户端，避免本地调试端口（127.0.0.1）持续开放。开启后仅对原本已打开的客户端生效：确认退出原实例、带调试端口重启签到后，直接把该实例留作工作客户端，只退出一次、不再重开；代价是本地调试端口会一直保留，本机其他进程可通过它访问客户端数据，请仅在可信环境下开启。Electron 无法在不重启进程的情况下单独关闭调试端口，因此不支持「几分钟后自动关端口」。",
                            )
                            .text_sm()
                            .muted();
                            ui.text(
                                "打卡周期以各应用生效的签到时间为界：只有到达签到时间后才会自动打卡，周期起点之前的签到记录不再算已完成，过了签到时间再次打开应用会重新签到；同一周期最多自动触发一次。",
                            )
                            .text_sm()
                            .muted();
                            ui.text(
                                "应用需保持运行（关闭主窗口后仍常驻菜单栏状态项）；完全退出应用后不会自动签到，可配合 setup_schedule.sh 配置 launchd 定时任务。",
                            )
                            .text_sm()
                            .muted();
                        });

                        ui.card().children(|ui| {
                            ui.text("按应用设置打卡时间").font_medium();
                            ui.text(
                                "各应用可单独设置自动打卡时间（同时是该应用的打卡周期分界）；未开启「单独设置」的应用跟随上方默认时间。客户端通常 10:00 后才开放当日打卡，建议不早于 10:00。",
                            )
                            .text_sm()
                            .muted();
                            for (key, name) in &app_rows {
                                let mut custom = auto.has_custom_time(key);
                                let (cur_hour, cur_minute) = auto.time_for(key);
                                let mut app_time = Time::new(
                                    cur_hour.min(23) as u8,
                                    cur_minute.min(59) as u8,
                                );
                                let mut row_changed = false;
                                ui.row()
                                    .w_fill()
                                    .justify_between()
                                    .items_center()
                                    .gap(6)
                                    .children(|ui| {
                                        ui.column().gap(2).children(|ui| {
                                            ui.text(name).font_medium();
                                            ui.text(key).text_sm().muted().mono();
                                        });
                                        ui.row().gap(6).items_center().children(|ui| {
                                            if ui
                                                .switch(&mut custom, "单独")
                                                .disabled(!enabled)
                                                .changed()
                                            {
                                                row_changed = true;
                                            }
                                            if ui
                                                .time_input(&mut app_time)
                                                .w(96)
                                                .disabled(!enabled || !custom)
                                                .changed()
                                            {
                                                row_changed = true;
                                            }
                                        });
                                    });
                                if row_changed {
                                    changed = true;
                                    if custom {
                                        let hour = app_time
                                            .map(|t| t.hour() as u32)
                                            .unwrap_or(cur_hour);
                                        let minute = app_time
                                            .map(|t| t.minute() as u32)
                                            .unwrap_or(cur_minute);
                                        auto.app_times.insert(key.clone(), (hour, minute));
                                    } else {
                                        auto.app_times.remove(key);
                                    }
                                }
                            }
                        });

                        ui.card().children(|ui| {
                            ui.text("签到行为").font_medium();
                            ui.checkbox(&mut force, "忽略今日缓存（强制重新签到）");
                            ui.text("开启后「全部签到」与单项「重新签到」都会忽略当日缓存重新执行。")
                                .text_sm()
                                .muted();
                        });

                        ui.card().children(|ui| {
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .children(|ui| {
                                    ui.text("应用扫描").font_medium();
                                    if ui
                                        .button("重新扫描")
                                        .small()
                                        .outline()
                                        .icon(IconName::Search)
                                        .disabled(running)
                                        .clicked()
                                    {
                                        rescan = true;
                                    }
                                });
                            ui.text(format!(
                                "已找到 {installed}/{total} 个应用；未找到的应用可在主窗口点击「选择应用…」手动指定。"
                            ))
                            .text_sm()
                            .muted();
                            ui.text(format!("扫描目录：{scan_dirs}"))
                                .text_sm()
                                .muted();
                        });

                        ui.card().children(|ui| {
                            ui.text("状态目录").font_medium();
                            ui.text(&state_dir).text_sm().mono();
                            ui.text("签到记录、应用路径与界面设置保存在此目录。")
                                .text_sm()
                                .muted();
                        });
                    });
                });
            ui.row()
                .w_fill()
                .px(20)
                .pt(8)
                .pb(16)
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.text("修改后自动保存").text_sm().muted();
                    if ui.button("完成").primary().clicked() {
                        ui.close_window();
                    }
                });
        });

        self.force = force;
        if changed {
            let hour = time.map(|t| t.hour() as u32).unwrap_or(auto.hour);
            let minute = time.map(|t| t.minute() as u32).unwrap_or(auto.minute);
            self.apply_settings(
                enabled,
                hour,
                minute,
                auto.on_start,
                auto.app_times,
                auto.relaunch_running,
                auto.keep_cdp,
            );
        }
        if rescan {
            self.rescan();
        }
        self.sync_native_menu();
    }

    /// 「关于」窗口：版本、运行模式与当前状态摘要。
    fn about_ui(&mut self, ui: &mut Ui<'_>) {
        let installed = self.apps.iter().filter(|a| a.installed).count();
        let total = self.apps.len();
        let auto_state = if self.auto_enabled {
            let time_desc = if self.auto.app_times.is_empty() {
                format!("每天 {}", self.auto.time_label())
            } else {
                format!(
                    "默认 {}，{} 个应用单独设置",
                    self.auto.time_label(),
                    self.auto.app_times.len()
                )
            };
            format!(
                "{time_desc}（启动时补签{}）",
                if self.auto.on_start { "开启" } else { "关闭" }
            )
        } else {
            "已关闭".to_string()
        };
        let scan_dirs = if self.scan_dirs.is_empty() {
            "（未配置）".to_string()
        } else {
            self.scan_dirs.join("、")
        };
        ui.set_title("关于 agent-checkin");
        ui.column().fill().p(20).gap(12).children(|ui| {
            ui.row().gap(8).items_center().children(|ui| {
                ui.heading("agent-checkin");
                ui.badge(format!("v{}", env!("CARGO_PKG_VERSION")));
                if self.demo {
                    ui.badge("演示模式").warning();
                }
            });
            ui.text("通过 CDP 自动完成 AI 客户端每日签到").muted();
            ui.card().children(|ui| {
                info_row(ui, "应用", &format!("共 {total} 个，已找到 {installed} 个"));
                info_row(ui, "自动打卡", &auto_state);
                info_row(ui, "状态目录", &self.state_dir);
                info_row(ui, "扫描目录", &scan_dirs);
            });
            ui.text("独立 UI 子项目 · CPUI 0.4 · 与 CLI 共用 agent-checkin 服务门面")
                .text_sm()
                .muted();
            ui.spacer();
            ui.row().w_fill().justify_end().children(|ui| {
                if ui.button("关闭").primary().clicked() {
                    ui.close_window();
                }
            });
        });
    }

    fn footer(&self, ui: &mut Ui<'_>) {
        ui.row().w_fill().justify_between().items_center().children(|ui| {
            ui.text("独立 UI 子项目 · CPUI 0.4 · 关闭窗口后常驻菜单栏状态项，可从状态项菜单重新打开或退出")
                .text_sm()
                .muted();
            if self.demo {
                ui.badge("演示数据，不写入真实状态").warning();
            }
        });
    }
}

impl App for CheckinApp {
    /// 签到进行中拒绝关闭主窗口：保证后台任务与主项目的 RAII 进程清理守卫正常执行完毕；
    /// 空闲时允许关闭主窗口，此时应用不退出而是常驻系统菜单栏状态项（状态项菜单「打开签到面板」
    /// 或点击 Dock 图标可重新打开）。设置 / 关于等辅助窗口可随时关闭。
    fn close_requested(&mut self, window: Window) -> bool {
        if window == settings_window() || window == about_window() {
            return true;
        }
        self.running.is_none()
    }

    /// 系统菜单回调经队列 + Waker 唤醒这里，在主线程中执行打开窗口 / 签到 / 退出等命令。
    ///
    /// 主窗口关闭后应用常驻系统菜单栏状态项：不因窗口全部关闭而退出，只有状态项菜单
    /// 「退出 agent-checkin」或 ⌘Q 才会退出。
    fn update(&mut self, app: &mut AppControl<'_>) {
        #[cfg(target_os = "macos")]
        self.handle_native_menu(app);
        self.window_open
            .store(!app.windows().is_empty(), Ordering::Relaxed);
        self.ensure_ticker(app.waker());
        // 没有窗口时界面不会重绘：在 update 中收取后台任务进度并检查每日自动打卡，
        // 保证常驻状态栏期间任务与定时照常运行。
        self.drain_events();
        let needs_main = self.maybe_auto_checkin(app.waker());
        if needs_main {
            // 自动打卡需要用户确认是否退出已打开客户端：打开主窗口并弹出确认框。
            self.show_main(app);
        }
        // 点击 Dock 图标重新打开应用（macOS）：主窗口已关闭则重新打开，否则前置。
        if app.reopened() {
            self.show_main(app);
        }
        self.sync_native_menu();
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        // 有窗口在绘制：常驻唤醒线程暂停额外唤醒，由界面重绘定时器负责调度。
        self.window_open.store(true, Ordering::Relaxed);
        self.drain_events();
        self.drain_dialog(ui);
        let window = ui.window();
        let needs_main = self.maybe_auto_checkin(ui.waker());
        if needs_main && window != Window::MAIN {
            // 当前只打开了设置/关于窗口：同时打开主窗口并弹出退出确认框。
            ui.open_window(Window::MAIN, main_options());
        }
        #[cfg(target_os = "macos")]
        macos_menu::set_waker(ui.waker());
        self.sync_native_menu();
        if self.running.is_some() {
            // 运行期间定时刷新，更新已耗时与进度条。
            ui.request_repaint_after(Duration::from_millis(100));
        } else if self.auto_enabled {
            // 空闲时定期唤醒检查是否到达每日定时时刻（最多每 60s 检查一次，兼顾休眠唤醒与改表）。
            let wait = timeutil::seconds_until(self.auto.hour, self.auto.minute).clamp(1, 60);
            ui.request_repaint_after(Duration::from_secs(wait));
        }

        if window == settings_window() {
            self.settings_ui(ui);
            return;
        }
        if window == about_window() {
            self.about_ui(ui);
            return;
        }

        if self.start_with_settings {
            self.start_with_settings = false;
            ui.open_window(settings_window(), settings_options());
        }

        let mut action: Option<Action> = None;
        let mut relaunch_decision: Option<RelaunchDecision> = None;
        ui.column().fill().p(20).gap(14).children(|ui| {
            self.header(ui);
            self.toolbar(ui, &mut action);

            if let Some(err) = &self.error {
                ui.alert(err).danger().title("操作失败");
            }
            if let Some(text) = &self.skip_notice {
                ui.alert(text).warning().title("已跳过部分应用");
            }
            if let Some((text, all_ok)) = &self.summary {
                if *all_ok {
                    ui.alert(text).success().title("本次结果");
                } else {
                    ui.alert(text).warning().title("本次结果");
                }
            }
            if self.pending_relaunch.is_none() && self.running.is_none() {
                let missed = self.missed_keys();
                if !missed.is_empty() {
                    self.missed_card(ui, &missed, &mut action);
                }
            }

            self.app_list(ui, &mut action);
            self.footer(ui);
        });

        // 确认框独立于主界面内容：以模态弹窗覆盖在主窗口之上，而不是嵌在签到列表里。
        if window == Window::MAIN {
            self.pending_relaunch_dialog(ui, &mut relaunch_decision);
        }
        if let Some(decision) = relaunch_decision {
            self.resolve_pending_relaunch(ui.waker(), decision);
        }

        match action {
            Some(Action::All) => {
                let keys: Vec<String> = self.apps.iter().map(|a| a.key.clone()).collect();
                self.begin_job(
                    ui.waker(),
                    RunRequest {
                        force: self.force,
                        app: None,
                        apps: None,
                        allow_relaunch: false,
                    },
                    keys,
                    "全部应用".into(),
                );
            }
            Some(Action::One(key)) => {
                let app = self.apps.iter().find(|a| a.key == key);
                let name = app.map(|a| a.name.clone()).unwrap_or_else(|| key.clone());
                let already_done = app
                    .and_then(|a| a.today.as_ref())
                    .is_some_and(|record| record.ok);
                self.begin_job(
                    ui.waker(),
                    RunRequest {
                        force: self.force || already_done,
                        app: Some(key.clone()),
                        apps: None,
                        allow_relaunch: false,
                    },
                    vec![key],
                    name,
                );
            }
            Some(Action::Missed) => {
                let keys = self.missed_keys();
                if !keys.is_empty() {
                    self.begin_job(
                        ui.waker(),
                        RunRequest {
                            force: false,
                            app: None,
                            apps: None,
                            allow_relaunch: false,
                        },
                        keys,
                        "漏签重试".into(),
                    );
                }
            }
            Some(Action::Refresh) => self.refresh(),
            Some(Action::Rescan) => self.rescan(),
            Some(Action::Pick(key)) => {
                let name = self
                    .apps
                    .iter()
                    .find(|a| a.key == key)
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| key.clone());
                self.pick_target = Some(key.clone());
                ui.show_file_dialog(
                    format!("pick-{key}"),
                    FileDialog::open_file().title(format!("选择「{name}」的应用包（.app）")),
                );
            }
            Some(Action::ResetPath(key)) => self.reset_path(&key),
            Some(Action::OpenSettings) => {
                ui.open_window(settings_window(), settings_options());
            }
            None => {}
        }
        self.sync_native_menu();
    }
}

fn info_row(ui: &mut Ui<'_>, label: &str, value: &str) {
    ui.column().gap(2).children(|ui| {
        ui.text(label).text_sm().muted();
        ui.text(value);
    });
}

/// 自动打卡调度计划（纯函数，便于测试）：返回需要立即自动打卡的应用 key 列表，
/// 以及应标记为已处理的 `(key, 周期标识)` 列表。
///
/// 每个应用以自己生效的自动打卡时间 `auto.time_for(key)` 作为每日触发时刻与打卡周期日界：
/// - 只有到达该时刻后才会触发（不会在配置时间之前打卡）；
/// - 当前周期内已成功签到的应用只做标记、不触发；
/// - 到达时刻且当前周期尚未处理（未触发过、或周期标识变化进入新周期）的应用需要触发。
fn plan_auto_checkin(
    apps: &[AppInfo],
    auto: &AutoCheckinConfig,
    today: &str,
    yesterday: &str,
    now_minutes: u32,
    handled: &HashMap<String, String>,
) -> (Vec<String>, Vec<(String, String)>) {
    let mut due = Vec::new();
    let mut marks = Vec::new();
    for app in apps.iter().filter(|app| app.installed) {
        let (hour, minute) = auto.time_for(&app.key);
        let (cycle_id, cycle_start) =
            timeutil::cycle_bounds(today, yesterday, now_minutes, hour, minute);
        if record_fresh(app, &cycle_start) {
            marks.push((app.key.clone(), cycle_id));
            continue;
        }
        let target_reached = now_minutes >= hour * 60 + minute;
        let handled_now = handled.get(&app.key) == Some(&cycle_id);
        if target_reached && !handled_now {
            marks.push((app.key.clone(), cycle_id));
            due.push(app.key.clone());
        }
    }
    (due, marks)
}

/// 应用记录的时间戳是否落在当前打卡周期内（不判断成功与否）。
fn record_in_cycle(app: &AppInfo, cycle_start: &str) -> bool {
    app.today
        .as_ref()
        .is_some_and(|record| timeutil::timestamp_in_cycle(&record.timestamp, cycle_start))
}

/// 应用在当前打卡周期内是否已成功签到：成功且时间戳不早于周期起点。
/// 周期起点之前的成功记录不再算已完成，过了自动打卡时间后需要重新签到。
fn record_fresh(app: &AppInfo, cycle_start: &str) -> bool {
    app.today
        .as_ref()
        .is_some_and(|record| record.ok && timeutil::timestamp_in_cycle(&record.timestamp, cycle_start))
}

/// 状态标签文案：未到该应用生效打卡时间时不显示「未签到」或「失败」，而显示「未到时间」。
fn status_badge_text(
    app: &AppInfo,
    running: bool,
    in_cycle: bool,
    fresh: bool,
    due: bool,
) -> &'static str {
    if running {
        return "进行中";
    }
    if !app.installed {
        return "未安装";
    }
    // 未到该应用生效打卡时间：即使上一周期起点之后的记录仍算「本周期已完成」，
    // 也不能显示「已签到」，否则会让人误以为今天已到点并完成签到。
    if !due {
        return "未到时间";
    }
    if fresh {
        return match app.today.as_ref().map(|record| record.status.as_str()) {
            Some("already_claimed") => "今日已签",
            _ => "已签到",
        };
    }
    if in_cycle {
        // not_ready 是「当时未到时间」的记录；现在已到时间，应视为待签到而非失败。
        if app.today.as_ref().is_some_and(|r| r.status == "not_ready") {
            return "未签到";
        }
        return "失败";
    }
    // 已到打卡时间，但无记录或仅有早于当前周期起点的旧记录。
    "未签到"
}

fn status_badge(ui: &mut Ui<'_>, text: &'static str) {
    let badge = ui.badge(text);
    match text {
        "进行中" => {
            badge.primary();
        }
        "未安装" => {
            badge.warning();
        }
        "今日已签" | "已签到" => {
            badge.success();
        }
        "失败" => {
            badge.danger();
        }
        _ => {
            // 「未到时间」「未签到」使用中性样式。
        }
    }
}

fn detail_text(
    app: &AppInfo,
    scan_dirs: &[String],
    in_cycle: bool,
    fresh: bool,
    due: bool,
    auto: &AutoCheckinConfig,
) -> String {
    let source = app.source.label();
    let time_note = if auto.has_custom_time(&app.key) {
        format!("自动打卡 {}（单独）", auto.time_label_for(&app.key))
    } else {
        format!("自动打卡 {}", auto.time_label_for(&app.key))
    };
    if !app.installed {
        let scanned = if scan_dirs.is_empty() {
            "未配置扫描目录".to_string()
        } else {
            format!("已扫描：{}", scan_dirs.join("、"))
        };
        return format!(
            "未找到客户端（{}）：{} · {}；可点击「选择应用…」手动指定 · {time_note}",
            source, app.app_path, scanned
        );
    }
    let state = if !due {
        format!("未到打卡时间 {}，到点后自动签到", auto.time_label_for(&app.key))
    } else {
        match &app.today {
            Some(record) if in_cycle && !record.message.is_empty() => record.message.clone(),
            Some(_) if in_cycle => {
                if fresh {
                    "本周期已有签到记录".to_string()
                } else {
                    "本周期签到失败".to_string()
                }
            }
            Some(record) if !record.message.is_empty() => {
                format!("本周期尚未签到（上次：{}）", record.message)
            }
            _ => "本周期尚未签到".to_string(),
        }
    };
    format!("{state} · 路径：{}（{source}） · {time_note}", app.app_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Backend, DemoBackend};

    fn app_with_demo(delay_ms: u64) -> CheckinApp {
        let backend = Arc::new(DemoBackend::with_delay_ms(delay_ms));
        CheckinApp::new(backend, true)
    }

    fn wait_until_idle(app: &mut CheckinApp) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.running.is_some() {
            app.drain_events();
            if app.running.is_some() {
                assert!(Instant::now() < deadline, "后台任务未在预期时间内结束");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// 通过设置面板同一路径修改全局签到时间（持久化到演示后端，避免 refresh 时被快照覆盖）。
    fn set_global_time(app: &mut CheckinApp, hour: u32, minute: u32) {
        let enabled = app.auto_enabled;
        let on_start = app.auto.on_start;
        let app_times = app.auto.app_times.clone();
        let relaunch_running = app.auto.relaunch_running;
        let keep_cdp = app.auto.keep_cdp;
        app.apply_settings(
            enabled,
            hour,
            minute,
            on_start,
            app_times,
            relaunch_running,
            keep_cdp,
        );
    }

    #[test]
    fn auto_checkin_prompts_before_quitting_running_clients() {
        let backend = Arc::new(
            DemoBackend::with_delay_ms(0).with_blocked(&["trae_cn", "workbuddy_intl"]),
        );
        let mut app = CheckinApp::new(backend.clone(), true);
        set_global_time(&mut app, 0, 0);

        // 自动打卡到点且需要退出已打开客户端：先挂起并请求打开主窗口确认，不直接启动/退出。
        let needs_main = app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(needs_main, "需要退出已打开客户端时应请求打开主窗口提示确认");
        assert!(app.running.is_none(), "确认前不应启动任务或退出客户端");
        assert!(backend.recorded_requests().is_empty());
        {
            let pending = app.pending_relaunch.as_ref().expect("应进入待确认状态");
            assert_eq!(pending.label, AUTO_LABEL);
            assert!(!pending.request.allow_relaunch);
            assert_eq!(
                pending.needs_quit,
                vec!["workbuddy_intl".to_string(), "trae_cn".to_string()]
            );
            assert!(pending.keys.contains(&"qoder_cn".to_string()));
        }
        assert!(app.auto_status_text().contains("等待确认"));
        // 待确认期间不重复触发。
        assert!(!app.maybe_auto_checkin(Waker::new(|| {})));

        // 用户确认后才启动任务，并携带 allow_relaunch = true（核心层据此才允许退出客户端）。
        app.resolve_pending_relaunch(Waker::new(|| {}), RelaunchDecision::Confirm);
        assert!(app.pending_relaunch.is_none());
        assert_eq!(app.running.as_ref().unwrap().label, AUTO_LABEL);
        wait_until_idle(&mut app);
        let requests = backend.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].allow_relaunch);
        assert_eq!(
            requests[0].apps.as_ref().unwrap(),
            &vec![
                "workbuddy_intl".to_string(),
                "trae_cn".to_string(),
                "qoder_cn".to_string()
            ]
        );
    }

    #[test]
    fn skipping_running_clients_keeps_missed_reminder_and_retry_prompts_again() {
        let backend = Arc::new(DemoBackend::with_delay_ms(0).with_blocked(&["trae_cn"]));
        let mut app = CheckinApp::new(backend.clone(), true);
        set_global_time(&mut app, 0, 0);
        assert!(app.maybe_auto_checkin(Waker::new(|| {})));
        let keys = app.pending_relaunch.as_ref().unwrap().keys.clone();

        // 选择「跳过这些应用」：只执行其余应用，不退出 TRAE CN。
        app.resolve_pending_relaunch(Waker::new(|| {}), RelaunchDecision::Skip);
        assert!(app.pending_relaunch.is_none());
        let job = app.running.as_ref().expect("其余应用应继续执行");
        assert!(!job.pending.contains("trae_cn"));
        assert!(job.pending.contains("workbuddy_intl"));
        wait_until_idle(&mut app);

        assert!(app
            .skip_notice
            .as_deref()
            .unwrap_or("")
            .contains("TRAE CN"));
        let requests = backend.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].allow_relaunch);
        let ran = requests[0].apps.clone().unwrap();
        assert!(!ran.contains(&"trae_cn".to_string()));
        assert_eq!(ran.len(), keys.len() - 1);

        // 跳过的应用不写失败记录、计入漏打卡提醒。
        assert_eq!(app.missed_keys(), vec!["trae_cn".to_string()]);
        assert!(app.auto_status_text().contains("漏打卡"));

        // 重新打卡漏签应用：再次进入待确认，确认前仍不退出。
        let missed = app.missed_keys();
        app.begin_job(
            Waker::new(|| {}),
            RunRequest {
                force: false,
                app: None,
                apps: None,
                allow_relaunch: false,
            },
            missed,
            "漏签重试".into(),
        );
        assert!(app.running.is_none());
        let pending = app.pending_relaunch.as_ref().expect("应再次进入待确认");
        assert_eq!(pending.label, "漏签重试");
        assert_eq!(pending.needs_quit, vec!["trae_cn".to_string()]);

        // 选择「稍后再说」：不执行、不退出，保留漏打卡提醒。
        app.resolve_pending_relaunch(Waker::new(|| {}), RelaunchDecision::Cancel);
        assert!(app.running.is_none());
        assert!(app
            .skip_notice
            .as_deref()
            .unwrap_or("")
            .contains("已取消"));
        assert_eq!(app.missed_keys(), vec!["trae_cn".to_string()]);
    }

    #[test]
    fn relaunch_disabled_skips_running_clients_without_prompt() {
        let backend = Arc::new(DemoBackend::with_delay_ms(0).with_blocked(&["trae_cn"]));
        let mut app = CheckinApp::new(backend.clone(), true);
        let enabled = app.auto_enabled;
        let on_start = app.auto.on_start;
        app.apply_settings(enabled, 0, 0, on_start, BTreeMap::new(), false, false);
        assert!(!app.auto.relaunch_running);

        assert!(!app.maybe_auto_checkin(Waker::new(|| {})));
        assert!(app.pending_relaunch.is_none(), "关闭配置时不应弹确认");
        let job = app.running.as_ref().expect("其余应用应继续执行");
        assert!(!job.pending.contains("trae_cn"));
        wait_until_idle(&mut app);

        assert!(app
            .skip_notice
            .as_deref()
            .unwrap_or("")
            .contains("TRAE CN"));
        assert_eq!(app.missed_keys(), vec!["trae_cn".to_string()]);
        let requests = backend.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].allow_relaunch);
        assert!(!requests[0]
            .apps
            .as_ref()
            .unwrap()
            .contains(&"trae_cn".to_string()));
    }

    #[test]
    fn manual_checkin_asks_before_quitting_open_client() {
        let backend = Arc::new(DemoBackend::with_delay_ms(0).with_blocked(&["trae_cn"]));
        let mut app = CheckinApp::new(backend.clone(), true);
        set_global_time(&mut app, 0, 0);
        let keys: Vec<String> = app.apps.iter().map(|a| a.key.clone()).collect();
        let due = backend.due_keys(&keys, false);
        // 统一边界：本周期已签的 workbuddy、未安装的 qoder_intl 都不进入任务，更不会被退出。
        assert!(!due.contains(&"workbuddy".to_string()));
        assert!(!due.contains(&"qoder_intl".to_string()));
        app.begin_job(
            Waker::new(|| {}),
            RunRequest {
                force: false,
                app: None,
                apps: None,
                allow_relaunch: false,
            },
            keys.clone(),
            "全部应用".into(),
        );
        assert!(app.running.is_none(), "确认前不应启动任务");
        let pending = app.pending_relaunch.as_ref().expect("手动签到同样需要确认");
        assert_eq!(pending.needs_quit, vec!["trae_cn".to_string()]);
        assert_eq!(pending.keys, due);

        app.resolve_pending_relaunch(Waker::new(|| {}), RelaunchDecision::Confirm);
        let job = app.running.as_ref().expect("确认后应启动任务");
        assert_eq!(job.label, "全部应用");
        assert_eq!(job.total, due.len());
        wait_until_idle(&mut app);
        assert!(backend.recorded_requests()[0].allow_relaunch);
    }

    #[test]
    fn manual_checkin_respects_not_due_and_already_done_boundary() {
        let backend = Arc::new(DemoBackend::with_delay_ms(0).with_blocked(&[
            "trae_cn",
            "workbuddy",
        ]));
        let mut app = CheckinApp::new(backend.clone(), true);
        // 全局打卡时间设为未来时刻（23:59），所有应用均未到时间。
        let now = timeutil::local_minutes();
        if now >= 23 * 60 + 59 {
            return;
        }
        set_global_time(&mut app, 23, 59);
        let keys: Vec<String> = app.apps.iter().map(|a| a.key.clone()).collect();
        app.begin_job(
            Waker::new(|| {}),
            RunRequest {
                force: false,
                app: None,
                apps: None,
                allow_relaunch: false,
            },
            keys.clone(),
            "全部应用".into(),
        );
        assert!(app.running.is_none());
        assert!(app.pending_relaunch.is_none(), "未到打卡时间不应提示退出客户端");
        assert!(app
            .skip_notice
            .as_deref()
            .unwrap_or("")
            .contains("未到各自"));
        assert!(backend.recorded_requests().is_empty());

        // 到点后，本周期已成功的应用（workbuddy）仍不触发确认/退出；强制重签时才允许。
        set_global_time(&mut app, 0, 0);
        app.begin_job(
            Waker::new(|| {}),
            RunRequest {
                force: false,
                app: None,
                apps: None,
                allow_relaunch: false,
            },
            keys.clone(),
            "全部应用".into(),
        );
        let pending = app.pending_relaunch.as_ref().expect("到点后应提示确认");
        assert_eq!(pending.needs_quit, vec!["trae_cn".to_string()]);
        assert!(!pending.needs_quit.contains(&"workbuddy".to_string()));
        app.resolve_pending_relaunch(Waker::new(|| {}), RelaunchDecision::Cancel);

        app.begin_job(
            Waker::new(|| {}),
            RunRequest {
                force: true,
                app: None,
                apps: None,
                allow_relaunch: false,
            },
            vec!["workbuddy".to_string()],
            "WorkBuddy（国内版）".into(),
        );
        let pending = app.pending_relaunch.as_ref().expect("强制重签已签应用时仍需确认");
        assert_eq!(pending.needs_quit, vec!["workbuddy".to_string()]);
    }

    #[test]
    fn starts_with_snapshot_data() {
        let app = app_with_demo(0);
        assert_eq!(app.apps.len(), 5);
        assert!(app.error.is_none());
        assert!(app.today.len() == 10, "today should be YYYY-MM-DD");
    }

    #[test]
    fn all_job_updates_progress_summary_and_cache() {
        let mut app = app_with_demo(0);
        let keys: Vec<String> = app.apps.iter().map(|a| a.key.clone()).collect();
        app.start_job(
            Waker::new(|| {}),
            RunRequest {
                force: false,
                app: None,
                apps: None,
                allow_relaunch: false,
            },
            keys,
            "全部应用".into(),
        );
        assert!(app.running.is_some());
        wait_until_idle(&mut app);
        assert!(app.error.is_none());
        let (summary, all_ok) = app.summary.clone().unwrap();
        assert!(!all_ok, "演示数据含未安装应用，应存在失败项");
        assert!(summary.contains("5"), "summary: {summary}");

        let trae = app.apps.iter().find(|a| a.key == "trae_cn").unwrap();
        assert_eq!(trae.today.as_ref().unwrap().status, "claimed");
        let qoder_intl = app.apps.iter().find(|a| a.key == "qoder_intl").unwrap();
        assert!(!qoder_intl.installed);
    }

    #[test]
    fn single_app_job_marks_force_when_already_done() {
        let mut app = app_with_demo(0);
        // workbuddy 初始已有今日记录，点击单项应强制重新签到而不是缓存命中。
        app.start_job(
            Waker::new(|| {}),
            RunRequest {
                force: true,
                app: Some("workbuddy".into()),
                apps: None,
                allow_relaunch: false,
            },
            vec!["workbuddy".into()],
            "WorkBuddy（国内版）".into(),
        );
        wait_until_idle(&mut app);
        let wb = app.apps.iter().find(|a| a.key == "workbuddy").unwrap();
        assert_eq!(wb.today.as_ref().unwrap().status, "claimed");
        assert_eq!(app.summary.as_ref().unwrap().1, true);
    }

    #[test]
    fn refuses_close_while_running_then_allows_after_finish() {
        let mut app = app_with_demo(30);
        app.start_job(
            Waker::new(|| {}),
            RunRequest {
                force: false,
                app: Some("trae_cn".into()),
                apps: None,
                allow_relaunch: false,
            },
            vec!["trae_cn".into()],
            "TRAE CN".into(),
        );
        assert!(!app.close_requested(cpui::Window::MAIN));
        wait_until_idle(&mut app);
        assert!(app.close_requested(cpui::Window::MAIN));
    }

    #[test]
    fn renders_offscreen_without_panicking() {
        let app = app_with_demo(0);
        cpui::doctest::run(app);
    }

    /// 离屏帧探针：在主窗口绘制时记录确认框是否处于打开状态。
    struct DialogProbe {
        app: CheckinApp,
        saw_open: Arc<AtomicBool>,
    }

    impl App for DialogProbe {
        fn update(&mut self, control: &mut AppControl<'_>) {
            self.app.update(control);
        }

        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.app.ui(ui);
            if ui.window() == Window::MAIN && ui.is_dialog_open(CONFIRM_DIALOG) {
                self.saw_open.store(true, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn confirmation_is_shown_as_modal_dialog() {
        let backend = Arc::new(DemoBackend::with_delay_ms(0).with_blocked(&["trae_cn"]));
        let mut app = CheckinApp::new(backend, true);
        set_global_time(&mut app, 0, 0);
        assert!(app.maybe_auto_checkin(Waker::new(|| {})));
        assert!(app.pending_relaunch.is_some());
        let saw_open = Arc::new(AtomicBool::new(false));
        cpui::doctest::run(DialogProbe {
            app,
            saw_open: Arc::clone(&saw_open),
        });
        assert!(
            saw_open.load(Ordering::Relaxed),
            "退出确认应以独立模态确认框呈现"
        );
    }

    #[test]
    fn renders_pending_relaunch_and_missed_cards_offscreen() {
        // 待确认退出弹窗。
        let backend = Arc::new(DemoBackend::with_delay_ms(0).with_blocked(&["trae_cn"]));
        let mut app = CheckinApp::new(backend.clone(), true);
        set_global_time(&mut app, 0, 0);
        assert!(app.maybe_auto_checkin(Waker::new(|| {})));
        assert!(app.pending_relaunch.is_some());
        cpui::doctest::run(app);

        // 跳过后的漏打卡提醒卡片。
        let mut app = CheckinApp::new(backend, true);
        set_global_time(&mut app, 0, 0);
        assert!(app.maybe_auto_checkin(Waker::new(|| {})));
        app.resolve_pending_relaunch(Waker::new(|| {}), RelaunchDecision::Skip);
        wait_until_idle(&mut app);
        assert!(app.pending_relaunch.is_none());
        assert!(!app.missed_keys().is_empty());
        cpui::doctest::run(app);
    }

    #[test]
    fn auto_checkin_triggers_on_start_and_once_per_cycle() {
        let mut app = app_with_demo(0);
        assert!(app.auto_enabled);
        // 默认签到时间 10:00（客户端 10:00 后才开放当日打卡）；测试中改为当前已到达的 00:00。
        assert_eq!(app.auto.time_label(), "10:00");
        set_global_time(&mut app, 0, 0);
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_some(), "到达签到时间且本周期未完成时应自动打卡");
        wait_until_idle(&mut app);
        let (summary, _) = app.summary.clone().unwrap();
        assert!(summary.starts_with("自动打卡："), "summary: {summary}");
        assert!(app.all_installed_fresh(), "完成后当前周期应全部已签");
        let (cycle_id, _) = timeutil::checkin_cycle(app.auto.hour, app.auto.minute);
        for info in app.apps.iter().filter(|a| a.installed) {
            assert_eq!(
                app.auto_cycles.get(&info.key).map(String::as_str),
                Some(cycle_id.as_str())
            );
        }

        // 同一打卡周期内不再重复自动触发。
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_none());
    }

    #[test]
    fn auto_checkin_waits_until_scheduled_time() {
        let mut app = app_with_demo(0);
        app.auto.on_start = true;
        // 默认 10:00：未到 10:00 时即使开启启动补签也不应提前打卡。
        if timeutil::local_minutes() < 10 * 60 {
            app.maybe_auto_checkin(Waker::new(|| {}));
            assert!(app.running.is_none(), "未到签到时间不应自动打卡");
        }
        // 到达签到时间后触发。
        set_global_time(&mut app, 0, 0);
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_some(), "到达签到时间后应自动打卡");
        wait_until_idle(&mut app);
    }

    #[test]
    fn stale_records_before_cycle_start_do_not_count_as_done() {
        let mut app = app_with_demo(0);
        app.auto.on_start = false;
        set_global_time(&mut app, 0, 0);
        // 所有已安装应用都有成功记录，但时间戳早于当前周期起点（旧周期的记录）。
        for app in app.apps.iter_mut().filter(|a| a.installed) {
            app.today = Some(DayRecord {
                ok: true,
                status: "claimed".into(),
                message: "旧周期签到成功".into(),
                timestamp: "2000-01-01 00:00:00".into(),
            });
        }
        assert!(!app.all_installed_fresh());
        // 已到自动打卡时刻：旧记录不算完成，应重新触发签到。
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_some(), "旧周期记录不应阻止重新签到");
        wait_until_idle(&mut app);
        assert!(app.all_installed_fresh(), "重新签到后当前周期应已完成");
    }

    #[test]
    fn fresh_records_in_cycle_skip_auto_checkin() {
        let mut app = app_with_demo(0);
        app.auto.on_start = true;
        set_global_time(&mut app, 0, 0);
        // 当前周期内已全部签到成功：启动补签与到点触发都不应再执行。
        for app in app.apps.iter_mut().filter(|a| a.installed) {
            app.today = Some(DayRecord {
                ok: true,
                status: "claimed".into(),
                message: "本周期签到成功".into(),
                timestamp: timeutil::local_datetime(),
            });
        }
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_none(), "本周期已完成时不应重复签到");
        let (cycle_id, _) = timeutil::checkin_cycle(app.auto.hour, app.auto.minute);
        for info in app.apps.iter().filter(|a| a.installed) {
            assert_eq!(
                app.auto_cycles.get(&info.key).map(String::as_str),
                Some(cycle_id.as_str())
            );
        }
    }

    #[test]
    fn reopening_ui_retriggers_incomplete_cycle() {
        let mut app = app_with_demo(0);
        app.auto.on_start = true;
        set_global_time(&mut app, 0, 0);
        // 本周期已自动执行过（各应用 auto_cycles 为当前周期），但记录早于周期起点（过了自动打卡时间）。
        for app in app.apps.iter_mut().filter(|a| a.installed) {
            app.today = Some(DayRecord {
                ok: true,
                status: "claimed".into(),
                message: "旧周期签到成功".into(),
                timestamp: "2000-01-01 00:00:00".into(),
            });
        }
        let (cycle_id, _) = timeutil::checkin_cycle(app.auto.hour, app.auto.minute);
        let installed_keys: Vec<String> = app
            .apps
            .iter()
            .filter(|a| a.installed)
            .map(|a| a.key.clone())
            .collect();
        for key in installed_keys {
            app.auto_cycles.insert(key, cycle_id.clone());
        }
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_none(), "同一周期已自动执行过，不重复触发");

        // 重新打开界面：清除周期标记后再次评估，未完成则重新签到。
        app.rearm_cycle();
        assert!(app.auto_cycles.is_empty());
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_some(), "重新打开界面后应重新签到");
        wait_until_idle(&mut app);
        assert!(app.all_installed_fresh());
    }

    #[test]
    fn plan_auto_checkin_respects_per_app_times() {
        let base = app_with_demo(0);
        let mut apps = base.apps.clone();
        // 固定时间场景：全局 10:00，workbuddy 单独 10:05，trae_cn 单独 10:15。
        let mut auto = AutoCheckinConfig {
            enabled: true,
            hour: 10,
            minute: 0,
            on_start: true,
            app_times: Default::default(),
            relaunch_running: true,
            keep_cdp: false,
        };
        auto.app_times.insert("workbuddy".into(), (10, 5));
        auto.app_times.insert("trae_cn".into(), (10, 15));
        let today = "2026-12-31";
        let yesterday = "2026-12-30";
        let set_record = |apps: &mut Vec<AppInfo>, key: &str, ts: &str| {
            let app = apps.iter_mut().find(|a| a.key == key).unwrap();
            app.today = Some(DayRecord {
                ok: true,
                status: "claimed".into(),
                message: "已签".into(),
                timestamp: ts.into(),
            });
        };
        let handled = HashMap::new();

        // 09:00：所有应用都未到各自签到时间（即使开启启动补签也不提前打卡）。
        let (due, _) = plan_auto_checkin(&apps, &auto, today, yesterday, 9 * 60, &handled);
        assert!(due.is_empty(), "未到签到时间不应触发: {due:?}");

        // 10:06：workbuddy（10:05）与跟随全局 10:00 的 workbuddy_intl 到点；trae_cn（10:15）未到点。
        // workbuddy 今天 09:00 的记录早于其 10:05 周期起点 → 已过期需重签；
        // qoder_cn 今天 10:01 的记录晚于全局 10:00 周期起点 → 本周期已完成，不触发。
        set_record(&mut apps, "workbuddy", "2026-12-31 09:00:00");
        set_record(&mut apps, "qoder_cn", "2026-12-31 10:01:00");
        let (due, marks) =
            plan_auto_checkin(&apps, &auto, today, yesterday, 10 * 60 + 6, &handled);
        assert_eq!(due, vec!["workbuddy".to_string(), "workbuddy_intl".to_string()]);
        let marked: Vec<&str> = marks.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(marked, vec!["workbuddy", "workbuddy_intl", "qoder_cn"]);
        assert!(marks.iter().all(|(_, cycle)| cycle == today));

        // 同一周期已处理过的应用不再重复触发；10:16 时 trae_cn（10:15）到点触发。
        let handled: HashMap<String, String> = marks.into_iter().collect();
        let (due, _) = plan_auto_checkin(&apps, &auto, today, yesterday, 10 * 60 + 16, &handled);
        assert_eq!(due, vec!["trae_cn".to_string()]);

        // 昨天 22:00 的成功记录（晚于昨天 10:05 的周期起点）在次日 10:00 前仍属于当前周期。
        set_record(&mut apps, "workbuddy", "2026-12-30 22:00:00");
        let (due, _) = plan_auto_checkin(&apps, &auto, today, yesterday, 8 * 60, &HashMap::new());
        assert!(due.is_empty(), "昨天周期起点后的记录仍有效: {due:?}");
        // 过了今天 10:05 进入新周期后，昨天的记录不再算完成。
        let (due, _) = plan_auto_checkin(&apps, &auto, today, yesterday, 10 * 60 + 6, &HashMap::new());
        assert!(due.contains(&"workbuddy".to_string()));
    }

    #[test]
    fn per_app_auto_times_persist_and_clear_cycle_marks() {
        let mut app = app_with_demo(0);
        let mut app_times = BTreeMap::new();
        app_times.insert("workbuddy".to_string(), (10, 5));
        app_times.insert("trae_cn".to_string(), (10, 15));
        app.auto_cycles
            .insert("workbuddy".into(), "2026-12-31".into());
        app.apply_settings(true, 10, 0, true, app_times.clone(), true, false);
        assert!(app.error.is_none());
        assert_eq!(app.auto.time_for("workbuddy"), (10, 5));
        assert_eq!(app.auto.time_for("trae_cn"), (10, 15));
        assert_eq!(app.auto.time_for("qoder_cn"), (10, 0));
        assert!(app.auto.has_custom_time("trae_cn"));
        assert!(!app.auto.has_custom_time("qoder_cn"));
        assert!(app.auto_cycles.is_empty(), "修改设置后应重新评估打卡周期");
        let snap = app.backend.snapshot().unwrap();
        assert_eq!(snap.auto_checkin.app_times, app_times);
        assert_eq!(snap.auto_checkin, app.auto);

        // 取消单独设置：恢复跟随全局时间并持久化。
        app.apply_settings(true, 10, 0, true, BTreeMap::new(), true, false);
        assert_eq!(app.auto.time_for("workbuddy"), (10, 0));
        assert!(app
            .backend
            .snapshot()
            .unwrap()
            .auto_checkin
            .app_times
            .is_empty());
    }

    #[test]
    fn record_freshness_uses_cycle_start() {
        let app = app_with_demo(0);
        let wb = app.apps.iter().find(|a| a.key == "workbuddy").unwrap();
        assert!(
            record_fresh(wb, "2000-01-01 00:00:00"),
            "记录晚于周期起点应视为已完成"
        );
        assert!(
            !record_fresh(wb, "2099-01-01 00:00:00"),
            "记录早于周期起点不算已完成"
        );
        assert!(!record_in_cycle(wb, "2099-01-01 00:00:00"));
        let failed = AppInfo {
            today: Some(DayRecord {
                ok: false,
                status: "failed".into(),
                message: "启动客户端失败".into(),
                timestamp: timeutil::local_datetime(),
            }),
            ..wb.clone()
        };
        assert!(
            record_in_cycle(&failed, "2000-01-01 00:00:00"),
            "失败记录仍在当前周期内"
        );
        assert!(
            !record_fresh(&failed, "2000-01-01 00:00:00"),
            "失败记录不算已完成"
        );
    }

    #[test]
    fn settings_and_about_windows_render_offscreen() {
        let mut app = app_with_demo(0);
        cpui::doctest::show(move |ui| app.settings_ui(ui));
        let mut app = app_with_demo(0);
        cpui::doctest::show(move |ui| app.about_ui(ui));
    }

    #[test]
    fn settings_flag_marks_startup_open() {
        let app = app_with_demo(0).open_settings_on_start();
        assert!(app.start_with_settings);
    }

    #[test]
    fn settings_changes_persist_and_sync_state() {
        let mut app = app_with_demo(0);
        app.apply_settings(false, 8, 30, false, BTreeMap::new(), false, false);
        assert!(!app.auto_enabled);
        assert!(!app.auto.enabled);
        assert_eq!(app.auto.time_label(), "08:30");
        assert!(!app.auto.on_start);
        assert!(!app.auto.relaunch_running);
        assert!(!app.auto.keep_cdp);
        assert!(app.error.is_none());
        let snap = app.backend.snapshot().unwrap();
        assert_eq!(snap.auto_checkin, app.auto);

        app.apply_settings(true, 8, 30, true, BTreeMap::new(), true, true);
        assert!(app.auto_enabled);
        assert!(app.auto.on_start);
        assert!(app.auto.relaunch_running);
        assert!(app.auto.keep_cdp);
        let snap = app.backend.snapshot().unwrap();
        assert_eq!(snap.auto_checkin, app.auto);
    }

    #[test]
    fn settings_and_about_windows_close_while_job_running() {
        let mut app = app_with_demo(30);
        app.start_job(
            Waker::new(|| {}),
            RunRequest {
                force: false,
                app: Some("trae_cn".into()),
                apps: None,
                allow_relaunch: false,
            },
            vec!["trae_cn".into()],
            "TRAE CN".into(),
        );
        assert!(!app.close_requested(cpui::Window::MAIN));
        assert!(app.close_requested(settings_window()));
        assert!(app.close_requested(about_window()));
        wait_until_idle(&mut app);
        assert!(app.close_requested(cpui::Window::MAIN));
    }

    #[test]
    fn auto_checkin_can_be_disabled_and_scheduled_time_triggers() {
        let mut app = app_with_demo(0);
        app.auto_enabled = false;
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_none(), "关闭后不应自动触发");

        // 关闭启动补签时，到达每日时刻仍会触发（00:00 在任何时刻都已到达）。
        let mut app = app_with_demo(0);
        app.auto.on_start = false;
        set_global_time(&mut app, 0, 0);
        app.maybe_auto_checkin(Waker::new(|| {}));
        assert!(app.running.is_some(), "到点应自动触发");
        wait_until_idle(&mut app);
    }

    #[test]
    fn main_window_action_prefers_focus_then_reopen() {
        assert_eq!(main_window_action(&[]), MainWindowAction::Open);
        assert_eq!(
            main_window_action(&[Window::named("settings")]),
            MainWindowAction::Open
        );
        assert_eq!(
            main_window_action(&[Window::MAIN, Window::named("settings")]),
            MainWindowAction::Focus
        );
    }

    #[test]
    fn update_keeps_app_resident_and_starts_ticker() {
        let mut app = app_with_demo(0);
        assert!(!app.ticker_started);
        // 主窗口打开时 update 只记录窗口状态并启动常驻唤醒线程，不请求退出。
        cpui::doctest::update(|control| app.update(control));
        assert!(app.ticker_started, "update 应启动常驻唤醒线程");
        assert!(app.window_open.load(Ordering::Relaxed));
        // 再次进入 update 不会重复启动线程。
        cpui::doctest::update(|control| app.update(control));
        assert!(app.ticker_started);
    }

    #[test]
    fn resident_update_triggers_scheduled_auto_checkin() {
        let mut app = app_with_demo(0);
        app.auto.on_start = false;
        set_global_time(&mut app, 0, 0);
        // 常驻期间由后台唤醒进入 update：无界面帧也应检查到点并触发自动打卡。
        cpui::doctest::update(|control| app.update(control));
        assert!(app.running.is_some(), "到点应自动触发");
        wait_until_idle(&mut app);
        let (summary, _) = app.summary.clone().unwrap();
        assert!(summary.starts_with("自动打卡："), "summary: {summary}");
    }

    #[test]
    fn background_job_finishes_without_window_frames() {
        // 主窗口关闭后界面不再重绘，后台任务进度与汇总仅靠 update 中的 drain_events 推进。
        let mut app = app_with_demo(0);
        app.start_job(
            Waker::new(|| {}),
            RunRequest {
                force: false,
                app: Some("trae_cn".into()),
                apps: None,
                allow_relaunch: false,
            },
            vec!["trae_cn".into()],
            "TRAE CN".into(),
        );
        wait_until_idle(&mut app);
        let trae = app.apps.iter().find(|a| a.key == "trae_cn").unwrap();
        assert_eq!(trae.today.as_ref().unwrap().status, "claimed");
        assert!(app.summary.is_some());
    }

    #[test]
    fn manual_selection_and_reset_update_app_state() {
        let mut app = app_with_demo(0);
        let dir = std::env::temp_dir().join(format!(
            "agent-checkin-ui-pick-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let make_app = |name: &str, bundle_id: &str, exe: &str| {
            let bundle = dir.join(format!("{name}.app"));
            std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
            std::fs::write(
                bundle.join("Contents/Info.plist"),
                format!(
                    "<plist><dict><key>CFBundleIdentifier</key><string>{bundle_id}</string><key>CFBundleExecutable</key><string>{exe}</string></dict></plist>"
                ),
            )
            .unwrap();
            let exe_path = bundle.join("Contents/MacOS").join(exe);
            std::fs::write(&exe_path, b"#!/bin/sh\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755)).unwrap();
            bundle
        };
        let bundle = make_app("Picked", "com.qoder.app", "Qoder");
        let wrong = make_app("Wrong", "com.tencent.workbuddy.mac", "Electron");

        let before = app.apps.iter().find(|a| a.key == "qoder_intl").unwrap();
        assert!(!before.installed);
        assert_eq!(before.source, AppSource::Default);

        // 选错应用（Bundle ID 不匹配）被拒绝，状态保持不变。
        app.apply_set_path("qoder_intl", &wrong);
        let err = app.error.clone().unwrap();
        assert!(err.contains("不匹配"), "err: {err}");
        let unchanged = app.apps.iter().find(|a| a.key == "qoder_intl").unwrap();
        assert!(!unchanged.installed);
        assert_eq!(unchanged.source, AppSource::Default);
        app.error = None;

        app.apply_set_path("qoder_intl", &bundle);
        let after = app.apps.iter().find(|a| a.key == "qoder_intl").unwrap();
        assert!(after.installed);
        assert_eq!(after.source, AppSource::Manual);
        assert_eq!(after.app_path, bundle.to_string_lossy());
        assert!(app.error.is_none());

        // 无效路径给出错误提示且不改变现有状态。
        app.apply_set_path("qoder_intl", &dir.join("missing.app"));
        assert!(app.error.is_some());
        app.error = None;

        app.reset_path("qoder_intl");
        let restored = app.apps.iter().find(|a| a.key == "qoder_intl").unwrap();
        assert!(!restored.installed);
        assert_eq!(restored.source, AppSource::Default);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_label_shows_not_due_instead_of_unsigned_when_time_not_reached() {
        let backend = Arc::new(DemoBackend::with_delay_ms(0));
        let mut app = CheckinApp::new(backend, true);
        let now = timeutil::local_minutes();
        if now >= 23 * 60 + 59 {
            return; // 临近午夜无法构造当日更晚的打卡时间
        }
        set_global_time(&mut app, 0, 0);
        let mut app_times = BTreeMap::new();
        app_times.insert("qoder_cn".into(), (23, 59));
        app.apply_settings(true, 0, 0, true, app_times, true, false);

        let qoder = app.apps.iter().find(|a| a.key == "qoder_cn").unwrap();
        let (h, m) = app.auto.time_for("qoder_cn");
        let due = now >= h * 60 + m;
        assert!(!due, "测试需要 qoder_cn 尚未到打卡时间");
        assert_eq!(status_badge_text(qoder, false, false, false, due), "未到时间");
        // 即使上一周期起点之后的成功记录仍算「本周期已完成」（fresh=true），
        // 未到今天的打卡时间也必须显示「未到时间」，不能显示「已签到」。
        assert_eq!(
            status_badge_text(qoder, false, true, true, due),
            "未到时间"
        );
        assert_eq!(
            status_badge_text(qoder, false, true, true, true),
            "已签到"
        );
        let text = detail_text(qoder, &app.scan_dirs, false, false, due, &app.auto);
        assert!(text.contains("未到打卡时间"), "text: {text}");
        assert!(!text.contains("尚未签到"), "text: {text}");
        // not_ready 记录在未到时间时同样显示「未到时间」，到点后显示「未签到」而非「失败」。
        let mut not_ready = qoder.clone();
        not_ready.today = Some(DayRecord {
            ok: false,
            status: "not_ready".into(),
            message: "未到领取时间（10:00 后开放）".into(),
            timestamp: timeutil::local_datetime(),
        });
        assert_eq!(
            status_badge_text(&not_ready, false, true, false, due),
            "未到时间"
        );
        assert_eq!(
            status_badge_text(&not_ready, false, true, false, true),
            "未签到"
        );
        // 离屏渲染验证未到时间时的标签与禁用按钮排版不 panic。
        cpui::doctest::run(app);
    }
}
