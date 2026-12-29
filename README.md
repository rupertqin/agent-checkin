# agent-checkin

macOS 轻量每日签到工具：通过 CDP 连接 Electron 客户端渲染进程，直接调用客户端内部 IPC 或页面 DOM 完成每日签到，支持 WorkBuddy（国内 / 国际）、TRAE CN、Qoder（国内 / 国际）。

## 架构

依赖方向自上而下单向，领域层不依赖任何 IO：

```
入口层（main.rs / lib.rs）       CLI 参数解析、帮助、退出码
  └─ 编排层（orchestrator.rs）    并行分批调度、全局超时、缓存、RAII 进程清理、通知汇总
       └─ 领域层（model / strategy / present）
            AppSpec 注册表（registry.rs）
            CheckinStrategy trait + 各应用策略（strategy/*.rs）
            CheckinOutcome 结构化结果（model.rs）+ 文案渲染（present.rs）
       └─ 适配器层
            CdpClient / CdpBackend trait（cdp.rs）      超时、错误类型、真实 WS 实现
            SystemOps trait（sys.rs）                   open/ps/lsof/osascript、端口探测
            StateStore trait（state.rs）                文件锁 + 原子写入
            config.rs / log.rs / timeutil.rs
```

目录：

```
src/
  main.rs / lib.rs / cli 逻辑
  orchestrator.rs      编排与生命周期
  registry.rs          应用注册表
  model.rs             领域模型（AppSpec / CheckinOutcome）
  present.rs           文案渲染
  strategy/
    mod.rs             CheckinStrategy trait、轮询辅助
    workbuddy.rs       WorkBuddy 国内 / 国际
    trae_cn.rs         TRAE CN
    qoder.rs           Qoder 国内 / 国际
  js/                  注入页面的 JS 脚本（include_str! 编译进二进制）
  cdp.rs               CDP 协议适配
  sys.rs               系统调用适配
  state.rs             状态持久化
  config.rs            配置加载
  log.rs               分级日志
  timeutil.rs          本地日期 / 时间
```

## 构建与测试

```bash
cargo build --release
cargo test
```

二进制输出：`target/release/agent-checkin`。

## 使用

```bash
# 执行全部应用签到（命中今日缓存则跳过）
./target/release/agent-checkin

# 强制重新签到
./target/release/agent-checkin --force

# 仅执行单个应用
./target/release/agent-checkin --app workbuddy

# 指定状态目录 / 配置文件 / 并发数
./target/release/agent-checkin --state-dir ./logs --config ./agent-checkin.json --max-concurrency 2
```

应用 key：`workbuddy`、`workbuddy_intl`、`trae_cn`、`qoder_cn`、`qoder_intl`。

### 配置

优先级：命令行参数 > 环境变量 > 配置文件 > 默认值。

配置文件查找顺序：`--config <path>` → `AGENT_CHECKIN_CONFIG` → `./agent-checkin.json` → `~/Library/Application Support/agent-checkin/config.json`。

```json
{
  "state_dir": "./logs",
  "max_concurrency": 3,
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
- 所有字段均可省略，未配置项使用内置默认值。

### 状态目录

优先级：`--state-dir` > `AGENT_CHECKIN_HOME` > 配置文件 `state_dir` > 兼容旧版 `./logs/checkin_history.json`（存在时）> `~/Library/Application Support/agent-checkin`。

状态文件 `checkin_history.json` 保持原有结构，新增 `status` 字段（`claimed` / `already_claimed` / `failed`），旧文件（仅含 `ok` / `message` / `timestamp`）可直接读取。写入采用临时文件 + rename 原子替换，并通过 `flock` 文件锁保证多进程 / 多线程安全。

### 日志

默认输出到 stdout，格式：`[agent-checkin] HH:MM:SS LEVEL [模块] (+耗时ms) 消息`。错误与警告输出到 stderr。

环境变量 `AGENT_CHECKIN_LOG=error|warn|info|debug` 调整级别，默认 `info`。

## 定时任务

```bash
./setup_schedule.sh          # 安装每日 00:05 的 launchd 任务（传入 --state-dir "$ROOT/logs"）
./setup_schedule.sh uninstall
```

## 行为与安全说明

- 所有 CDP 读写、连接、HTTP 探测均有超时上限；单次运行有全局超时（默认 180s）。
- 本次临时拉起的客户端由 RAII 守卫保证退出时清理，按端口定位全部监听 PID 逐个发送 SIGTERM。
- 启动客户端时 `--remote-allow-origins` 仅允许本地回环与 `devtools://devtools`，不再使用 `*`。
- 等待页面桥接 / 活动 iframe 使用条件轮询替代固定 sleep；超时后仍继续执行主脚本以保留原有错误文案。
- 签到失败不会影响其他应用，CLI 退出码仅在参数 / 配置错误时为 2，其余为 0（与原有行为一致）。
