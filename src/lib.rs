//! agent-checkin：macOS 轻量每日签到工具。
//! 分层：入口（main/lib）→ 编排（orchestrator）→ 领域（model/strategy）→ 适配器（cdp/sys/state）。

pub mod cdp;
pub mod config;
pub mod log;
pub mod model;
pub mod orchestrator;
pub mod present;
pub mod registry;
pub mod state;
pub mod strategy;
pub mod sys;
pub mod timeutil;

use std::path::PathBuf;

use crate::state::{resolve_state_dir, FileStateStore};
use crate::sys::{RealSystemOps, SystemOps};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CliArgs {
    pub force: bool,
    pub app: Option<String>,
    pub config: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub max_concurrency: Option<usize>,
    pub help: bool,
}

pub fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut parsed = CliArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--force" => parsed.force = true,
            "-h" | "--help" => parsed.help = true,
            "--app" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| "--app 需要应用 key".to_string())?;
                parsed.app = Some(v.clone());
            }
            "--config" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| "--config 需要文件路径".to_string())?;
                parsed.config = Some(PathBuf::from(v));
            }
            "--state-dir" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| "--state-dir 需要目录路径".to_string())?;
                parsed.state_dir = Some(PathBuf::from(v));
            }
            "--max-concurrency" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "--max-concurrency 需要正整数".to_string())?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("--max-concurrency 非法: {v}"))?;
                if n == 0 {
                    return Err("--max-concurrency 必须大于 0".into());
                }
                parsed.max_concurrency = Some(n);
            }
            other => {
                log::warn("cli", &format!("忽略未知参数: {other}"));
            }
        }
        i += 1;
    }
    Ok(parsed)
}

pub fn print_help() {
    println!(
        "agent-checkin - macOS 每日签到工具\n\
         \n\
         用法: agent-checkin [选项]\n\
         \n\
         选项:\n\
           --force                  忽略今日缓存，强制重新签到\n\
           --app <key>              仅执行指定应用（workbuddy / workbuddy_intl / trae_cn / qoder_cn / qoder_intl）\n\
           --config <path>          指定 JSON 配置文件\n\
           --state-dir <path>       指定状态目录（默认 $AGENT_CHECKIN_HOME 或应用支持目录）\n\
           --max-concurrency <n>    并发执行的应用数量（默认 3）\n\
           -h, --help               显示帮助\n\
         \n\
         环境变量:\n\
           AGENT_CHECKIN_HOME       状态目录\n\
           AGENT_CHECKIN_CONFIG     配置文件路径\n\
           AGENT_CHECKIN_LOG        error | warn | info | debug（默认 info）"
    );
}

pub fn run_cli(args: &[String]) -> i32 {
    let cli = match parse_args(args) {
        Ok(c) => c,
        Err(e) => {
            log::error("cli", &e);
            return 2;
        }
    };
    if cli.help {
        print_help();
        return 0;
    }

    let mut cfg = match config::load(cli.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            log::error("config", &e);
            return 2;
        }
    };
    if let Some(n) = cli.max_concurrency {
        cfg.timeouts.max_concurrency = n;
    }

    let state_dir = resolve_state_dir(cli.state_dir.as_deref(), cfg.state_dir.as_deref());
    log::debug("main", &format!("状态目录: {}", state_dir.display()));
    let store = FileStateStore::new(state_dir);
    let entries = registry::build_entries(&cfg);
    let ops = RealSystemOps;
    let backend = cdp::RealCdpBackend;

    let results = orchestrator::run_all(
        &entries,
        cli.force,
        cli.app.as_deref(),
        &ops,
        &backend,
        &store,
        &cfg.timeouts,
    );

    let messages: Vec<String> = results
        .iter()
        .map(|r| format!("{}: {}", r.name, present::render(&r.outcome)))
        .collect();
    if !messages.is_empty() {
        ops.notify("AI 客户端每日签到", &messages.join("\n"));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_legacy_flags() {
        let parsed = parse_args(&args(&["--force", "--app", "workbuddy"])).unwrap();
        assert!(parsed.force);
        assert_eq!(parsed.app.as_deref(), Some("workbuddy"));
    }

    #[test]
    fn parse_new_flags() {
        let parsed = parse_args(&args(&[
            "--state-dir",
            "/tmp/state",
            "--config",
            "/tmp/c.json",
            "--max-concurrency",
            "5",
        ]))
        .unwrap();
        assert_eq!(parsed.state_dir, Some(PathBuf::from("/tmp/state")));
        assert_eq!(parsed.config, Some(PathBuf::from("/tmp/c.json")));
        assert_eq!(parsed.max_concurrency, Some(5));
    }

    #[test]
    fn unknown_flag_is_ignored_like_before() {
        let parsed = parse_args(&args(&["--something", "value"])).unwrap();
        assert_eq!(parsed, CliArgs::default());
    }

    #[test]
    fn missing_value_is_error() {
        assert!(parse_args(&args(&["--app"])).is_err());
        assert!(parse_args(&args(&["--max-concurrency", "0"])).is_err());
        assert!(parse_args(&args(&["--max-concurrency", "abc"])).is_err());
    }
}
