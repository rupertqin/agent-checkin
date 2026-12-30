//! agent-checkin：macOS 轻量每日签到工具。
//! 分层：入口（main/lib）→ 编排（orchestrator）→ 领域（model/strategy）→ 适配器（cdp/sys/state）。

pub mod cdp;
pub mod config;
pub mod discovery;
pub mod log;
pub mod model;
pub mod orchestrator;
pub mod present;
pub mod registry;
pub mod service;
pub mod state;
pub mod strategy;
pub mod sys;
pub mod timeutil;

use std::path::PathBuf;

use crate::service::{RunRequest, Service};
use crate::sys::SystemOps;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CliArgs {
    pub force: bool,
    pub app: Option<String>,
    pub config: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub max_concurrency: Option<usize>,
    /// `--app-path <key>=<path>`：手动指定并持久化应用路径。
    pub app_paths: Vec<(String, PathBuf)>,
    /// `--reset-app-path <key>`：清除手动指定的路径，恢复自动检测。
    pub reset_app_paths: Vec<String>,
    /// `--list-apps`：列出应用解析结果（路径与来源）。
    pub list_apps: bool,
    /// `--relaunch-running`：确认允许退出并重启正在运行但未开 CDP 端口的客户端后再打卡。
    pub relaunch_running: bool,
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
            "--app-path" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "--app-path 需要 <key>=<path>".to_string())?;
                let (key, path) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--app-path 格式应为 <key>=<path>: {v}"))?;
                if key.trim().is_empty() || path.trim().is_empty() {
                    return Err(format!("--app-path 格式应为 <key>=<path>: {v}"));
                }
                parsed.app_paths.push((key.trim().to_string(), PathBuf::from(path.trim())));
            }
            "--reset-app-path" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "--reset-app-path 需要应用 key".to_string())?;
                parsed.reset_app_paths.push(v.clone());
            }
            "--list-apps" => parsed.list_apps = true,
            "--relaunch-running" => parsed.relaunch_running = true,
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
           --list-apps              列出应用自动发现结果（路径、安装状态与来源）\n\
           --relaunch-running       确认允许退出并重启已打开（未开 CDP 端口）的客户端后再打卡；不加则跳过这些应用\n\
           --app-path <key>=<path>  手动指定应用路径并保存（可重复；优先于配置与自动扫描）\n\
           --reset-app-path <key>   清除手动指定的路径，恢复自动检测（可重复）\n\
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

    let mut service = match Service::open(
        cli.config.as_deref(),
        cli.state_dir.as_deref(),
        cli.max_concurrency,
    ) {
        Ok(s) => s,
        Err(e) => {
            log::error("config", &e);
            return 2;
        }
    };

    for (key, path) in &cli.app_paths {
        if let Err(e) = service.set_app_path(key, path) {
            log::error("cli", &e);
            return 2;
        }
    }
    for key in &cli.reset_app_paths {
        if let Err(e) = service.reset_app_path(key) {
            log::error("cli", &e);
            return 2;
        }
    }

    if cli.list_apps {
        for app in service.apps() {
            let state = if app.installed { "已找到" } else { "未找到" };
            println!(
                "{:<16} {:<14} {:<6} [{}] {}",
                app.key,
                app.name,
                state,
                app.source.label(),
                app.app_path
            );
        }
        return 0;
    }

    // 需要执行的应用 key：默认全部（或 --app 指定的单个），并先按统一边界过滤
    // （未到各自打卡时间、本周期已成功且未 --force、未安装的应用不执行也不退出）。
    // 客户端已打开且未开 CDP 端口时，未加 --relaunch-running 则跳过这些应用，不写入失败记录。
    let requested_keys: Vec<String> = match &cli.app {
        Some(key) => vec![key.clone()],
        None => service.apps().into_iter().map(|a| a.key).collect(),
    };
    let target_keys = service.due_keys(&requested_keys, cli.force);
    let needs_confirm = if cli.relaunch_running {
        Vec::new()
    } else {
        service.running_without_cdp(&target_keys, cli.force)
    };
    let run_keys: Vec<String> = target_keys
        .iter()
        .filter(|k| !needs_confirm.iter().any(|n| n == *k))
        .cloned()
        .collect();
    if !needs_confirm.is_empty() {
        println!(
            "已跳过客户端已打开的应用（需退出后才能打卡；确认退出并重启可加 --relaunch-running）：{}",
            needs_confirm.join("、")
        );
        sys::RealSystemOps.notify(
            "AI 客户端每日签到",
            &format!(
                "已跳过 {} 个已打开的应用：{}",
                needs_confirm.len(),
                needs_confirm.join("、")
            ),
        );
    }
    if run_keys.is_empty() {
        return 0;
    }
    let report = service.run(
        &RunRequest {
            force: cli.force,
            app: None,
            apps: Some(run_keys),
            allow_relaunch: cli.relaunch_running,
        },
        &|_| {},
    );

    let messages: Vec<String> = report
        .results
        .iter()
        .map(|r| format!("{}: {}", r.name, present::render(&r.outcome)))
        .collect();
    if !messages.is_empty() {
        sys::RealSystemOps.notify("AI 客户端每日签到", &messages.join("\n"));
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
            "--relaunch-running",
        ]))
        .unwrap();
        assert_eq!(parsed.state_dir, Some(PathBuf::from("/tmp/state")));
        assert_eq!(parsed.config, Some(PathBuf::from("/tmp/c.json")));
        assert_eq!(parsed.max_concurrency, Some(5));
        assert!(parsed.relaunch_running);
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
        assert!(parse_args(&args(&["--app-path"])).is_err());
        assert!(parse_args(&args(&["--app-path", "workbuddy"])).is_err());
        assert!(parse_args(&args(&["--app-path", "=x"])).is_err());
        assert!(parse_args(&args(&["--reset-app-path"])).is_err());
    }

    #[test]
    fn parse_app_path_and_list_flags() {
        let parsed = parse_args(&args(&[
            "--list-apps",
            "--app-path",
            "workbuddy=/Applications/WorkBuddy.app",
            "--app-path",
            "qoder_cn=/Applications/Qoder CN.app",
            "--reset-app-path",
            "trae_cn",
        ]))
        .unwrap();
        assert!(parsed.list_apps);
        assert_eq!(parsed.app_paths.len(), 2);
        assert_eq!(parsed.app_paths[0].0, "workbuddy");
        assert_eq!(
            parsed.app_paths[0].1,
            PathBuf::from("/Applications/WorkBuddy.app")
        );
        assert_eq!(parsed.reset_app_paths, vec!["trae_cn".to_string()]);
    }
}
