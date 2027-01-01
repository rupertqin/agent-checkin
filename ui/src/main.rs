//! agent-checkin-ui：基于 CPUI 的独立桌面操作界面。
//! 只通过 `agent_checkin::service` 门面调用主项目能力，可单独构建、测试与运行。

mod app;
mod backend;
#[cfg(target_os = "macos")]
mod macos_menu;

use std::path::PathBuf;
use std::sync::Arc;

use crate::app::{main_options, CheckinApp};
use crate::backend::{Backend, CoreBackend, DemoBackend};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct UiArgs {
    pub config: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub max_concurrency: Option<usize>,
    pub demo: bool,
    pub settings: bool,
    pub help: bool,
}

pub fn parse_args(args: &[String]) -> Result<UiArgs, String> {
    let mut parsed = UiArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| "--config 需要文件路径".to_string())?;
                parsed.config = Some(PathBuf::from(v));
            }
            "--state-dir" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "--state-dir 需要目录路径".to_string())?;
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
            "--demo" => parsed.demo = true,
            "--settings" => parsed.settings = true,
            "-h" | "--help" => parsed.help = true,
            other => return Err(format!("未知参数: {other}")),
        }
        i += 1;
    }
    Ok(parsed)
}

pub fn print_help() {
    println!(
        "agent-checkin-ui - agent-checkin 的 CPUI 桌面操作界面\n\
         \n\
         用法: agent-checkin-ui [选项]\n\
         \n\
         选项:\n\
           --config <path>          指定 JSON 配置文件（同 CLI）\n\
           --state-dir <path>       指定状态目录（同 CLI；默认解析顺序与 CLI 一致）\n\
           --max-concurrency <n>    并发执行的应用数量（覆盖配置）\n\
           --demo                   演示模式：使用内存模拟数据，不启动客户端、不写状态\n\
           --settings               启动时直接打开设置面板\n\
           -h, --help               显示帮助\n\
         \n\
         快捷键:\n\
           ⌘,        打开设置面板\n\
           ⌘↩        全部签到\n\
           ⌘R        刷新状态\n\
           ⇧⌘R       重新扫描应用目录\n\
           ⌘Q        退出\n\
         \n\
         示例:\n\
           在项目根目录: cargo run --manifest-path ui/Cargo.toml -- --state-dir ./logs\n\
           在 ui 目录:   cargo run -- --state-dir ../logs\n\
           仅调试界面:   cargo run -- --demo"
    );
}

fn main() {
    agent_checkin::log::init();
    agent_checkin::log::info(
        "ui",
        &format!(
            "界面进程启动 pid={} exe={}",
            std::process::id(),
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        ),
    );
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&raw) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("参数错误：{e}\n");
            print_help();
            std::process::exit(2);
        }
    };
    if args.help {
        print_help();
        return;
    }

    let backend: Arc<dyn Backend> = if args.demo {
        Arc::new(DemoBackend::new())
    } else {
        match CoreBackend::open(
            args.config.as_deref(),
            args.state_dir.as_deref(),
            args.max_concurrency,
        ) {
            Ok(b) => Arc::new(b),
            Err(e) => {
                eprintln!("无法启动界面：{e}");
                std::process::exit(2);
            }
        }
    };

    let app = CheckinApp::new(backend, args.demo);
    let app = if args.settings {
        app.open_settings_on_start()
    } else {
        app
    };
    // 菜单栏为 macOS 系统菜单（NSApplication.mainMenu）+ 右侧状态项，快捷键由系统菜单项自带。
    let options = main_options();
    if let Err(e) = cpui::run(options, app) {
        agent_checkin::log::error("ui", &format!("界面运行失败: {e}"));
        eprintln!("界面运行失败：{e}");
        std::process::exit(1);
    }
    agent_checkin::log::info("ui", "界面事件循环正常结束");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_supported_flags() {
        let parsed = parse_args(&args(&[
            "--config",
            "/tmp/c.json",
            "--state-dir",
            "/tmp/state",
            "--max-concurrency",
            "2",
            "--demo",
            "--settings",
        ]))
        .unwrap();
        assert_eq!(parsed.config, Some(PathBuf::from("/tmp/c.json")));
        assert_eq!(parsed.state_dir, Some(PathBuf::from("/tmp/state")));
        assert_eq!(parsed.max_concurrency, Some(2));
        assert!(parsed.demo);
        assert!(parsed.settings);
    }

    #[test]
    fn rejects_unknown_and_invalid_flags() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--state-dir"])).is_err());
        assert!(parse_args(&args(&["--max-concurrency", "0"])).is_err());
        assert!(parse_args(&args(&["--max-concurrency", "x"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().help);
    }
}
