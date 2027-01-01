# agent-checkin-ui

`agent-checkin` 的独立桌面操作界面子项目，基于 [CPUI](https://github.com/DEEIX-AI/cpui) 0.4.3（CPU 渲染、无 GPU 依赖的 Rust 原生 UI 框架）。

## 界面截图

| 主窗口（演示数据） | 设置面板 |
| :---: | :---: |
| <img src="../docs/screenshots/main-window.png" width="480" alt="agent-checkin 主窗口"> | <img src="../docs/screenshots/settings-window.png" width="270" alt="agent-checkin 设置面板"> |

系统菜单栏：左侧原生应用菜单 + 右侧常驻状态项（nav bar，图中为待签到状态的自定义状态栏 logo）：

![系统菜单栏](../docs/screenshots/menubar.png)

## 图标与 Logo

- 应用图标矢量源：`../assets/logo.svg` → 打包图标 `../assets/AppIcon.icns`（`package_app.sh` 写入 `.app/Contents/Resources/AppIcon.icns` 与 `CFBundleIconFile`）。
- 状态栏图标（status bar logo）矢量源：`../assets/statusbar/status-{idle,done,running}.svg`，导出 `status-*-18.png` / `status-*-36.png` 后由 `macos_menu.rs` 以 `include_bytes!` 内嵌，按 18×18 pt 模板图显示；浅色 / 深色菜单栏效果见 `../assets/statusbar/preview.png`。
- 重新导出全部位图：`../assets/build_icons.sh`（需要 `rsvg-convert` 与 macOS 自带的 `iconutil`）。设计说明见主 README「Logo 与图标」。

## 目录结构

```
ui/
  Cargo.toml        独立 Cargo 包（[workspace] 独立，自带 Cargo.lock 与 target）
                    依赖：agent-checkin = { path = ".." }、cpui = "0.4.3"
  Cargo.lock
  package_app.sh    打包 macOS .app（dist/agent-checkin-ui.app，ad-hoc 签名，可访达双击）
  README.md
  src/
    main.rs         命令行参数解析、真实/演示后端选择、cpui::run 启动窗口
    backend.rs      Backend trait；CoreBackend 委托主项目 Service 门面；
                    DemoBackend 提供内存模拟数据（--demo 与测试）
    app.rs          CheckinApp：界面状态机、后台签到线程（mpsc + Waker）、CPUI 视图
                    （主窗口 / 设置面板 / 关于窗口）
    macos_menu.rs   macOS 系统菜单栏：objc2 构造左侧 NSMenu 并设置 NSApplication.mainMenu，
                    以及右侧 NSStatusItem 状态项（nav bar）；回调按 tag 映射为 MenuCommand，
                    经队列 + Waker 唤醒 App::update；内嵌 assets/statusbar/*.png 作为状态项图标
```

> 图标资源位于仓库根 `../assets/`，界面截图位于 `../docs/screenshots/`，均以相对路径在 README 中引用。

## 交互边界与依赖关系

```
┌────────────────────────────── ui（独立二进制 agent-checkin-ui）─────────────────────────────┐
│  main.rs ──▶ CheckinApp(app.rs) ──▶ Backend(backend.rs)                                    │
│                  │  界面状态 / 后台任务         │ CoreBackend                │ DemoBackend  │
└──────────────────┼─────────────────────────────┼────────────────────────────┼──────────────┘
                   │ mpsc + Waker 回传进度/结果   ▼                            ▼
                   │                    agent-checkin 库（service 门面）     内存模拟数据
                   │                    Service::open / apps / run           （不写状态、不启动客户端）
                   │                             │
                   │                             ▼
                   │                    orchestrator → strategy → cdp / sys / state
                   │                    （主项目内部模块，UI 不直接引用）
                   └─ 仅使用 service::{AppInfo, RunRequest}、model/present/state 数据结构
```

- **单向依赖**：`ui → agent-checkin`，主项目不依赖 `ui`，也不参与主二进制的编译；主项目 `cargo test` / `cargo build` 行为不变。
- **唯一入口**：UI 只调用 `agent_checkin::service::Service`（`open` / `apps` / `run` / `set_app_path` / `reset_app_path` / `rescan` / `set_auto_checkin`）以及公开的数据结构与文案渲染；不直接读写 `checkin_history.json` / `app_paths.json` / `ui_settings.json`，不直接调用 `cdp` / `sys`。
- **与 CLI 行为一致**：配置加载优先级、状态目录解析、缓存（按当前打卡周期判定）与 `--force` 语义、并发数、全局超时、RAII 进程清理均复用主流程；`--config` / `--state-dir` / `--max-concurrency` 与 CLI 含义相同。UI 不发送系统通知，结果直接显示在界面中。
- **后台执行**：点击签到后在工作线程中调用 `Service::run`，主项目通过回调在每个应用完成时上报结果，UI 用 `mpsc + Waker` 唤醒界面逐项刷新；界面保持可交互，窗口空闲时不重绘。
- **安全退出**：签到进行中拒绝关闭主窗口（`close_requested` 返回 `false`），确保后台任务结束、主项目的 `LaunchGuard` 完成临时客户端清理；空闲时关闭主窗口只关闭窗口，应用常驻状态栏不退出，任务结束后可正常关闭窗口；仅状态项菜单「退出」或 `⌘Q` 退出进程。进程启动（pid、可执行文件）与事件循环结束会写入状态目录 `checkin.log`，可据此区分「进程重启」与「窗口重开」。
- **扩展应用**：新增客户端只需在主项目 `registry` 登记，UI 自动从 `Service::apps()` 获取列表与状态，无需改动 UI 代码。
- **系统菜单栏**：CPUI 0.4.3 只提供窗口内菜单栏，没有原生 macOS 菜单 API。`macos_menu.rs` 复用 CPUI 已引入的 `objc2 0.6`（`ui/Cargo.toml` 仅在 macOS 目标下声明）直接调用 AppKit，左右两侧都在系统菜单栏上：
  - **左侧应用菜单**（`NSApplication.mainMenu`）：构造 `NSMenu` 并设为 `mainMenu`；菜单项 target 为自定义 `AcMenuTarget` 对象，`handleMenu:` 读取 `tag` 转成 `MenuCommand` 入队并调用 `cpui::Waker::wake()`，随后 `App::update` 在主线程执行打开设置/关于窗口、全部签到、刷新、重扫、切换勾选项或退出。菜单状态（运行中禁用、勾选、自动打卡时间）变化时由界面重建菜单；AppKit 调用只在主线程执行。
  - **右侧状态项 / nav bar**（`NSStatusBar.systemStatusBar` 的 `NSStatusItem`，`NSVariableStatusItemLength`）：按钮显示与 App 图标同构的自定义矢量状态图标（`assets/statusbar/status-{idle,done,running}.svg` → 36px PNG 内嵌，按 18×18 pt 模板图显示，随菜单栏深浅色自动着色）：进行中为虚线圆环 + 圆点 + 四角星，本周期全部完成为实心圆挖空对勾，其余为圆环 + 对勾 + 四角星；PNG 无法解码时依次回退到 SF Symbol（`arrow.triangle.2.circlepath` / `checkmark.circle.fill` / `checkmark.circle`）与 `…`/`✓`/`签到` 文本。tooltip 显示 `agent-checkin · 本周期已签到 x/y`（全部完成时为 `本周期已完成签到（x/y）`，有漏签时为 `本周期已签到 x/y（漏打卡 n）`）；点击弹出状态菜单（状态行、打开签到面板、全部签到、重新打卡漏签应用（N）、设置…、每日自动打卡、退出）。状态变化时仅刷新按钮图标与菜单内容，不重复创建状态项。`ShowMain` 命令在主窗口被关闭后重新打开，或把已有主窗口置前。
- **主窗口与状态栏交互（常驻）**：空闲时关闭主窗口不会退出应用，应用继续常驻系统菜单栏右侧状态项：
  - 状态项菜单「打开签到面板」或点击 Dock 图标（CPUI `AppControl::reopened`）重新打开主窗口；主窗口仍在时则前置并刷新状态（`show_main` / `main_window_action`）。
  - 无窗口期间没有界面重绘定时器：`App::update` 负责收取后台任务进度（`drain_events`）并检查每日自动打卡；另有常驻唤醒线程在无窗口时每 30 秒唤醒一次 `update`，到点自动打卡照常触发（有窗口时该线程不唤醒，由界面重绘定时器调度）。
  - 无主窗口时状态项菜单的「全部签到 / 重新打卡漏签应用（N） / 设置… / 每日自动打卡 / 退出」同样可用，进度、漏打卡数量与完成状态实时反映到状态项图标与提示；签到进行中仍拒绝关闭主窗口（任务结束后可关闭，应用保持常驻）。
  - 只有状态项菜单「退出 agent-checkin」或 `⌘Q` 才真正退出应用。

## 启动方式

```bash
# 在项目根目录（cwd 为根目录，默认也能解析主项目 ./logs）
cargo run --manifest-path ui/Cargo.toml -- --state-dir ./logs

# 在 ui 目录独立启动（显式指定主项目状态目录）
cd ui
cargo run -- --state-dir ../logs

# 演示模式：不启动任何客户端、不写真实状态，用于界面开发与演示
cargo run -- --demo

# 发布构建与运行
cargo build --release --manifest-path ui/Cargo.toml
./ui/target/release/agent-checkin-ui --state-dir ./logs
```

参数：

| 参数 | 说明 |
| --- | --- |
| `--config <path>` | JSON 配置文件（同 CLI） |
| `--state-dir <path>` | 状态目录（同 CLI；未指定时按主项目优先级解析） |
| `--max-concurrency <n>` | 并发应用数（覆盖配置） |
| `--demo` | 演示模式：使用内存模拟数据，不启动客户端、不写状态 |
| `--settings` | 启动时直接打开设置面板 |
| `-h, --help` | 显示帮助 |

快捷键（由系统菜单项 `keyEquivalent` 提供，应用处于前台时在任意窗口生效）：

| 快捷键 | 动作 |
| --- | --- |
| `⌘,` | 打开设置面板 |
| `⌘↩` | 全部签到（运行中禁用） |
| `⌘R` | 刷新状态（运行中禁用） |
| `⇧⌘R` | 重新扫描应用目录（运行中禁用） |
| `⌘W` | 关闭当前窗口（主窗口关闭后应用常驻状态栏，不退出） |
| `⌘Q` | 退出（运行中禁用） |
| `⌘H` / `⌥⌘H` | 隐藏应用 / 隐藏其他（系统响应者链） |
| `⌘M` | 最小化窗口（系统响应者链） |

界面功能：

- **macOS 系统菜单栏**（屏幕顶部，`NSApplication.mainMenu`）：
  - 「agent-checkin」：关于 agent-checkin、设置…、隐藏 / 隐藏其他 / 显示全部、退出 agent-checkin
  - 「签到」：全部签到、重新打卡漏签应用（N）、刷新状态、重新扫描应用目录、忽略今日缓存（勾选项）、每日自动打卡（勾选项，显示默认时间）
  - 「窗口」：关闭窗口（`⌘W`，系统响应者链 `performClose:`）、最小化、前置全部窗口
  - 签到进行中禁用全部签到 / 刷新 / 重新扫描 / 退出；勾选项与运行状态随界面状态实时重建。
  - 「关于 agent-checkin」打开独立「关于」窗口，显示版本、应用数量、自动打卡状态与目录信息。
- **系统菜单栏右侧状态项（nav bar）**：常驻在屏幕顶部菜单栏右侧，图标随状态变化（进行中为循环箭头，本周期全部完成为实心勾，未完成/未签为空勾），悬停显示本周期进度（有漏签时显示漏打卡数量）；点击弹出菜单可直接「打开签到面板」（主窗口关闭时可重新打开）、「全部签到」、「重新打卡漏签应用（N）」、「设置…」、切换「每日自动打卡」或「退出 agent-checkin」。
- **设置面板**（独立窗口，工具栏「设置」或 `⌘,` 或 `--settings` 打开）：每日自动打卡开关、默认签到时间（CPUI `time_input`，24 小时制，默认 10:00）、按应用设置打卡时间（每个应用一个「单独」开关 + `time_input`，未开启时跟随默认时间；单独设置的时间同时是该应用的打卡周期日界）、启动补签开关、已打开客户端退出前确认开关（`auto_checkin_relaunch_running`，默认开启，文案为「客户端已打开时：先询问确认，再退出并重启打卡（完成后恢复打开）」）、签到后是否保留调试端口实例开关（`auto_checkin_keep_cdp`，默认关闭）、忽略今日缓存、重新扫描按钮、扫描目录与状态目录展示；修改后自动保存到状态目录 `ui_settings.json`（经 `Service::set_auto_checkin` 原子写入，含 `auto_checkin_app_times`、`auto_checkin_relaunch_running`、`auto_checkin_keep_cdp`），下次启动优先于配置文件中的 `auto_checkin*` 默认值。「完成」或窗口关闭按钮关闭，签到进行中也可关闭设置/关于窗口。
- 展示全部应用（名称、key、安装状态、当前打卡周期内的签到记录与文案、当前路径及来源：手动选择 / 配置文件 / 自动扫描 / 默认路径；并显示该应用生效的自动打卡时间，单独设置时标注「单独」）。未到活动开放领取时间的结果（如 Qoder 10:00 前的 `未到领取时间（10:00 后开放）`，`status: not_ready`）与「今日已签」明确区分，也不计入已完成；未到某应用生效打卡时间时徽标显示「未到时间」（而非「未签到」/「失败」），详情显示「未到打卡时间 HH:MM，到点后自动签到」，单项签到按钮禁用。
- 自动扫描 `/Applications`、`~/Applications`（以及配置 `scan_dirs`）定位被移动或改名的客户端；未找到时提示已扫描目录。
- 每个应用提供「选择应用…」按钮，通过系统文件选择框手动指定 `.app`（持久化到状态目录 `app_paths.json`）；手动选择后显示「自动检测」按钮可恢复自动扫描。选择时会校验应用包完整性（`Info.plist`、可执行文件）与 Bundle ID 是否匹配目标应用，选错应用会在界面提示“所选应用与「XX」不匹配（Bundle ID: …，期望: …）”并拒绝保存。
- 工具栏「重新扫描」在应用移动位置后重新检测；「刷新状态」重新读取签到记录。
- **每日自动打卡与打卡周期（常驻运行）**：每个应用以自己生效的签到时间（单独设置优先，否则为默认时间，默认 `10:00`）作为每日触发时刻与打卡周期日界——已过今天该时刻则周期从今天该时刻开始，未到则仍处于昨天该时刻开始的周期。只有时间戳（`YYYY-MM-DD HH:MM:SS`）不早于周期起点的成功记录才算本周期已完成，周期起点之前的记录不再算数。调度由 `plan_auto_checkin` 纯函数计算：只有到达某应用的签到时间后才会自动打卡（不会提前触发，即使开启启动补签）；到点且当前周期尚未处理（未触发过、或进入新周期）的应用会被合并到一次自动任务中执行；当前周期已成功签到的应用只做标记不触发；同一应用同一周期最多自动触发一次。过了自动打卡时间后再次打开应用（启动或从状态栏重新打开主窗口），或应用常驻运行到点进入新周期，都会重新签到；开启「启动补签」时重新打开界面会对当前周期未完成的应用再次补签（有失败项时也会重试）。关闭主窗口后应用仍常驻菜单栏状态项，自动打卡照常生效，只有真正退出应用后才停止。工具栏复选框、菜单项与设置面板均可开关，汇总以“自动打卡：”开头。默认值来自配置项 `auto_checkin`、`auto_checkin_time`、`auto_checkin_on_start`、`auto_checkin_relaunch_running`、`auto_checkin_app_times`（或 `apps.<key>.auto_checkin_time`），界面修改保存在 `ui_settings.json` 并优先生效。已打开但未启用 CDP 调试端口的客户端：`auto_checkin_relaunch_running` 开启（默认）时会弹出独立的模态确认框「需要确认：退出已打开的客户端后打卡」（主窗口已关闭时先打开主窗口再覆盖显示；按 Esc 等同「稍后再说」），等待用户选择「退出并打卡 / 跳过这些应用 / 稍后再说」；仅在确认后退出该客户端、带调试端口重启完成签到，结束后以正常方式重新打开（期间客户端短暂关闭）。统一的退出边界由 `Backend::due_keys` / `Service::due_keys` 与核心退出守卫共同保证：只有「已安装 + 已到该应用生效的打卡时间 + 本周期尚未成功签到（或显式强制重签）」的应用才会被退出；已打卡与未到打卡时间的应用不退出、不执行（手动「全部签到」也按此过滤，强制重签仅覆盖「已打卡」而不提前时间）。跳过或稍后再说的应用本次不打卡、不写失败记录，会保留「漏打卡提醒」卡片与「重新打卡漏签应用」按钮（以及菜单「重新打卡漏签应用（N）」）供再次尝试；关闭该开关时直接跳过此类应用。一次确认后的打卡默认会退出两个不同的实例：你的原实例（第一次）与脚本临时拉起的 CDP 实例（第二次，签到后清理），最后再正常重开；可在设置面板开启「签到后保留调试端口实例（少退出一次，不再正常重开）」（`auto_checkin_keep_cdp`，默认关闭，仅对原本已打开的客户端生效）以省掉第二次退出与重开，代价是本地调试端口持续开放；Electron 无法在不重启进程的情况下单独关闭调试端口，因此不支持定时自动关端口。
- 「全部签到 / 全部重新签到」与「忽略今日缓存（强制重新签到）」；未强制时缓存判定按当前打卡周期进行。
- 单应用「签到 / 重新签到」：当前周期已签到的应用点击单项会自动强制重签；周期起点之前的旧记录显示为「未签到」，点击「签到」会按新周期重新执行；未签到的应用遵循全局强制开关。
- 运行中显示进度条、已完成数量与耗时；结束后显示汇总并自动刷新状态。
- 「刷新状态」重新读取快照，可看到 CLI 或其他进程写入的最新记录。

## 打包为 macOS 应用（双击打开）

`cargo build --release` 的产物 `ui/target/release/agent-checkin-ui` 是裸 Mach-O 可执行文件，没有 `.app` 包结构与 `Info.plist`，Finder / LaunchServices 不会将其作为 GUI 应用处理（双击通常只会交给终端，且工作目录不是项目根目录）。使用打包脚本生成标准 `.app`：

```bash
./ui/package_app.sh                 # 构建 + 打包，输出 dist/agent-checkin-ui.app
./ui/package_app.sh --skip-build    # 复用已有 release 产物
./ui/package_app.sh --no-state-dir  # 不写入 AGENT_CHECKIN_HOME，使用默认状态目录解析
./ui/package_app.sh --state-dir <dir>  # 指定双击启动时使用的状态目录
open dist/agent-checkin-ui.app      # 或在访达中双击
```

脚本会：
- 将可执行文件放入 `Contents/MacOS/agent-checkin-ui`，生成 `Info.plist`（`CFBundleIdentifier = com.local.agent-checkin-ui`、`LSMinimumSystemVersion 11.0`、`NSHighResolutionCapable`）与 `PkgInfo`；
- 复制 `assets/AppIcon.icns` 到 `Contents/Resources/AppIcon.icns` 并在 `Info.plist` 写入 `CFBundleIconFile = AppIcon`（图标由 `assets/logo.svg` 经 `assets/build_icons.sh` 生成）；
- 默认在 `Info.plist` 的 `LSEnvironment` 中写入 `AGENT_CHECKIN_HOME=<项目根>/logs`，使双击启动的界面与 CLI / launchd 共用同一份签到历史（可用 `--state-dir` 覆盖或 `--no-state-dir` 关闭）；
- 执行 ad-hoc 临时签名（`codesign --force --sign -`）并通过校验，便于本机直接启动。

`dist/` 已在 `.gitignore` 中忽略，不纳入版本库。CLI 二进制 `target/release/agent-checkin` 仍是终端工具，请通过终端、脚本或 launchd 运行。

> 若项目位于外接卷（如 `/Volumes/...`）且 `.app` 默认使用项目 `logs/` 作为状态目录，首次双击启动时 macOS 可能弹出“访问可移除卷上的文件”授权提示，选择「允许」即可；也可用 `./ui/package_app.sh --state-dir <本地目录>` 或 `--no-state-dir` 避免。ad-hoc 重新签名后系统可能再次提示。

## 独立开发与调试

```bash
cd ui
cargo test          # 41 个测试：参数解析、演示后端、后台任务状态机、关闭守卫与常驻状态栏、手动选择/恢复、按应用打卡时间与打卡周期调度、已打卡/未到时间的退出边界与「未到时间」标签、退出前模态确认框/跳过/漏打卡重试、设置持久化、系统菜单栏与状态项结构/状态、设置/关于窗口与确认框/漏打卡卡片离屏渲染
cargo run -- --demo # 无需真实客户端与状态目录
```

- 开发界面时使用 `--demo` 或 `DemoBackend::with_delay_ms`，不触碰真实账号与状态文件。
- `Backend` trait 隔离了数据来源，测试中可替换为任意 mock 实现。
- `cargo test` 中的 `renders_offscreen_without_panicking` 通过 `cpui::doctest::run` 离屏渲染主窗口，`settings_and_about_windows_render_offscreen` 离屏渲染设置面板与关于窗口，验证界面构建不 panic；`builds_native_menu_hierarchy_with_states` 直接构造 `NSMenu` 并校验顶级菜单、子菜单项、启用与勾选状态，`status_icon_and_text_reflect_progress` 与 `builds_status_menu_with_state` 校验右侧状态项的图标形态/内嵌 PNG 数据、文案与状态菜单（均不设置到 `NSApplication` 或 `NSStatusBar`，可在测试线程运行）；`main_window_action_prefers_focus_then_reopen`、`update_keeps_app_resident_and_starts_ticker`、`resident_update_triggers_scheduled_auto_checkin` 与 `background_job_finishes_without_window_frames` 校验主窗口关闭后的常驻逻辑、状态项重新打开主窗口的判定、无窗口时 update 路径的自动打卡与后台进度收取；`stale_records_before_cycle_start_do_not_count_as_done`、`fresh_records_in_cycle_skip_auto_checkin`、`reopening_ui_retriggers_incomplete_cycle` 与 `record_freshness_uses_cycle_start` 校验打卡周期判定：周期起点之前的记录不算已完成、周期内已完成不重复触发、过了自动打卡时间后重新打开界面会重新签到；`plan_auto_checkin_respects_per_app_times`、`auto_checkin_waits_until_scheduled_time` 与 `per_app_auto_times_persist_and_clear_cycle_marks` 校验按应用签到时间调度（未到时间不触发、各应用按各自时间到点、周期内已完成不触发、修改设置后持久化并重新评估）；`auto_checkin_prompts_before_quitting_running_clients`、`manual_checkin_asks_before_quitting_open_client`、`manual_checkin_respects_not_due_and_already_done_boundary`、`skipping_running_clients_keeps_missed_reminder_and_retry_prompts_again`、`relaunch_disabled_skips_running_clients_without_prompt`、`confirmation_is_shown_as_modal_dialog` 与 `renders_pending_relaunch_and_missed_cards_offscreen` 校验退出边界（已打卡/未到时间不退出、强制重签仅覆盖已打卡）、`status_label_shows_not_due_instead_of_unsigned_when_time_not_reached` 校验未到时间时显示「未到时间」而非「未签到/失败」、退出前模态确认框（不是嵌在主界面的卡片）、跳过不写失败记录、漏打卡提醒与重新打卡入口、以及确认框与漏打卡卡片的离屏渲染。
- 主窗口关闭后的常驻行为曾用临时示例驱动真实 CPUI 事件循环验证：关闭主窗口后进程存活且无窗口时仍被常驻线程唤醒（约 30 秒），再次 `open_window(Window::MAIN, …)` 可重新打开主窗口并重绘。
- 首次构建需要联网拉取 `cpui` 及其依赖（已缓存后可 `--offline`）；CPUI 官方建议在 `[profile.dev.package."*"]` 设置 `opt-level = 2`，已在 `Cargo.toml` 配置。
