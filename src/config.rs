//! 配置加载：默认值内置，可选 JSON 配置文件覆盖状态目录、超时与各应用路径/端口。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::model::AppSpec;

#[derive(Debug, Clone, Default)]
pub struct AppOverride {
    pub app_path: Option<String>,
    pub binary_path: Option<String>,
    pub port: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct Timeouts {
    pub http_timeout_ms: u64,
    pub cdp_connect_timeout_ms: u64,
    pub cdp_call_timeout_ms: u64,
    pub wait_ready_ms: u64,
    pub poll_interval_ms: u64,
    pub bridge_timeout_ms: u64,
    pub settle_timeout_ms: u64,
    pub global_timeout_secs: u64,
    pub max_concurrency: usize,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            http_timeout_ms: 3_000,
            cdp_connect_timeout_ms: 5_000,
            cdp_call_timeout_ms: 15_000,
            wait_ready_ms: 25_000,
            poll_interval_ms: 250,
            bridge_timeout_ms: 20_000,
            settle_timeout_ms: 5_000,
            global_timeout_secs: 180,
            max_concurrency: 3,
        }
    }
}

impl Timeouts {
    pub fn http_timeout(&self) -> Duration {
        Duration::from_millis(self.http_timeout_ms)
    }
    pub fn cdp_connect_timeout(&self) -> Duration {
        Duration::from_millis(self.cdp_connect_timeout_ms)
    }
    pub fn cdp_call_timeout(&self) -> Duration {
        Duration::from_millis(self.cdp_call_timeout_ms)
    }
    pub fn wait_ready(&self) -> Duration {
        Duration::from_millis(self.wait_ready_ms)
    }
    pub fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.poll_interval_ms.max(10))
    }
    pub fn bridge_timeout(&self) -> Duration {
        Duration::from_millis(self.bridge_timeout_ms)
    }
    pub fn settle_timeout(&self) -> Duration {
        Duration::from_millis(self.settle_timeout_ms)
    }
    pub fn global_timeout(&self) -> Duration {
        Duration::from_secs(self.global_timeout_secs.max(1))
    }
}

/// 界面常驻运行时的每日自动打卡设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoCheckinConfig {
    /// 是否开启每日自动打卡（默认开启）。
    pub enabled: bool,
    /// 每日触发时刻（本地时间，默认 10:00；各应用客户端通常 10:00 后才开放当日打卡）。
    /// 同时是未单独设置时间的应用的打卡周期日界。
    pub hour: u32,
    pub minute: u32,
    /// 应用启动 / 打开界面时若当前周期尚未全部签到成功，是否立即补签一次（默认开启）。
    pub on_start: bool,
    /// 各应用单独设置的自动打卡时间（key → (hour, minute)）；未列出的应用使用全局时间。
    /// 每个应用生效的时间同时也是该应用的打卡周期日界。
    pub app_times: BTreeMap<String, (u32, u32)>,
    /// 客户端已打开但未启用 CDP 调试端口时，是否自动退出并以调试端口重启完成签到，
    /// 签到结束后再以正常方式重新打开（默认开启）。
    pub relaunch_running: bool,
    /// 用户确认退出重启原客户端后，签到结束是否保留带 CDP 调试端口的实例继续作为客户端运行
    /// （默认关闭：关掉临时 CDP 实例并正常重开，避免本地调试端口持续暴露）。
    /// 开启后只对「原本已打开」的客户端生效，减少一次退出与重开；未原本打开的实例仍会清理。
    pub keep_cdp: bool,
}

impl Default for AutoCheckinConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hour: 10,
            minute: 0,
            on_start: true,
            app_times: BTreeMap::new(),
            relaunch_running: true,
            keep_cdp: false,
        }
    }
}

impl AutoCheckinConfig {
    pub fn time_label(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    /// 某应用生效的自动打卡时间：单独设置优先，否则使用全局时间。
    pub fn time_for(&self, key: &str) -> (u32, u32) {
        self.app_times
            .get(key)
            .copied()
            .unwrap_or((self.hour, self.minute))
    }

    /// 某应用生效的自动打卡时间文案（HH:MM）。
    pub fn time_label_for(&self, key: &str) -> String {
        let (hour, minute) = self.time_for(key);
        format!("{hour:02}:{minute:02}")
    }

    /// 该应用是否单独设置了自动打卡时间。
    pub fn has_custom_time(&self, key: &str) -> bool {
        self.app_times.contains_key(key)
    }

    /// 校验全局时间与各应用单独设置的时间是否在合法范围内。
    pub fn validate(&self) -> Result<(), String> {
        if self.hour > 23 || self.minute > 59 {
            return Err(format!(
                "自动打卡时间超出范围（00:00-23:59）: {:02}:{:02}",
                self.hour, self.minute
            ));
        }
        for (key, (hour, minute)) in &self.app_times {
            if *hour > 23 || *minute > 59 {
                return Err(format!(
                    "应用 {key} 的自动打卡时间超出范围（00:00-23:59）: {:02}:{:02}",
                    hour, minute
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub state_dir: Option<String>,
    pub timeouts: Timeouts,
    pub apps: HashMap<String, AppOverride>,
    /// 是否自动扫描默认应用目录定位目标客户端（默认开启）。
    pub auto_discover: bool,
    /// 额外扫描目录（在 `/Applications`、`~/Applications` 与内置默认路径目录之外）。
    pub scan_dirs: Vec<String>,
    /// 界面常驻运行时的每日自动打卡设置。
    pub auto_checkin: AutoCheckinConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            state_dir: None,
            timeouts: Timeouts::default(),
            apps: HashMap::new(),
            auto_discover: true,
            scan_dirs: Vec::new(),
            auto_checkin: AutoCheckinConfig::default(),
        }
    }
}

/// 解析命令行 `--config` 或环境变量 `AGENT_CHECKIN_CONFIG` 指定的配置；
/// 未指定时依次尝试 `./agent-checkin.json`、默认状态目录下的 `config.json`，均不存在则用默认配置。
pub fn load(explicit: Option<&Path>) -> Result<Config, String> {
    let path = match explicit {
        Some(p) => {
            if !p.exists() {
                return Err(format!("配置文件不存在: {}", p.display()));
            }
            Some(p.to_path_buf())
        }
        None => default_config_path(),
    };
    let Some(path) = path else {
        return Ok(Config::default());
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取配置文件失败 {}: {e}", path.display()))?;
    parse(&text).map_err(|e| format!("解析配置文件失败 {}: {e}", path.display()))
}

fn default_config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("AGENT_CHECKIN_CONFIG") {
        if !p.trim().is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    let local = PathBuf::from("agent-checkin.json");
    if local.exists() {
        return Some(local);
    }
    let home = std::env::var("HOME").ok()?;
    let default = PathBuf::from(home)
        .join("Library/Application Support/agent-checkin/config.json");
    if default.exists() {
        Some(default)
    } else {
        None
    }
}

pub fn parse(text: &str) -> Result<Config, String> {
    let root: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let obj = root
        .as_object()
        .ok_or_else(|| "配置根节点必须是 JSON 对象".to_string())?;
    let mut cfg = Config::default();

    if let Some(v) = obj.get("state_dir") {
        let s = v
            .as_str()
            .ok_or_else(|| "配置项 state_dir 必须是字符串".to_string())?;
        cfg.state_dir = Some(s.to_string());
    }

    let t = &mut cfg.timeouts;
    read_u64(obj.get("http_timeout_ms"), "http_timeout_ms", &mut t.http_timeout_ms)?;
    read_u64(obj.get("cdp_connect_timeout_ms"), "cdp_connect_timeout_ms", &mut t.cdp_connect_timeout_ms)?;
    read_u64(obj.get("cdp_call_timeout_ms"), "cdp_call_timeout_ms", &mut t.cdp_call_timeout_ms)?;
    read_u64(obj.get("wait_ready_ms"), "wait_ready_ms", &mut t.wait_ready_ms)?;
    read_u64(obj.get("poll_interval_ms"), "poll_interval_ms", &mut t.poll_interval_ms)?;
    read_u64(obj.get("bridge_timeout_ms"), "bridge_timeout_ms", &mut t.bridge_timeout_ms)?;
    read_u64(obj.get("settle_timeout_ms"), "settle_timeout_ms", &mut t.settle_timeout_ms)?;
    read_u64(obj.get("global_timeout_secs"), "global_timeout_secs", &mut t.global_timeout_secs)?;
    if let Some(v) = obj.get("max_concurrency") {
        let n = v
            .as_u64()
            .ok_or_else(|| "配置项 max_concurrency 必须是非负整数".to_string())?;
        if n == 0 {
            return Err("配置项 max_concurrency 必须大于 0".to_string());
        }
        t.max_concurrency = n as usize;
    }

    if let Some(v) = obj.get("auto_discover") {
        cfg.auto_discover = v
            .as_bool()
            .ok_or_else(|| "配置项 auto_discover 必须是布尔值".to_string())?;
    }
    if let Some(v) = obj.get("scan_dirs") {
        let arr = v
            .as_array()
            .ok_or_else(|| "配置项 scan_dirs 必须是字符串数组".to_string())?;
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| "配置项 scan_dirs 必须是字符串数组".to_string())?;
            cfg.scan_dirs.push(s.to_string());
        }
    }

    if let Some(v) = obj.get("auto_checkin") {
        cfg.auto_checkin.enabled = v
            .as_bool()
            .ok_or_else(|| "配置项 auto_checkin 必须是布尔值".to_string())?;
    }
    if let Some(v) = obj.get("auto_checkin_time") {
        let text = v
            .as_str()
            .ok_or_else(|| "配置项 auto_checkin_time 必须是 HH:MM 字符串".to_string())?;
        let (h, m) = parse_hhmm(text)?;
        cfg.auto_checkin.hour = h;
        cfg.auto_checkin.minute = m;
    }
    if let Some(v) = obj.get("auto_checkin_on_start") {
        cfg.auto_checkin.on_start = v
            .as_bool()
            .ok_or_else(|| "配置项 auto_checkin_on_start 必须是布尔值".to_string())?;
    }
    if let Some(v) = obj.get("auto_checkin_relaunch_running") {
        cfg.auto_checkin.relaunch_running = v
            .as_bool()
            .ok_or_else(|| "配置项 auto_checkin_relaunch_running 必须是布尔值".to_string())?;
    }
    if let Some(v) = obj.get("auto_checkin_keep_cdp") {
        cfg.auto_checkin.keep_cdp = v
            .as_bool()
            .ok_or_else(|| "配置项 auto_checkin_keep_cdp 必须是布尔值".to_string())?;
    }
    // 按应用单独设置的自动打卡时间：{"workbuddy": "10:05", ...}（与界面设置 ui_settings.json 共用）。
    if let Some(v) = obj.get("auto_checkin_app_times") {
        let map = v
            .as_object()
            .ok_or_else(|| "配置项 auto_checkin_app_times 必须是对象".to_string())?;
        for (key, val) in map {
            let text = val.as_str().ok_or_else(|| {
                format!("配置项 auto_checkin_app_times.{key} 必须是 HH:MM 字符串")
            })?;
            let (h, m) = parse_hhmm(text)
                .map_err(|e| format!("auto_checkin_app_times.{key}: {e}"))?;
            cfg.auto_checkin.app_times.insert(key.clone(), (h, m));
        }
    }

    if let Some(apps) = obj.get("apps") {
        let apps = apps
            .as_object()
            .ok_or_else(|| "配置项 apps 必须是对象".to_string())?;
        for (key, val) in apps {
            let app = val
                .as_object()
                .ok_or_else(|| format!("apps.{key} 必须是对象"))?;
            let mut ov = AppOverride::default();
            if let Some(v) = app.get("app_path") {
                ov.app_path = Some(
                    v.as_str()
                        .ok_or_else(|| format!("apps.{key}.app_path 必须是字符串"))?
                        .to_string(),
                );
            }
            if let Some(v) = app.get("binary_path") {
                ov.binary_path = Some(
                    v.as_str()
                        .ok_or_else(|| format!("apps.{key}.binary_path 必须是字符串"))?
                        .to_string(),
                );
            }
            if let Some(v) = app.get("port") {
                let p = v
                    .as_u64()
                    .ok_or_else(|| format!("apps.{key}.port 必须是整数"))?;
                if p == 0 || p > u16::MAX as u64 {
                    return Err(format!("apps.{key}.port 超出端口范围"));
                }
                ov.port = Some(p as u16);
            }
            // 应用级自动打卡时间（同时是该应用的打卡周期日界），等价于 auto_checkin_app_times.<key>。
            if let Some(v) = app.get("auto_checkin_time") {
                let text = v
                    .as_str()
                    .ok_or_else(|| format!("apps.{key}.auto_checkin_time 必须是 HH:MM 字符串"))?;
                let (h, m) = parse_hhmm(text)
                    .map_err(|e| format!("apps.{key}.auto_checkin_time: {e}"))?;
                cfg.auto_checkin.app_times.insert(key.clone(), (h, m));
            }
            cfg.apps.insert(key.clone(), ov);
        }
    }

    Ok(cfg)
}

/// 界面设置覆盖文件（保存在状态目录，覆盖配置文件中的自动打卡设置）。
pub fn ui_settings_path(state_dir: &Path) -> PathBuf {
    state_dir.join("ui_settings.json")
}

/// 读取界面设置覆盖；文件不存在或损坏时返回 `None`（回退到配置文件 / 默认值）。
pub fn load_ui_settings(state_dir: &Path) -> Option<AutoCheckinConfig> {
    let path = ui_settings_path(state_dir);
    let text = std::fs::read_to_string(&path).ok()?;
    match parse(&text) {
        Ok(cfg) => Some(cfg.auto_checkin),
        Err(e) => {
            crate::log::warn(
                "config",
                &format!("忽略损坏的界面设置 {}: {e}", path.display()),
            );
            None
        }
    }
}

/// 原子写入界面设置（临时文件 + rename），供设置面板保存每日自动打卡选项。
pub fn save_ui_settings(state_dir: &Path, auto: &AutoCheckinConfig) -> Result<(), String> {
    auto.validate()?;
    std::fs::create_dir_all(state_dir)
        .map_err(|e| format!("创建状态目录失败 {}: {e}", state_dir.display()))?;
    let mut value = serde_json::json!({
        "auto_checkin": auto.enabled,
        "auto_checkin_time": auto.time_label(),
        "auto_checkin_on_start": auto.on_start,
        "auto_checkin_relaunch_running": auto.relaunch_running,
        "auto_checkin_keep_cdp": auto.keep_cdp,
    });
    if !auto.app_times.is_empty() {
        let mut times = serde_json::Map::new();
        for (key, (hour, minute)) in &auto.app_times {
            times.insert(
                key.clone(),
                Value::String(format!("{hour:02}:{minute:02}")),
            );
        }
        value["auto_checkin_app_times"] = Value::Object(times);
    }
    let text =
        serde_json::to_string_pretty(&value).map_err(|e| format!("序列化界面设置失败: {e}"))?;
    let path = ui_settings_path(state_dir);
    let tmp = state_dir.join(format!(".ui_settings.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| format!("写入界面设置失败: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存界面设置失败: {e}")
    })
}

fn parse_hhmm(text: &str) -> Result<(u32, u32), String> {
    let (h, m) = text
        .trim()
        .split_once(':')
        .ok_or_else(|| format!("auto_checkin_time 格式应为 HH:MM: {text}"))?;
    let hour: u32 = h
        .parse()
        .map_err(|_| format!("auto_checkin_time 小时非法: {text}"))?;
    let minute: u32 = m
        .parse()
        .map_err(|_| format!("auto_checkin_time 分钟非法: {text}"))?;
    if hour > 23 || minute > 59 {
        return Err(format!("auto_checkin_time 超出范围（00:00-23:59）: {text}"));
    }
    Ok((hour, minute))
}

fn read_u64(value: Option<&Value>, name: &str, out: &mut u64) -> Result<(), String> {
    if let Some(v) = value {
        *out = v
            .as_u64()
            .ok_or_else(|| format!("配置项 {name} 必须是非负整数"))?;
    }
    Ok(())
}

/// 将配置覆盖应用到默认应用规格。
pub fn apply_overrides(specs: &mut [AppSpec], config: &Config) {
    for spec in specs.iter_mut() {
        if let Some(ov) = config.apps.get(&spec.key) {
            if let Some(p) = &ov.app_path {
                spec.app_path = p.clone();
            }
            if let Some(p) = &ov.binary_path {
                spec.binary_path = p.clone();
            }
            if let Some(p) = ov.port {
                spec.port = p;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_defaults_when_empty_object() {
        let cfg = parse("{}").unwrap();
        assert_eq!(cfg.timeouts.max_concurrency, 3);
        assert_eq!(cfg.timeouts.wait_ready_ms, 25_000);
        assert!(cfg.apps.is_empty());
        assert!(cfg.auto_discover);
        assert!(cfg.scan_dirs.is_empty());
        assert!(cfg.auto_checkin.enabled);
        assert_eq!(cfg.auto_checkin.time_label(), "10:00");
        assert!(cfg.auto_checkin.app_times.is_empty());
        assert!(cfg.auto_checkin.on_start);
        assert!(cfg.auto_checkin.relaunch_running);
        assert!(!cfg.auto_checkin.keep_cdp);
    }

    #[test]
    fn parse_auto_checkin_options() {
        let cfg = parse(
            r#"{"auto_checkin": false, "auto_checkin_time": "08:30", "auto_checkin_on_start": false}"#,
        )
        .unwrap();
        assert!(!cfg.auto_checkin.enabled);
        assert_eq!((cfg.auto_checkin.hour, cfg.auto_checkin.minute), (8, 30));
        assert_eq!(cfg.auto_checkin.time_label(), "08:30");
        assert!(!cfg.auto_checkin.on_start);
        assert!(parse(r#"{"auto_checkin_time": "24:00"}"#).is_err());
        assert!(parse(r#"{"auto_checkin_time": "8:60"}"#).is_err());
        assert!(parse(r#"{"auto_checkin_time": "bad"}"#).is_err());
        assert!(parse(r#"{"auto_checkin": "yes"}"#).is_err());
        let cfg = parse(r#"{"auto_checkin_relaunch_running": false}"#).unwrap();
        assert!(!cfg.auto_checkin.relaunch_running);
        assert!(parse(r#"{"auto_checkin_relaunch_running": "no"}"#).is_err());
        let cfg = parse(r#"{"auto_checkin_keep_cdp": true}"#).unwrap();
        assert!(cfg.auto_checkin.keep_cdp);
        assert!(parse(r#"{"auto_checkin_keep_cdp": "yes"}"#).is_err());
    }

    #[test]
    fn parse_per_app_auto_checkin_times() {
        let cfg = parse(
            r#"{
              "auto_checkin_time": "10:00",
              "auto_checkin_app_times": {"workbuddy": "10:05", "trae_cn": "10:15"},
              "apps": {
                "qoder_cn": {"auto_checkin_time": "10:25"},
                "qoder_intl": {"app_path": "/Applications/Qoder.app"}
              }
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.auto_checkin.time_for("workbuddy"), (10, 5));
        assert_eq!(cfg.auto_checkin.time_for("trae_cn"), (10, 15));
        assert_eq!(cfg.auto_checkin.time_for("qoder_cn"), (10, 25));
        // 未单独设置的应用跟随全局时间。
        assert_eq!(cfg.auto_checkin.time_for("workbuddy_intl"), (10, 0));
        assert!(cfg.auto_checkin.has_custom_time("workbuddy"));
        assert!(!cfg.auto_checkin.has_custom_time("workbuddy_intl"));
        assert_eq!(cfg.auto_checkin.time_label_for("trae_cn"), "10:15");
        assert_eq!(cfg.auto_checkin.time_label_for("qoder_intl"), "10:00");
        // apps 中的 auto_checkin_time 覆盖 auto_checkin_app_times 中的同名项。
        let cfg = parse(
            r#"{
              "auto_checkin_app_times": {"workbuddy": "10:05"},
              "apps": {"workbuddy": {"auto_checkin_time": "10:30"}}
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.auto_checkin.time_for("workbuddy"), (10, 30));

        // 非法时间被拒绝并指出具体配置项。
        assert!(parse(r#"{"auto_checkin_app_times": {"workbuddy": "25:00"}}"#)
            .unwrap_err()
            .contains("auto_checkin_app_times.workbuddy"));
        assert!(parse(r#"{"auto_checkin_app_times": {"workbuddy": 1005}}"#).is_err());
        assert!(parse(r#"{"auto_checkin_app_times": ["10:05"]}"#).is_err());
        assert!(parse(r#"{"apps": {"workbuddy": {"auto_checkin_time": "10:99"}}}"#)
            .unwrap_err()
            .contains("apps.workbuddy.auto_checkin_time"));
    }

    #[test]
    fn parse_discovery_options() {
        let cfg = parse(
            r#"{"auto_discover": false, "scan_dirs": ["/Volumes/T9/Applications", "~/Apps"]}"#,
        )
        .unwrap();
        assert!(!cfg.auto_discover);
        assert_eq!(cfg.scan_dirs.len(), 2);
        assert_eq!(cfg.scan_dirs[0], "/Volumes/T9/Applications");
        assert!(parse(r#"{"auto_discover": "yes"}"#).is_err());
        assert!(parse(r#"{"scan_dirs": "/Applications"}"#).is_err());
        assert!(parse(r#"{"scan_dirs": [1]}"#).is_err());
    }

    #[test]
    fn parse_full_config() {
        let cfg = parse(
            r#"{
              "state_dir": "/tmp/state",
              "global_timeout_secs": 60,
              "max_concurrency": 2,
              "cdp_call_timeout_ms": 8000,
              "apps": {
                "workbuddy": {
                  "app_path": "/Applications/WB.app",
                  "binary_path": "/Applications/WB.app/Contents/MacOS/Electron",
                  "port": 20000
                }
              }
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.state_dir.as_deref(), Some("/tmp/state"));
        assert_eq!(cfg.timeouts.global_timeout_secs, 60);
        assert_eq!(cfg.timeouts.max_concurrency, 2);
        assert_eq!(cfg.timeouts.cdp_call_timeout_ms, 8000);
        let ov = cfg.apps.get("workbuddy").unwrap();
        assert_eq!(ov.port, Some(20000));
        assert_eq!(ov.app_path.as_deref(), Some("/Applications/WB.app"));
    }

    #[test]
    fn reject_invalid_port() {
        let err = parse(r#"{"apps":{"workbuddy":{"port":0}}}"#).unwrap_err();
        assert!(err.contains("端口范围"));
    }

    #[test]
    fn ui_settings_roundtrip_and_validation() {
        let dir = std::env::temp_dir().join(format!(
            "agent-checkin-config-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert!(load_ui_settings(&dir).is_none());
        let mut app_times = BTreeMap::new();
        app_times.insert("workbuddy".to_string(), (10, 5));
        app_times.insert("trae_cn".to_string(), (10, 15));
        let custom = AutoCheckinConfig {
            enabled: false,
            hour: 8,
            minute: 30,
            on_start: false,
            app_times: app_times.clone(),
            relaunch_running: false,
            keep_cdp: true,
        };
        save_ui_settings(&dir, &custom).unwrap();
        assert_eq!(load_ui_settings(&dir), Some(custom.clone()));
        assert!(ui_settings_path(&dir).exists());
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(ui_settings_path(&dir)).unwrap())
                .unwrap();
        assert_eq!(saved["auto_checkin_app_times"]["workbuddy"], serde_json::json!("10:05"));
        assert_eq!(saved["auto_checkin_app_times"]["trae_cn"], serde_json::json!("10:15"));
        assert_eq!(saved["auto_checkin_relaunch_running"], serde_json::json!(false));
        assert_eq!(saved["auto_checkin_keep_cdp"], serde_json::json!(true));

        // 损坏的文件被忽略，回退到 None。
        std::fs::write(ui_settings_path(&dir), "{not json").unwrap();
        assert!(load_ui_settings(&dir).is_none());

        // 越界时间被拒绝且不覆盖已有文件（全局与应用级均校验）。
        let bad = AutoCheckinConfig {
            enabled: true,
            hour: 24,
            minute: 0,
            on_start: true,
            app_times: BTreeMap::new(),
            relaunch_running: true,
            keep_cdp: false,
        };
        let err = save_ui_settings(&dir, &bad).unwrap_err();
        assert!(err.contains("超出范围"), "err: {err}");
        let mut bad_app = custom.clone();
        bad_app.app_times.insert("trae_cn".into(), (10, 60));
        let err = save_ui_settings(&dir, &bad_app).unwrap_err();
        assert!(err.contains("trae_cn") && err.contains("超出范围"), "err: {err}");
        assert!(bad_app.validate().is_err());
        assert!(custom.validate().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reject_zero_concurrency() {
        let err = parse(r#"{"max_concurrency":0}"#).unwrap_err();
        assert!(err.contains("max_concurrency"));
    }
}
