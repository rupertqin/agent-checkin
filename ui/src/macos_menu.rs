//! macOS 系统菜单栏（屏幕顶部的应用菜单与右侧状态项）。
//!
//! CPUI 0.4.3 只提供窗口内菜单栏，这里使用随 CPUI 引入的 `objc2` 运行时 API 直接调用 AppKit：
//! - 左侧应用菜单：构造原生 `NSMenu` 并设置为 `NSApplication.mainMenu`；
//! - 右侧状态项（nav bar）：`NSStatusBar.systemStatusBar` 上常驻 `NSStatusItem`，
//!   图标反映今日签到状态，点击弹出快捷菜单；
//! - 菜单项统一指向自定义 Objective-C 对象 `AcMenuTarget` 的 `handleMenu:`，
//!   通过 `tag` 映射为 [`MenuCommand`]；
//! - 命令进入全局队列后经 `cpui::Waker` 唤醒 `App::update`，在主线程中处理；
//! - 运行状态 / 勾选项变化时由界面调用 [`install`] 重建菜单并刷新状态项。

use std::ffi::CString;
use std::sync::{Mutex, OnceLock};

use cpui::Waker;
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{class, msg_send, sel, Encode, Encoding};

/// `NSSize` / `CGSize` 的 C 结构体表示（自行实现编码，避免额外引入 objc2-foundation 依赖）。
#[repr(C)]
#[derive(Clone, Copy)]
struct NSSize {
    width: f64,
    height: f64,
}

// SAFETY: 与 CoreGraphics 的 CGSize 布局与类型编码（"{CGSize=dd}"）一致。
unsafe impl Encode for NSSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

/// 系统菜单项对应的应用命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuCommand {
    OpenSettings,
    OpenAbout,
    Quit,
    CheckinAll,
    Refresh,
    Rescan,
    ToggleForce,
    ToggleAuto,
    /// 从状态项菜单打开 / 前置主窗口。
    ShowMain,
    /// 重新打卡当前周期漏打卡（未完成）的应用。
    RetryMissed,
}

impl MenuCommand {
    fn tag(self) -> isize {
        match self {
            MenuCommand::OpenAbout => 1,
            MenuCommand::OpenSettings => 2,
            MenuCommand::Quit => 3,
            MenuCommand::CheckinAll => 4,
            MenuCommand::Refresh => 5,
            MenuCommand::Rescan => 6,
            MenuCommand::ToggleForce => 7,
            MenuCommand::ToggleAuto => 8,
            MenuCommand::ShowMain => 9,
            MenuCommand::RetryMissed => 10,
        }
    }

    fn from_tag(tag: isize) -> Option<Self> {
        Some(match tag {
            1 => MenuCommand::OpenAbout,
            2 => MenuCommand::OpenSettings,
            3 => MenuCommand::Quit,
            4 => MenuCommand::CheckinAll,
            5 => MenuCommand::Refresh,
            6 => MenuCommand::Rescan,
            7 => MenuCommand::ToggleForce,
            8 => MenuCommand::ToggleAuto,
            9 => MenuCommand::ShowMain,
            10 => MenuCommand::RetryMissed,
            _ => return None,
        })
    }
}

/// 构建系统菜单与状态项时需要的界面状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuState {
    /// 签到任务进行中：禁用会中断任务的菜单项与退出。
    pub running: bool,
    /// 「忽略今日缓存」是否勾选。
    pub force: bool,
    /// 「每日自动打卡」是否勾选。
    pub auto_enabled: bool,
    pub auto_hour: u32,
    pub auto_minute: u32,
    /// 当前打卡周期内已签到成功的已安装应用数。
    pub done: usize,
    /// 已安装应用数。
    pub installed: usize,
    /// 已到签到时间但尚未成功签到的已安装应用数（漏打卡）。
    pub missed: usize,
}

/// 状态项图标（与 App 图标同构的圆环 + 对勾 + 四角星；由 `assets/statusbar/*.svg` 矢量源导出，
/// 以 36px PNG 内嵌进二进制，运行时按 18×18 pt 模板图显示）。
const STATUS_ICON_IDLE: &[u8] = include_bytes!("../../assets/statusbar/status-idle-36.png");
const STATUS_ICON_DONE: &[u8] = include_bytes!("../../assets/statusbar/status-done-36.png");
const STATUS_ICON_RUNNING: &[u8] = include_bytes!("../../assets/statusbar/status-running-36.png");

/// 状态项图标的三种形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusIcon {
    /// 进行中：虚线圆环 + 中心圆点。
    Running,
    /// 今日全部完成：实心圆挖空对勾。
    Done,
    /// 待签到 / 仍有未完成项：圆环 + 对勾。
    Idle,
}

/// 状态项图标（SF Symbol 名称）：运行中 / 今日全部完成 / 仍有未完成项。
fn status_icon_name(state: &MenuState) -> &'static str {
    if state.running {
        "arrow.triangle.2.circlepath"
    } else if state.installed > 0 && state.done >= state.installed {
        "checkmark.circle.fill"
    } else {
        "checkmark.circle"
    }
}

/// 根据状态选择图标形态。
fn status_icon_kind(state: &MenuState) -> StatusIcon {
    if state.running {
        StatusIcon::Running
    } else if state.installed > 0 && state.done >= state.installed {
        StatusIcon::Done
    } else {
        StatusIcon::Idle
    }
}

/// 状态项图标的内嵌 PNG 数据（36px，Retina 清晰）。
fn status_icon_png(state: &MenuState) -> &'static [u8] {
    match status_icon_kind(state) {
        StatusIcon::Running => STATUS_ICON_RUNNING,
        StatusIcon::Done => STATUS_ICON_DONE,
        StatusIcon::Idle => STATUS_ICON_IDLE,
    }
}

/// 状态项菜单顶部的状态文案。
fn status_text(state: &MenuState) -> String {
    if state.running {
        "正在签到…".into()
    } else if state.installed == 0 {
        "未找到已安装应用".into()
    } else if state.done >= state.installed {
        format!("本周期已完成签到（{}/{}）", state.done, state.installed)
    } else if state.missed > 0 {
        format!(
            "本周期已签到 {}/{}（漏打卡 {}）",
            state.done, state.installed, state.missed
        )
    } else {
        format!("本周期已签到 {}/{}", state.done, state.installed)
    }
}

static COMMANDS: Mutex<Vec<MenuCommand>> = Mutex::new(Vec::new());
static WAKER: Mutex<Option<Waker>> = Mutex::new(None);

/// 记录唤醒器（首次调用生效），供菜单回调唤醒 `App::update`。
pub fn set_waker(waker: Waker) {
    let mut slot = WAKER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        *slot = Some(waker);
    }
}

/// 取出并清空菜单回调排队的命令。
pub fn take_commands() -> Vec<MenuCommand> {
    let mut queue = COMMANDS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::take(&mut *queue)
}

/// 菜单项点击回调：`- (void)handleMenu:(id)sender`。
extern "C-unwind" fn handle_menu(_this: *mut AnyObject, _cmd: Sel, sender: *mut AnyObject) {
    if sender.is_null() {
        return;
    }
    // SAFETY: `sender` 是 NSMenuItem，`tag` 返回 NSInteger。
    let tag: isize = unsafe { msg_send![sender, tag] };
    let Some(command) = MenuCommand::from_tag(tag) else {
        return;
    };
    COMMANDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(command);
    if let Some(waker) = WAKER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        waker.wake();
    }
}

/// 自定义目标类（只注册一次）。
fn target_class() -> Option<&'static AnyClass> {
    static CLASS: OnceLock<Option<&'static AnyClass>> = OnceLock::new();
    *CLASS.get_or_init(|| {
        let mut class = ClassBuilder::new(c"AcMenuTarget", class!(NSObject))?;
        // SAFETY: 签名与 `- (void)handleMenu:(id)sender` 一致。
        unsafe {
            class.add_method(
                sel!(handleMenu:),
                handle_menu as extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject),
            );
        }
        Some(class.register())
    })
}

/// 菜单项 target 对象：AppKit 对 target 是弱引用，必须常驻，故故意不释放。
fn target_object() -> *mut AnyObject {
    static TARGET: OnceLock<usize> = OnceLock::new();
    let addr = *TARGET.get_or_init(|| {
        let Some(cls) = target_class() else {
            return 0;
        };
        // SAFETY: NSObject 的 `new`，在持有锁的首次初始化中于主线程调用。
        let object: *mut AnyObject = unsafe { msg_send![cls, new] };
        object as usize
    });
    addr as *mut AnyObject
}

/// `NSEventModifierFlagCommand`。
const CMD_MASK: usize = 1 << 20;
/// `NSEventModifierFlagShift`。
const SHIFT_MASK: usize = 1 << 17;
/// `NSEventModifierFlagOption`。
const OPT_MASK: usize = 1 << 19;

fn ns_string(text: &str) -> *mut AnyObject {
    let c = CString::new(text).unwrap_or_default();
    // SAFETY: `stringWithUTF8String:` 返回自动释放的 NSString，调用方位于主线程事件循环中。
    unsafe { msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()] }
}

struct ItemSpec<'a> {
    title: &'a str,
    /// 快捷键字符（如 `"q"`、`","`、`"\r"`）；`None` 表示无快捷键。
    key: Option<&'a str>,
    /// 额外修饰键（始终包含 Command）。
    extra_modifiers: usize,
    command: MenuCommand,
    enabled: bool,
    /// 是否为带勾选状态的开关项。
    toggle: bool,
    checked: bool,
}

/// 创建带子菜单的顶级菜单项，返回子菜单指针（由菜单项持有）。
unsafe fn add_submenu(main_menu: *mut AnyObject, title: &str) -> *mut AnyObject {
    unsafe {
        let item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let item: *mut AnyObject = msg_send![
            item,
            initWithTitle: ns_string(title),
            action: None::<Sel>,
            keyEquivalent: ns_string("")
        ];
        let submenu: *mut AnyObject = msg_send![class!(NSMenu), alloc];
        let submenu: *mut AnyObject = msg_send![submenu, initWithTitle: ns_string(title)];
        let _: () = msg_send![item, setSubmenu: submenu];
        let _: () = msg_send![main_menu, addItem: item];
        // 菜单与菜单项分别持有子菜单和菜单项，平衡 alloc/init 的引用计数。
        let _: () = msg_send![submenu, release];
        let _: () = msg_send![item, release];
        submenu
    }
}

/// 添加分隔线。
unsafe fn add_separator(menu: *mut AnyObject) {
    unsafe {
        let item: *mut AnyObject = msg_send![class!(NSMenuItem), separatorItem];
        let _: () = msg_send![menu, addItem: item];
    }
}

/// 添加映射到 [`MenuCommand`] 的菜单项。
unsafe fn add_item(menu: *mut AnyObject, spec: ItemSpec<'_>) {
    unsafe {
        let item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let item: *mut AnyObject = msg_send![
            item,
            initWithTitle: ns_string(spec.title),
            action: Some(sel!(handleMenu:)),
            keyEquivalent: ns_string(spec.key.unwrap_or(""))
        ];
        let _: () = msg_send![item, setTarget: target_object()];
        let _: () = msg_send![item, setTag: spec.command.tag()];
        let _: () = msg_send![item, setEnabled: Bool::new(spec.enabled)];
        if spec.toggle {
            let state: isize = if spec.checked { 1 } else { 0 };
            let _: () = msg_send![item, setState: state];
        }
        if spec.key.is_some() {
            let mask = spec.extra_modifiers | CMD_MASK;
            let _: () = msg_send![item, setKeyEquivalentModifierMask: mask];
        }
        let _: () = msg_send![menu, addItem: item];
        let _: () = msg_send![item, release];
    }
}

/// 添加交给系统响应者链处理的菜单项（target 为 nil），如隐藏、最小化。
unsafe fn add_system_item(
    menu: *mut AnyObject,
    title: &str,
    action: Sel,
    key: Option<&str>,
    extra_modifiers: usize,
) {
    unsafe {
        let item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let item: *mut AnyObject = msg_send![
            item,
            initWithTitle: ns_string(title),
            action: Some(action),
            keyEquivalent: ns_string(key.unwrap_or(""))
        ];
        if key.is_some() {
            let _: () = msg_send![
                item,
                setKeyEquivalentModifierMask: extra_modifiers | CMD_MASK
            ];
        }
        let _: () = msg_send![menu, addItem: item];
        let _: () = msg_send![item, release];
    }
}

/// 按当前状态构建完整菜单，返回 `NSMenu`（+1 引用，调用方负责释放或交给系统持有）。
unsafe fn build_menu(state: &MenuState) -> *mut AnyObject {
    unsafe {
        let main_menu: *mut AnyObject = msg_send![class!(NSMenu), alloc];
        let main_menu: *mut AnyObject =
            msg_send![main_menu, initWithTitle: ns_string("")];

        // 应用菜单（第一项由系统显示为应用名）。
        let app_menu = add_submenu(main_menu, "agent-checkin");
        add_item(
            app_menu,
            ItemSpec {
                title: "关于 agent-checkin",
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::OpenAbout,
                enabled: true,
                toggle: false,
                checked: false,
            },
        );
        add_separator(app_menu);
        add_item(
            app_menu,
            ItemSpec {
                title: "设置…",
                key: Some(","),
                extra_modifiers: 0,
                command: MenuCommand::OpenSettings,
                enabled: true,
                toggle: false,
                checked: false,
            },
        );
        add_separator(app_menu);
        add_system_item(app_menu, "隐藏 agent-checkin", sel!(hide:), Some("h"), 0);
        add_system_item(
            app_menu,
            "隐藏其他",
            sel!(hideOtherApplications:),
            Some("h"),
            OPT_MASK,
        );
        add_system_item(
            app_menu,
            "显示全部",
            sel!(unhideAllApplications:),
            None,
            0,
        );
        add_separator(app_menu);
        add_item(
            app_menu,
            ItemSpec {
                title: "退出 agent-checkin",
                key: Some("q"),
                extra_modifiers: 0,
                command: MenuCommand::Quit,
                enabled: !state.running,
                toggle: false,
                checked: false,
            },
        );

        // 签到菜单。
        let checkin = add_submenu(main_menu, "签到");
        add_item(
            checkin,
            ItemSpec {
                title: "全部签到",
                key: Some("\r"),
                extra_modifiers: 0,
                command: MenuCommand::CheckinAll,
                enabled: !state.running,
                toggle: false,
                checked: false,
            },
        );
        let missed_title = format!("重新打卡漏签应用（{}）", state.missed);
        add_item(
            checkin,
            ItemSpec {
                title: &missed_title,
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::RetryMissed,
                enabled: !state.running && state.missed > 0,
                toggle: false,
                checked: false,
            },
        );
        add_item(
            checkin,
            ItemSpec {
                title: "刷新状态",
                key: Some("r"),
                extra_modifiers: 0,
                command: MenuCommand::Refresh,
                enabled: !state.running,
                toggle: false,
                checked: false,
            },
        );
        add_item(
            checkin,
            ItemSpec {
                title: "重新扫描应用目录",
                key: Some("r"),
                extra_modifiers: SHIFT_MASK,
                command: MenuCommand::Rescan,
                enabled: !state.running,
                toggle: false,
                checked: false,
            },
        );
        add_separator(checkin);
        add_item(
            checkin,
            ItemSpec {
                title: "忽略今日缓存（强制重新签到）",
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::ToggleForce,
                enabled: true,
                toggle: true,
                checked: state.force,
            },
        );
        let auto_title = format!(
            "每日自动打卡（默认 {:02}:{:02}）",
            state.auto_hour, state.auto_minute
        );
        add_item(
            checkin,
            ItemSpec {
                title: &auto_title,
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::ToggleAuto,
                enabled: true,
                toggle: true,
                checked: state.auto_enabled,
            },
        );

        // 窗口菜单。
        let window = add_submenu(main_menu, "窗口");
        add_system_item(window, "关闭窗口", sel!(performClose:), Some("w"), 0);
        add_system_item(
            window,
            "最小化",
            sel!(performMiniaturize:),
            Some("m"),
            0,
        );
        add_system_item(window, "前置全部窗口", sel!(arrangeInFront:), None, 0);

        main_menu
    }
}

/// 添加一条不可点击的说明行（状态项菜单顶部的今日状态）。
unsafe fn add_status_label(menu: *mut AnyObject, title: &str) {
    unsafe {
        let item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let item: *mut AnyObject = msg_send![
            item,
            initWithTitle: ns_string(title),
            action: None::<Sel>,
            keyEquivalent: ns_string("")
        ];
        let _: () = msg_send![item, setEnabled: Bool::new(false)];
        let _: () = msg_send![menu, addItem: item];
        let _: () = msg_send![item, release];
    }
}

/// 构建状态项（系统菜单栏右侧）的下拉菜单：状态行 + 打开面板 / 全部签到 / 设置 / 自动打卡 / 退出。
unsafe fn build_status_menu(state: &MenuState) -> *mut AnyObject {
    unsafe {
        let menu: *mut AnyObject = msg_send![class!(NSMenu), alloc];
        let menu: *mut AnyObject = msg_send![menu, initWithTitle: ns_string("")];

        let status = status_text(state);
        add_status_label(menu, &status);
        add_separator(menu);
        add_item(
            menu,
            ItemSpec {
                title: "打开签到面板",
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::ShowMain,
                enabled: true,
                toggle: false,
                checked: false,
            },
        );
        add_item(
            menu,
            ItemSpec {
                title: "全部签到",
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::CheckinAll,
                enabled: !state.running,
                toggle: false,
                checked: false,
            },
        );
        let missed_title = format!("重新打卡漏签应用（{}）", state.missed);
        add_item(
            menu,
            ItemSpec {
                title: &missed_title,
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::RetryMissed,
                enabled: !state.running && state.missed > 0,
                toggle: false,
                checked: false,
            },
        );
        add_item(
            menu,
            ItemSpec {
                title: "设置…",
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::OpenSettings,
                enabled: true,
                toggle: false,
                checked: false,
            },
        );
        let auto_title = format!(
            "每日自动打卡（默认 {:02}:{:02}）",
            state.auto_hour, state.auto_minute
        );
        add_item(
            menu,
            ItemSpec {
                title: &auto_title,
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::ToggleAuto,
                enabled: true,
                toggle: true,
                checked: state.auto_enabled,
            },
        );
        add_separator(menu);
        add_item(
            menu,
            ItemSpec {
                title: "退出 agent-checkin",
                key: None,
                extra_modifiers: 0,
                command: MenuCommand::Quit,
                enabled: !state.running,
                toggle: false,
                checked: false,
            },
        );
        menu
    }
}

/// 创建 SF Symbol 模板图标（内嵌 PNG 无法解码时的回退）；不可用时返回空指针，由调用方回退到文字标题。
unsafe fn status_image(name: &str) -> *mut AnyObject {
    unsafe {
        let image: *mut AnyObject = msg_send![
            class!(NSImage),
            imageWithSystemSymbolName: ns_string(name),
            accessibilityDescription: std::ptr::null_mut::<AnyObject>()
        ];
        if !image.is_null() {
            // 模板图像：随系统菜单栏深浅色自动着色。
            let _: () = msg_send![image, setTemplate: Bool::YES];
        }
        image
    }
}

/// 用内嵌 PNG 创建 18×18 pt 的模板图标（返回 +1 引用，调用方用完后 release）。
/// 失败时返回空指针，由调用方回退到 SF Symbol 或文字。
unsafe fn status_image_from_png(png: &[u8]) -> *mut AnyObject {
    unsafe {
        let data: *mut AnyObject = msg_send![
            class!(NSData),
            dataWithBytes: png.as_ptr().cast::<std::ffi::c_void>(),
            length: png.len()
        ];
        if data.is_null() {
            return std::ptr::null_mut();
        }
        let image: *mut AnyObject = msg_send![class!(NSImage), alloc];
        let image: *mut AnyObject = msg_send![image, initWithData: data];
        if image.is_null() {
            return std::ptr::null_mut();
        }
        // 模板图像：系统按菜单栏深浅色自动着色。
        let _: () = msg_send![image, setTemplate: Bool::YES];
        // 36px 位图按 18×18 pt 显示（菜单栏状态项标准尺寸，Retina 清晰）。
        let size = NSSize {
            width: 18.0,
            height: 18.0,
        };
        let _: () = msg_send![image, setSize: size];
        image
    }
}

/// 常驻状态项对象（只创建一次；NSStatusBar 持有，另 retain 一次防止被释放）。
fn status_item() -> *mut AnyObject {
    static ITEM: OnceLock<usize> = OnceLock::new();
    let addr = *ITEM.get_or_init(|| {
        // SAFETY: 仅在主线程（install 已校验）首次调用时创建。
        unsafe {
            let bar: *mut AnyObject = msg_send![class!(NSStatusBar), systemStatusBar];
            if bar.is_null() {
                return 0;
            }
            // NSVariableStatusItemLength = -1.0
            let item: *mut AnyObject = msg_send![bar, statusItemWithLength: -1.0f64];
            if item.is_null() {
                return 0;
            }
            // `-retain` 的返回类型是 id（'@'），必须按真实签名声明返回类型，
            // 否则 debug 构建的 objc2 签名校验会 panic。
            let _: *mut AnyObject = msg_send![item, retain];
            item as usize
        }
    });
    addr as *mut AnyObject
}

/// 刷新系统菜单栏右侧状态项：图标、提示文案与下拉菜单。
unsafe fn update_status_item(state: &MenuState) {
    unsafe {
        let item = status_item();
        if item.is_null() {
            return;
        }
        let button: *mut AnyObject = msg_send![item, button];
        if !button.is_null() {
            // 优先使用与 App 图标同构的内嵌矢量状态图标；失败时回退到 SF Symbol / 文字。
            let image = status_image_from_png(status_icon_png(state));
            if !image.is_null() {
                let _: () = msg_send![button, setImage: image];
                // NSImageOnly = 1
                let _: () = msg_send![button, setImagePosition: 1isize];
                let _: () = msg_send![image, release];
            } else {
                let symbol = status_image(status_icon_name(state));
                if !symbol.is_null() {
                    let _: () = msg_send![button, setImage: symbol];
                    let _: () = msg_send![button, setImagePosition: 1isize];
                } else {
                    // 旧系统无 SF Symbols 时回退到文字。
                    let title = if state.running {
                        "…"
                    } else if state.installed > 0 && state.done >= state.installed {
                        "✓"
                    } else {
                        "签到"
                    };
                    let _: () = msg_send![button, setTitle: ns_string(title)];
                }
            }
            let tooltip = format!("agent-checkin · {}", status_text(state));
            let _: () = msg_send![button, setToolTip: ns_string(&tooltip)];
        }
        let menu = build_status_menu(state);
        let _: () = msg_send![item, setMenu: menu];
        let _: () = msg_send![menu, release];
    }
}

extern "C" {
    /// libSystem：当前线程是否为主线程（1 为主线程）。
    fn pthread_main_np() -> i32;
}

/// 重建系统菜单栏：左侧应用菜单 + 右侧状态项（需在主线程调用）。
pub fn install(state: &MenuState) {
    // SAFETY: AppKit 的 NSApplication/NSMenu/NSStatusBar 只能在主线程操作；
    // 单元测试的离屏渲染可能运行在测试线程，此时跳过。
    if unsafe { pthread_main_np() } == 0 {
        return;
    }
    // SAFETY: 在 CPUI 主线程（App::ui / App::update）调用，NSApplication 已就绪。
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if !app.is_null() {
            let main_menu = build_menu(state);
            let _: () = msg_send![app, setMainMenu: main_menu];
            let _: () = msg_send![main_menu, release];
        }
        update_status_item(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    fn ns_to_string(ptr: *mut AnyObject) -> String {
        if ptr.is_null() {
            return String::new();
        }
        unsafe {
            let utf8: *const std::os::raw::c_char = msg_send![ptr, UTF8String];
            if utf8.is_null() {
                String::new()
            } else {
                CStr::from_ptr(utf8).to_string_lossy().into_owned()
            }
        }
    }

    fn menu_items(menu: *mut AnyObject) -> Vec<*mut AnyObject> {
        unsafe {
            let count: isize = msg_send![menu, numberOfItems];
            (0..count)
                .map(|i| {
                    let item: *mut AnyObject = msg_send![menu, itemAtIndex: i];
                    item
                })
                .collect()
        }
    }

    #[test]
    fn command_tags_roundtrip() {
        for command in [
            MenuCommand::OpenSettings,
            MenuCommand::OpenAbout,
            MenuCommand::Quit,
            MenuCommand::CheckinAll,
            MenuCommand::Refresh,
            MenuCommand::Rescan,
            MenuCommand::ToggleForce,
            MenuCommand::ToggleAuto,
            MenuCommand::ShowMain,
            MenuCommand::RetryMissed,
        ] {
            assert_eq!(MenuCommand::from_tag(command.tag()), Some(command));
        }
        assert_eq!(MenuCommand::from_tag(0), None);
        assert_eq!(MenuCommand::from_tag(99), None);
    }

    #[test]
    fn status_icon_and_text_reflect_progress() {
        let base = MenuState {
            running: false,
            force: false,
            auto_enabled: true,
            auto_hour: 0,
            auto_minute: 5,
            done: 0,
            installed: 0,
            missed: 0,
        };
        assert_eq!(status_icon_name(&base), "checkmark.circle");
        assert_eq!(status_icon_kind(&base), StatusIcon::Idle);
        assert_eq!(status_text(&base), "未找到已安装应用");

        let partial = MenuState {
            installed: 4,
            done: 2,
            ..base
        };
        assert_eq!(status_icon_name(&partial), "checkmark.circle");
        assert_eq!(status_icon_kind(&partial), StatusIcon::Idle);
        assert_eq!(status_text(&partial), "本周期已签到 2/4");
        let missed = MenuState {
            installed: 4,
            done: 2,
            missed: 2,
            ..base
        };
        assert_eq!(status_text(&missed), "本周期已签到 2/4（漏打卡 2）");

        let done = MenuState {
            installed: 4,
            done: 4,
            ..base
        };
        assert_eq!(status_icon_name(&done), "checkmark.circle.fill");
        assert_eq!(status_icon_kind(&done), StatusIcon::Done);
        assert_eq!(status_text(&done), "本周期已完成签到（4/4）");

        let busy = MenuState {
            running: true,
            installed: 4,
            done: 4,
            ..base
        };
        assert_eq!(status_icon_name(&busy), "arrow.triangle.2.circlepath");
        assert_eq!(status_icon_kind(&busy), StatusIcon::Running);
        assert_eq!(status_text(&busy), "正在签到…");

        // 三种形态各自对应内嵌的矢量导出的 PNG（PNG 魔数 + 非空）。
        for (state, kind) in [
            (base, StatusIcon::Idle),
            (done, StatusIcon::Done),
            (busy, StatusIcon::Running),
        ] {
            let png = status_icon_png(&state);
            assert_eq!(status_icon_kind(&state), kind);
            assert!(png.len() > 100, "PNG 数据过短");
            assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "应为 PNG 数据");
        }
        assert_ne!(status_icon_png(&base), status_icon_png(&done));
        assert_ne!(status_icon_png(&done), status_icon_png(&busy));
    }

    #[test]
    fn builds_status_menu_with_state() {
        let state = MenuState {
            running: false,
            force: false,
            auto_enabled: true,
            auto_hour: 8,
            auto_minute: 30,
            done: 2,
            installed: 4,
            missed: 2,
        };
        // SAFETY: 仅构造并读取 NSMenu 结构，不设置到 NSStatusBar。
        unsafe {
            let menu = build_status_menu(&state);
            assert!(!menu.is_null());
            let items = menu_items(menu);
            // 状态行 / 分隔线 / 打开签到面板 / 全部签到 / 重新打卡漏签应用 / 设置… / 每日自动打卡 / 分隔线 / 退出
            assert_eq!(items.len(), 9);
            let status_title = ns_to_string(msg_send![items[0], title]);
            assert_eq!(status_title, "本周期已签到 2/4（漏打卡 2）");
            let status_enabled: Bool = msg_send![items[0], isEnabled];
            assert!(!status_enabled.as_bool(), "状态行不可点击");
            let open_title = ns_to_string(msg_send![items[2], title]);
            assert_eq!(open_title, "打开签到面板");
            let missed_title = ns_to_string(msg_send![items[4], title]);
            assert_eq!(missed_title, "重新打卡漏签应用（2）");
            let missed_enabled: Bool = msg_send![items[4], isEnabled];
            assert!(missed_enabled.as_bool(), "有漏签应用时「重新打卡漏签应用」应可用");
            let auto_title = ns_to_string(msg_send![items[6], title]);
            assert!(auto_title.contains("08:30"), "title: {auto_title}");
            let auto_state: isize = msg_send![items[6], state];
            assert_eq!(auto_state, 1);
            let _: () = msg_send![menu, release];

            // 运行中：全部签到与退出禁用，状态行显示进行中。
            let busy = MenuState {
                running: true,
                ..state
            };
            let menu = build_status_menu(&busy);
            let items = menu_items(menu);
            assert_eq!(ns_to_string(msg_send![items[0], title]), "正在签到…");
            let all_enabled: Bool = msg_send![items[3], isEnabled];
            assert!(!all_enabled.as_bool(), "运行中应禁用全部签到");
            let missed_enabled: Bool = msg_send![items[4], isEnabled];
            assert!(!missed_enabled.as_bool(), "运行中应禁用重新打卡漏签应用");
            let quit_enabled: Bool = msg_send![items[8], isEnabled];
            assert!(!quit_enabled.as_bool(), "运行中应禁用退出");
            let _: () = msg_send![menu, release];
        }
    }

    #[test]
    fn builds_native_menu_hierarchy_with_states() {
        let state = MenuState {
            running: false,
            force: true,
            auto_enabled: false,
            auto_hour: 8,
            auto_minute: 30,
            done: 1,
            installed: 5,
            missed: 0,
        };
        // SAFETY: 仅在本进程内构造并读取 NSMenu 结构，不设置到 NSApplication。
        unsafe {
            let menu = build_menu(&state);
            assert!(!menu.is_null());
            let top = menu_items(menu);
            let titles: Vec<String> = top
                .iter()
                .map(|&item| {
                    let submenu: *mut AnyObject = msg_send![item, submenu];
                    let title: *mut AnyObject = msg_send![submenu, title];
                    ns_to_string(title)
                })
                .collect();
            assert_eq!(titles, vec!["agent-checkin", "签到", "窗口"]);

            let checkin: *mut AnyObject = msg_send![top[1], submenu];
            let items = menu_items(checkin);
            // 全部签到 / 重新打卡漏签应用 / 刷新状态 / 重新扫描 / 分隔线 / 忽略今日缓存 / 每日自动打卡
            assert_eq!(items.len(), 7);
            let enabled: Bool = msg_send![items[0], isEnabled];
            assert!(enabled.as_bool(), "空闲时「全部签到」应可用");
            let missed_enabled: Bool = msg_send![items[1], isEnabled];
            assert!(!missed_enabled.as_bool(), "无漏签应用时「重新打卡漏签应用」应禁用");
            let toggle: isize = msg_send![items[5], state];
            assert_eq!(toggle, 1, "force=true 时「忽略今日缓存」应勾选");
            let auto_item: isize = msg_send![items[6], state];
            assert_eq!(auto_item, 0, "auto_enabled=false 时「每日自动打卡」不勾选");
            let auto_title = ns_to_string(msg_send![items[6], title]);
            assert!(auto_title.contains("08:30"), "title: {auto_title}");

            let _: () = msg_send![menu, release];

            // 运行中：全部签到 / 退出被禁用，勾选项反映新状态。
            let busy = MenuState {
                running: true,
                force: false,
                auto_enabled: true,
                auto_hour: 0,
                auto_minute: 5,
                done: 0,
                installed: 5,
                missed: 0,
            };
            let menu = build_menu(&busy);
            let top = menu_items(menu);
            let app_menu: *mut AnyObject = msg_send![top[0], submenu];
            let app_items = menu_items(app_menu);
            let quit = *app_items.last().unwrap();
            let quit_enabled: Bool = msg_send![quit, isEnabled];
            assert!(!quit_enabled.as_bool(), "运行中应禁用退出");
            let checkin: *mut AnyObject = msg_send![top[1], submenu];
            let items = menu_items(checkin);
            let all_enabled: Bool = msg_send![items[0], isEnabled];
            assert!(!all_enabled.as_bool(), "运行中应禁用全部签到");
            let toggle: isize = msg_send![items[5], state];
            assert_eq!(toggle, 0);
            let auto_item: isize = msg_send![items[6], state];
            assert_eq!(auto_item, 1);
            let _: () = msg_send![menu, release];
        }
    }
}
