//! 配置加载：默认值内置，可选 JSON 配置文件覆盖状态目录、超时与各应用路径/端口。

use std::collections::HashMap;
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

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub state_dir: Option<String>,
    pub timeouts: Timeouts,
    pub apps: HashMap<String, AppOverride>,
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
            cfg.apps.insert(key.clone(), ov);
        }
    }

    Ok(cfg)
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
    fn reject_zero_concurrency() {
        let err = parse(r#"{"max_concurrency":0}"#).unwrap_err();
        assert!(err.contains("max_concurrency"));
    }
}
