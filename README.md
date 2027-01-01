# agent-checkin

macOS 轻量每日签到工具：通过 CDP 连接 Electron 客户端渲染进程，直接调用客户端内部 IPC 或页面 DOM 完成每日签到，支持 WorkBuddy（国内 / 国际）、TRAE CN、Qoder（国内 / 国际）。

<p align="center">
  <img src="assets/logo.svg" width="128" alt="agent-checkin 应用图标">
</p>

## 界面预览

| 主窗口（演示数据） | 设置面板 |
| :---: | :---: |
| <img src="docs/screenshots/main-window.png" width="480" alt="agent-checkin 主窗口"> | <img src="docs/screenshots/settings-window.png" width="270" alt="agent-checkin 设置面板"> |

系统菜单栏：左侧为原生应用菜单（`agent-checkin / 签到 / 窗口`），右侧为常驻状态项（nav bar，图标即下方的 status bar logo，图中为待签到状态）：

![系统菜单栏](docs/screenshots/menubar.png)

## Logo 与图标

矢量源文件位于 `assets/`，全部为手写 SVG（无外部依赖）；`./assets/build_icons.sh` 可重新导出全部位图资源（需要 `rsvg-convert` 与 macOS 自带的 `iconutil`）。

<p>
  <img src="assets/logo.svg" width="112" alt="应用图标（矢量）">
  &nbsp;&nbsp;
  <img src="assets/statusbar/preview.png" width="420" alt="状态栏图标在浅色与深色菜单栏下的效果">
</p>

- **应用图标** `assets/logo.svg`（1024×1024，按 macOS 圆角方形网格 824×824 / 圆角 185 绘制）：蓝 → 靛 → 紫渐变底板，右侧上方留缺口的白色圆环表示「每日循环」，环内对勾表示「签到完成」，缺口处的琥珀色四角星代表「AI agent」。导出为 `assets/AppIcon.icns`，打包时写入 `.app/Contents/Resources/AppIcon.icns` 与 `CFBundleIconFile`。
- **状态栏图标（status bar logo）** `assets/statusbar/status-{idle,done,running}.svg`：与 App 图标同构的单色模板图（24×24 网格、透明底），由 `ui/src/macos_menu.rs` 以 36px PNG 内嵌进二进制、按 18×18 pt 模板图显示，随菜单栏深浅色自动着色：
  - `status-idle.svg`：圆环 + 对勾 + 四角星（待签到 / 仍有未完成项）；
  - `status-done.svg`：实心圆挖空对勾（本周期全部完成）；
  - `status-running.svg`：虚线圆环 + 中心圆点 + 四角星（签到进行中）。
- 三个状态各导出 18px / 36px 两档 PNG（`assets/statusbar/status-*-18.png`、`-36.png`）；`preview.svg` / `preview.png` 为浅色与深色菜单栏下的效果预览。
- 目录约定：`assets/` 存放矢量源与导出图标，`docs/screenshots/` 存放界面截图（README 中以相对路径引用）。

## 架构

依赖方向自上而下单向，领域层不依赖任何 IO：

```
入口层（main.rs / lib.rs / service.rs）  CLI 参数解析、帮助、退出码；Service 门面（CLI 与 UI 共用）
  └─ 编排层（orchestrator.rs）    并行分批调度、全局超时、缓存、RAII 进程清理、通知汇总
       └─ 领域层（model / strategy / present）
            AppSpec 注册表（registry.rs）
            CheckinStrategy trait + 各应用策略（strategy/*.rs）
            CheckinOutcome 结构化结果（model.rs）+ 文案渲染（present.rs）
       └─ 适配器层
            CdpClient / CdpBackend trait（cdp.rs）      超时、错误类型、真实 WS 实现
            SystemOps trait（sys.rs）                   open/ps/lsof/osascript、端口探测
            StateStore trait（state.rs）                文件锁 + 原子写入
            discovery.rs                                应用自动发现（Bundle ID / 别名）与手动路径存储
            config.rs / log.rs / timeutil.rs
```

图形界面位于独立的 `ui/` 子项目（CPUI），只依赖上述 `service` 门面，主项目不反向依赖 UI。

目录：

```
src/
  main.rs / lib.rs      CLI 入口与参数解析
  service.rs           服务门面：CLI 与 UI 共用的只读查询 / 签到执行入口
  orchestrator.rs      编排与生命周期
  registry.rs          应用注册表
  model.rs             领域模型（AppSpec / CheckinOutcome）
  present.rs           文案渲染
  strategy/
    mod.rs             CheckinStrategy trait、轮询辅助
    workbuddy.rs       WorkBuddy 国内 / 国际（每日签到 + 猫猫旅行）
    workbuddy_travel.rs  猫猫旅行：领回已到站积分并派出新一趟
    trae_cn.rs         TRAE CN
    qoder.rs           Qoder 国内 / 国际
  js/                  注入页面的 JS 脚本（include_str! 编译进二进制）
  cdp.rs               CDP 协议适配
  sys.rs               系统调用适配
  state.rs             状态持久化
  config.rs            配置加载
  discovery.rs         应用自动发现与手动选择路径（app_paths.json）
  log.rs               分级日志
  timeutil.rs          本地日期 / 时间
```

## 桌面界面（ui/ 子项目）

`ui/` 是一个独立的 Cargo 包（自带 `[workspace]` 与 `Cargo.lock`），基于 [CPUI](https://github.com/DEEIX-AI/cpui)（CPU 渲染的 Rust 原生 UI 框架，0.4.3）提供图形化签到面板，可单独构建、测试和运行，不参与主二进制的编译。

```
ui/
  Cargo.toml        独立包：path 依赖主库 agent-checkin + cpui 0.4.3
  Cargo.lock
  package_app.sh    打包 macOS .app（dist/agent-checkin-ui.app），支持访达双击启动
  README.md
  src/
    main.rs         参数解析、后端选择（真实 / --demo）、cpui::run 启动
    backend.rs      Backend trait：CoreBackend（委托 service 门面）+ DemoBackend（内存模拟）
    app.rs          CheckinApp：界面状态、后台任务（线程 + mpsc + Waker）、CPUI 视图（设置面板 / 关于窗口）
    macos_menu.rs   macOS 系统菜单栏：左侧 NSApplication.mainMenu 原生菜单 + 右侧 NSStatusItem 状态项（nav bar），objc2 构造，回调经 Waker 唤醒 update；主窗口关闭后应用常驻状态项
```

图标资源位于仓库根 `assets/`（见上文「Logo 与图标」），界面截图位于 `docs/screenshots/`；`package_app.sh` 会把 `assets/AppIcon.icns` 一并打进 `.app`。

依赖方向单向：`ui → agent-checkin 库（service 门面）`，主项目不依赖 `ui`。CLI 与 UI 共用 `Service::open / apps / run / set_app_path / reset_app_path / rescan / set_auto_checkin`；UI 不直接接触 CDP、系统调用与状态文件格式，也不改变原有主流程。界面会展示每个应用的路径与来源（手动选择 / 配置文件 / 自动扫描 / 默认路径），支持通过原生文件选择框「选择应用…」手动指定 `.app`，或点击「自动检测」恢复自动扫描、「重新扫描」重新检测移动后的客户端。应用在 macOS 屏幕顶部系统菜单栏提供原生菜单（左侧「agent-checkin / 签到 / 窗口」，右侧常驻状态项 nav bar，使用 `assets/statusbar/` 的自定义矢量状态图标显示今日签到进度并提供快捷菜单；CPUI 0.4.3 未封装原生菜单，`macos_menu.rs` 用其依赖的 `objc2` 直接构造 `NSMenu` 与 `NSStatusItem`），工具栏「设置」或 `⌘,` 打开独立的设置面板（每日自动打卡开关、默认签到时间、按应用单独设置的签到时间、启动补签、已打开客户端退出前确认、签到后是否保留 CDP 实例、强制重签、扫描与状态目录）。检测到已打开但未开调试端口的客户端时，退出前先弹出独立的模态确认框（Esc 等同「稍后再说」）；选择跳过的本次不打卡、不写失败记录，并在主窗口与菜单栏给出「漏打卡提醒」及重新打卡入口。

```bash
# 在项目根目录启动（推荐，状态目录显式指向主项目 logs）
cargo run --manifest-path ui/Cargo.toml -- --state-dir ./logs

# 或进入 ui 目录独立启动
cd ui && cargo run -- --state-dir ../logs

# 仅调试界面：使用内存演示数据，不启动客户端、不写状态
cd ui && cargo run -- --demo

# 发布构建
cargo build --release --manifest-path ui/Cargo.toml
./ui/target/release/agent-checkin-ui --state-dir ./logs

# 打包为可在访达中双击打开的 .app（输出 dist/agent-checkin-ui.app，dist/ 不入库）
./ui/package_app.sh
open dist/agent-checkin-ui.app
```

> Cargo 产物（`target/release/agent-checkin`、`ui/target/release/agent-checkin-ui`）是裸 Mach-O 可执行文件而非 `.app` 应用包，Finder 不会把它们当作可双击的 GUI 应用；需要双击启动请使用 `./ui/package_app.sh` 生成的 `.app`。CLI 二进制本身是终端工具，应在终端或 launchd 中运行。

独立测试：`cd ui && cargo test`（41 个测试：参数解析、演示后端、后台任务状态机、关闭守卫、手动选择/恢复、按应用打卡时间与打卡周期调度、已打卡/未到时间的退出边界与「未到时间」状态标签、退出前模态确认框/跳过/漏打卡重试、设置持久化、系统菜单栏与状态项结构/状态、设置/关于窗口及确认框/漏打卡卡片离屏渲染）。详见 `ui/README.md`。

## 构建与测试

```bash
cargo build --release
cargo test
```

二进制输出：`target/release/agent-checkin`。`target/`、`ui/target/`、`dist/` 均为构建产物，已在 `.gitignore` 中忽略、不纳入版本库。

## 使用

```bash
# 执行全部应用签到（当前打卡周期内已签到则跳过）
./target/release/agent-checkin

# 强制重新签到
./target/release/agent-checkin --force

# 仅执行单个应用
./target/release/agent-checkin --app workbuddy

# 指定状态目录 / 配置文件 / 并发数
./target/release/agent-checkin --state-dir ./logs --config ./agent-checkin.json --max-concurrency 2

# 查看自动发现结果（路径、安装状态与来源）
./target/release/agent-checkin --list-apps

# 手动指定应用路径（持久化到状态目录 app_paths.json，优先于配置与自动扫描）
./target/release/agent-checkin --app-path workbuddy=/Applications/WorkBuddy.app

# 清除手动指定，恢复自动检测
./target/release/agent-checkin --reset-app-path workbuddy

# 明确确认允许退出并重启已打开（未开 CDP 端口）的客户端后再打卡
./target/release/agent-checkin --relaunch-running
```

应用 key：`workbuddy`、`workbuddy_intl`、`trae_cn`、`qoder_cn`、`qoder_intl`。

### 应用自动发现与手动选择

- **自动扫描**：默认扫描 `/Applications`、`~/Applications`，通过应用包 `Contents/Info.plist` 的 `CFBundleIdentifier`（优先）或应用名别名匹配目标客户端，即使应用被改名或移动位置也能找到；可执行文件路径按 `CFBundleExecutable` 推导。
- **手动选择与校验**：界面中点击每个应用的「选择应用…」通过系统文件选择框指定 `.app`；CLI 使用 `--app-path <key>=<path>`。保存前会检查应用包完整性与身份：必须是 `.app` 目录、`Info.plist` 可解析、`CFBundleExecutable` 存在且有可执行权限，且 `CFBundleIdentifier` 必须与目标应用匹配（不匹配会拒绝并提示实际与期望的 Bundle ID，例如把 Qoder 选给 WorkBuddy 会被拦下）；配置文件里的 `app_path` 同样校验，未通过时记录警告并回退自动扫描。选择结果保存到状态目录的 `app_paths.json`（原子写入 + 文件锁），重启后仍然生效；「自动检测」或 `--reset-app-path` 可清除。
- **优先级**：手动选择 > 配置文件 `apps.<key>.app_path` > 自动扫描 > 内置默认路径。配置路径不存在时会回退到自动扫描（可用 `auto_discover: false` 关闭自动发现）。
- 默认不扫描 `/Volumes/*` 等外接卷，避免触发 macOS 可移除卷隐私弹窗；应用装在外接卷时可配置 `scan_dirs` 或手动选择。

### 配置

优先级：命令行参数 > 环境变量 > 配置文件 > 默认值。

配置文件查找顺序：`--config <path>` → `AGENT_CHECKIN_CONFIG` → `./agent-checkin.json` → `~/Library/Application Support/agent-checkin/config.json`。

```json
{
  "state_dir": "./logs",
  "max_concurrency": 3,
  "auto_discover": true,
  "scan_dirs": [],
  "auto_checkin": true,
  "auto_checkin_time": "10:00",
  "auto_checkin_on_start": true,
  "auto_checkin_relaunch_running": true,
  "auto_checkin_keep_cdp": false,
  "auto_checkin_app_times": {
    "workbuddy": "10:05",
    "trae_cn": "10:15"
  },
  "global_timeout_secs": 180,
  "http_timeout_ms": 3000,
  "cdp_connect_timeout_ms": 5000,
  "cdp_call_timeout_ms": 15000,
  "wait_ready_ms": 25000,
  "poll_interval_ms": 250,
  "bridge_timeout_ms": 20000,
  "settle_timeout_ms": 5000,
  "apps": {
    "workbuddy": {
      "app_path": "/Applications/WorkBuddy.app",
      "binary_path": "/Applications/WorkBuddy.app/Contents/MacOS/Electron",
      "port": 19222
    }
  }
}
```

- 应用默认端口：`19222`（workbuddy）、`19226`（workbuddy_intl）、`19223`（trae_cn）、`19224`（qoder_cn）、`19225`（qoder_intl）。若端口被非 CDP 进程占用，会自动改用系统分配的空闲端口。
- `auto_discover`（默认 `true`）控制是否自动扫描应用目录；`scan_dirs` 为额外扫描目录（如外接卷上的 `Applications`）。
- `auto_checkin`（默认 `true`）、`auto_checkin_time`（默认 `"10:00"`，各客户端通常 10:00 后才开放当日打卡）、`auto_checkin_on_start`（默认 `true`）控制界面常驻期间的每日自动打卡。`auto_checkin_time` 是默认签到时间，也是未单独设置的应用的打卡周期日界与「未到时间不退出客户端」的边界（周期起点之前的记录不再算已完成，详见「打卡周期机制」）。
- **按应用设置自动打卡时间**：`auto_checkin_app_times`（对象：`{"应用key": "HH:MM"}`）或 `apps.<key>.auto_checkin_time` 可为单个应用单独设置签到时间（两者同时出现时 `apps.<key>.auto_checkin_time` 优先）；未列出的应用跟随 `auto_checkin_time`。每个应用生效的时间同时是该应用自动打卡的触发时刻与打卡周期日界。
- **已打开客户端的处理**：`auto_checkin_relaunch_running`（默认 `true`）控制客户端已打开但未启用 CDP 调试端口时的行为。一致的退出边界：**只有「已安装 + 已到该应用生效的打卡时间 + 本周期尚未成功签到（或显式 `--force` / 单项重新签到）」的应用才会被退出**；已打卡和未到打卡时间的应用一律不退出、不执行。界面中（自动打卡、全部签到、单应用签到或「重新打卡漏签应用」）开启该开关时会先弹出独立的模态确认框，由用户选择「退出并打卡 / 跳过这些应用 / 稍后再说」（按 Esc 等同「稍后再说」），**只有确认后才退出客户端**（SIGTERM，超时后强制结束），带 `--remote-debugging-port` 重启完成签到，结束后（无论成败）以正常方式重新打开，恢复原先已打开的状态；选择跳过或稍后再说的应用本次不打卡、不写失败记录，保留漏打卡提醒。关闭该开关时此类应用直接跳过（同样不写失败记录）。CLI 同样按该边界过滤目标应用，默认不自动退出已打开的客户端，会打印并通知跳过清单；显式加 `--relaunch-running` 表示用户已确认，才执行退出重启打卡。
- **一次打卡内的两次进程退出与 `auto_checkin_keep_cdp`**：对已打开但未开 CDP 端口的客户端，确认后先退出你原先运行的实例（第一次退出），再以 `--remote-debugging-port` 拉起临时实例完成签到；默认（`auto_checkin_keep_cdp: false`）会清理这个临时 CDP 实例（第二次退出，针对临时实例）并以正常方式重开客户端，从而不留本地调试端口。若希望少打扰，可将 `auto_checkin_keep_cdp` 设为 `true`（设置面板「签到后保留调试端口实例」）：签到后直接把该带 CDP 的实例留作工作客户端，只退出一次、不再重开，但本地调试端口会持续开放。Electron 无法在不重启进程的前提下单独关闭调试端口，因此不支持「几分钟后自动关端口」；开启该选项时仅对「原本已打开」的客户端生效，本就未打开的实例签到后仍会清理。若同时手动点了「全部签到」或单项重签，会再执行一次独立的打卡流程。
- 以上自动打卡选项也可在界面「设置」面板或菜单栏「签到」中修改（设置面板支持逐应用开启「单独设置」并选择时间），修改后自动保存到状态目录 `ui_settings.json` 并优先于配置文件生效。
- 所有字段均可省略，未配置项使用内置默认值。

### 状态目录

优先级：`--state-dir` > `AGENT_CHECKIN_HOME` > 配置文件 `state_dir` > 兼容旧版 `./logs/checkin_history.json`（存在时）> `~/Library/Application Support/agent-checkin`。

状态文件 `checkin_history.json` 保持原有结构，新增 `status` 字段（`claimed` / `already_claimed` / `not_ready` / `failed`），旧文件（仅含 `ok` / `message` / `timestamp`）可直接读取；其中 `not_ready`（`ok: false`）表示「未到活动开放领取时间」，与「今日已签」严格区分，既不会命中签到缓存，也不算执行失败。新写入记录的 `timestamp` 为本地日期时间 `YYYY-MM-DD HH:MM:SS`（精确到秒，用于打卡周期判定）；旧记录仅有日期时按当日 `00:00:00` 处理。写入采用临时文件 + rename 原子替换，并通过 `flock` 文件锁保证多进程 / 多线程安全。手动选择的应用路径保存在同目录的 `app_paths.json`，界面设置面板保存的自动打卡选项保存在同目录的 `ui_settings.json`（均原子写入）。

### 日志

默认输出到 stdout，格式：`[agent-checkin] HH:MM:SS LEVEL [模块] (+耗时ms) 消息`。错误与警告输出到 stderr。

同时会持久化到状态目录下的 `checkin.log`（超过 512 KiB 自动轮转为 `checkin.log.1`），双击 `.app` 启动时也能查看；界面进程启动（含 pid 与可执行文件）与事件循环结束都会记入日志，可用于判断「应用是否真的重启过」。Qoder 领取失败时还会把活动 iframe 文案与按钮清单写入警告日志。

环境变量 `AGENT_CHECKIN_LOG=error|warn|info|debug` 调整级别，默认 `info`。

## 自动打卡

### 打卡周期机制

所有签到记录的时间戳都精确到秒（`YYYY-MM-DD HH:MM:SS`）。每个应用以自己生效的自动打卡时刻（单独设置的 `auto_checkin_app_times.<key>` / `apps.<key>.auto_checkin_time`，否则为全局 `auto_checkin_time`，默认 `10:00`）为日界：

- 已过今天的该应用签到时刻：当前周期从**今天**该时刻开始（如 workbuddy 设为 10:05，10:10 时周期起点为今天 10:05）；
- 未到今天的该应用签到时刻：仍处于**昨天**该时刻开始的周期内（如 10:03 时周期起点为昨天 10:05）。

只有时间戳不早于当前周期起点的成功记录才算「本周期已完成」。因此，在签到时刻之前产生的记录（例如 08:30 手动签到，workbuddy 自动打卡时间为 10:05），过了该时刻后不再算已完成——此时再次打开应用（或应用常驻运行到点）会重新进行打卡。CLI 与界面执行签到时的缓存判定（未带 `--force`）同样按各应用的当前周期进行：本周期内已签的应用跳过，周期起点之前的记录重新签到；`--force` 始终忽略缓存。

自动打卡不会早于应用设定的时间触发（即使开启启动补签）：到点后若当前周期未完成才会自动执行；周期内已全部完成时不会重复自动触发。Qoder 的每日积分活动 10:00 才开放：10:00 前若执行签到且 `hasClaimableCampaign` 为 `false`，结果为独立状态 `未到领取时间（10:00 后开放）`（`status: not_ready`），不会误显示为「今日已签」，也不会被写入成功记录；到 10:00 后自动/手动打卡会正常领取。Qoder 领取通过 CDP 在活动页执行 DOM 脚本查找并点击领取按钮（不依赖屏幕坐标或窗口宽度）：打开脚本注入 `campaignPopupUrl`，活动页可以是同进程 iframe、独立进程 iframe（OOPIF）或独立 page 弹窗窗口，按同源优先选择；点击脚本兼容 `button` / `[role="button"]` / `a` / `input[type="button"]` / `class` 含 `btn`、`button` 的元素与 Shadow DOM，精确文案优先并兼容「立即领取 100 积分 / 领取奖励 / 签到领取 / Claim …」等变体，排除禁用与「已领取」按钮。10:00 后**仅当活动页文本明确出现「已领取 / Claimed」才认定为今日已签**；`hasClaimableCampaign: false` 不再直接写成绿色「今日已签」，若找不到按钮会在 `checkin.log` 中记录活动 URL、页面文本、按钮清单与候选目标以便排查。客户端通常 10:00 后才开放当日打卡，建议将全局或各应用时间设为 10:00 或更晚。

### WorkBuddy 猫猫旅行（每日时间差）

WorkBuddy 的每日打卡同时处理成长计划「派猫猫（Buddy）去旅行」，采用 **每天一次、隔天收分** 的时间差策略：

- 每日签到成功后，通过已登录客户端的 `__wbInvoke('auth:getToken')` 在内存中取得登录态（不落盘、不回显），调用官方接口 `https://www.workbuddy.cn`：
  1. `GET /activity/growth/buddy/travel/status`（失败时回退 `GET /v2/activity/growth/buddy/info`）查询旅行状态；
  2. 若上一趟已到站（`state=arrived` / `claim_status=unclaimed`），`POST /activity/growth/buddy/travel/claim` 领回 5–10 积分；
  3. 若当前非旅行中且未达每日派遣上限，`POST /activity/growth/buddy/travel/depart`（`{"location_id":1}`）派出新一趟，约 1–4 小时后到站，下一次打卡时再领。
- 领奖与派发摘要（如 `猫猫旅行领回 +7 积分；已派猫猫旅行`）追加到签到文案并写入历史；旅行接口异常只记 `checkin.log` 调试日志，**不影响签到成功状态**。
- 仅调用状态/领取/派发三个官方只读或活动接口，不碰兑换、抽奖与支付；请求域名限制为 `www.workbuddy.cn`，token 通过 `curl --config -` 的 stdin 传入而非命令行参数。首次使用需先在客户端手动派过一次猫猫以激活 Buddy；达到每日派遣上限时只领不派属正常现象。

有两种自动打卡方式，可按需同时使用：

1. **界面常驻自动打卡（内置，默认开启）**
   - 打开 `agent-checkin-ui` 或 `dist/agent-checkin-ui.app` 后，应用在运行期间按各应用生效的时间调度：到达某应用的签到时刻后，若该应用当前周期尚未签到成功，自动执行该应用的签到（不带 `--force`，本周期内已签的应用走缓存跳过；一次调度会合并当前所有到点且未完成的应用）。
   - `auto_checkin_on_start: true` 时，启动界面或重新打开主窗口若发现当前周期内已安装应用尚未全部签到成功（包括记录早于周期起点、或有失败项），会立即补签一次（仅针对已到各自签到时间的应用）。
   - 同一应用在同一打卡周期内最多自动触发一次（已全部完成时不重复触发）；工具栏「每日自动打卡」复选框、菜单栏「签到 → 每日自动打卡」或设置面板可开关（状态栏会显示本周期是否已完成）。设置面板与菜单的修改会立即保存到状态目录 `ui_settings.json`，重启后保持；配置文件中的 `auto_checkin*` 作为默认值；修改全局或按应用时间后按新时刻重新评估各应用当前周期。
   - 已打开的客户端也能打卡，但需先确认：默认（`auto_checkin_relaunch_running: true`）发现已运行但未开 CDP 端口的客户端时，会自动打开主窗口并展示「需要确认：退出已打开的客户端后打卡」卡片（「退出并打卡 / 跳过这些应用 / 稍后再说」），确认后才退出、带调试端口重启完成签到并在结束后重新打开；跳过的本次不打卡、不写失败记录，本周期仍计入漏打卡提醒，可点「重新打卡漏签应用」重试；可在设置面板「每日自动打卡」卡片中关闭该确认行为（关闭时直接跳过此类应用）。
   - 关闭主窗口后应用不会退出，而是常驻系统菜单栏右侧状态项继续自动打卡与显示进度（有漏签时状态文案显示「本周期已签到 x/y（漏打卡 n）」）；状态项菜单与「签到」菜单均提供「重新打卡漏签应用（N）」入口，点击状态项菜单「打开签到面板」（或点击 Dock 图标）可重新打开主窗口，只有状态项菜单「退出 agent-checkin」或 `⌘Q` 才会退出。
   - 快捷键：`⌘,` 设置、`⌘↩` 全部签到、`⌘R` 刷新状态、`⇧⌘R` 重新扫描、`⌘W` 关闭窗口（常驻状态栏）、`⌘Q` 退出（签到进行中会禁用会中断任务的命令与关闭主窗口）。
   - 自动打卡结果会显示在界面汇总中（前缀“自动打卡：”），并写入同一份签到历史。未到某应用生效打卡时间时，该应用显示「未到时间」标签（不显示「未签到」或「失败」），详情显示「未到打卡时间 HH:MM，到点后自动签到」，单项签到按钮禁用。
2. **launchd 定时任务（独立于界面，未运行界面时也能打卡）**

```bash
./setup_schedule.sh          # 安装每日 10:00 的 launchd 任务（传入 --state-dir "$ROOT/logs"）
./setup_schedule.sh uninstall
```

## 行为与安全说明

- 所有 CDP 读写、连接、HTTP 探测均有超时上限；单次运行有全局超时（默认 180s）。
- 本次临时拉起的客户端由 RAII 守卫保证退出时清理：按端口定位监听 PID 逐个发送 SIGTERM，等待进程退出（5 秒），超时后对残留进程 SIGKILL 并校验端口与进程均已消失；清理失败会记入警告日志。按端口清理与按路径退出共用同一套「等待退出 + SIGKILL + 确认」语义，避免临时实例残留导致原本关闭的客户端打卡后仍开着。进程探测优先使用 `pgrep -fl`（回退 `ps`），带 CDP 启动时使用 `open -nga` 强制新实例，避免目标应用的常驻守护进程或单实例锁吞掉 `--remote-debugging-port` 参数；可执行文件路径按 `Info.plist` 的 `CFBundleExecutable` 解析（如 Qoder CN 为 `Qoder CN`、Qoder 为 `Qoder`，而非 `Electron`）。
- 客户端已打开但未开 CDP 端口时：界面会在退出前弹出模态确认框，用户确认后 `auto_checkin_relaunch_running` 才会退出该客户端（SIGTERM，6 秒内未退出则对残留进程 SIGKILL），再带调试端口重启签到；默认结束后由恢复守卫清理临时实例并以正常方式（不带调试端口）重新打开，恢复守卫在异常路径（就绪超时、连接失败、策略异常）也会先清理临时实例再重开，重开后会轮询确认客户端进程真的出现，失败时最多重试 3 次并发送系统通知提醒手动打开。期间客户端会短暂关闭，如有未保存内容请选择「跳过这些应用」、关闭该选项（`auto_checkin_relaunch_running: false`）或先手动保存。若开启 `auto_checkin_keep_cdp: true`，则保留带调试端口的实例继续运行（只退出一次），但 `127.0.0.1` 上的 CDP WebSocket 会持续允许本机进程执行页面 JS、读取会话与令牌（`--remote-allow-origins` 仅防浏览器跨源，不防本机进程），请仅在可信环境开启；手动关闭该客户端后端口随之消失。CLI 需显式加 `--relaunch-running` 才允许退出重启；否则直接跳过（不写失败记录）并提示漏签。
- 启动客户端时 `--remote-allow-origins` 仅允许本地回环与 `devtools://devtools`，不再使用 `*`。
- 等待页面桥接 / 活动 iframe 使用条件轮询替代固定 sleep；超时后仍继续执行主脚本以保留原有错误文案。
- 签到失败不会影响其他应用，CLI 退出码仅在参数 / 配置错误时为 2，其余为 0（与原有行为一致）。
