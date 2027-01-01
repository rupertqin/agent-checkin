//! 系统适配层：封装 macOS 进程/通知/端口操作，通过 `SystemOps` trait 与编排层解耦。
//! 不再依赖 cdp 协议层。

use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

pub trait SystemOps: Send + Sync {
    fn app_exists(&self, app_path: &str) -> bool;
    fn is_running(&self, binary_path: &str) -> bool;
    fn launch_with_cdp(&self, app_path: &str, port: u16) -> Result<(), String>;
    /// 清理按 CDP 端口定位的临时客户端进程：SIGTERM → 等待退出 → 超时 SIGKILL → 校验端口与进程已消失。
    /// 返回是否已确认清理干净。
    fn quit_by_port(&self, port: u16) -> bool;
    fn notify(&self, title: &str, message: &str);
    fn port_in_use(&self, port: u16) -> bool;
    fn free_port(&self) -> Option<u16>;

    /// 退出已运行但未开 CDP 端口的客户端：先发送 SIGTERM，超时后再强制结束。
    /// 返回进程是否已全部退出；默认实现不支持，返回 `false`。
    fn quit_running(&self, binary_path: &str) -> bool {
        let _ = binary_path;
        false
    }

    /// 以正常方式（不启用 CDP）重新打开客户端，用于恢复用户原先已打开的客户端。
    fn open_app(&self, app_path: &str) -> Result<(), String> {
        let _ = app_path;
        Ok(())
    }

    /// 使用 Bearer token 请求官方 HTTPS JSON 接口，返回响应体；
    /// 仅允许 `*.workbuddy.cn`，token 通过 stdin 配置传入而非命令行参数，避免进程列表泄露。
    fn http_json(
        &self,
        _method: &str,
        _url: &str,
        _token: &str,
        _body: Option<&str>,
    ) -> Result<String, String> {
        Err("当前环境不支持 HTTP 请求".into())
    }
}

pub struct RealSystemOps;

impl SystemOps for RealSystemOps {
    /// 后台不激活窗口地以指定 CDP 端口启动 Electron 应用（`-n` 强制新实例，
    /// 避免目标应用的常驻守护进程/单实例锁导致 `--args` 被现有实例忽略）。
    /// `--remote-allow-origins` 收紧为本地回环与 devtools，不再使用通配符。
    fn launch_with_cdp(&self, app_path: &str, port: u16) -> Result<(), String> {
        let origins =
            format!("http://127.0.0.1:{port},http://localhost:{port},devtools://devtools");
        let status = Command::new("open")
            .args([
                "-nga",
                app_path,
                "--args",
                &format!("--remote-debugging-port={port}"),
                &format!("--remote-allow-origins={origins}"),
            ])
            .status()
            .map_err(|e| format!("执行 open 失败: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("open 退出码异常: {status}"))
        }
    }

    /// 判断应用是否在运行（按可执行文件路径精确匹配，避免误伤其他 Electron 进程）。
    fn is_running(&self, binary_path: &str) -> bool {
        let Some(out) = process_list_with_pids() else {
            return false;
        };
        out.lines()
            .filter_map(split_pid_command)
            .any(|(_, command)| command.contains(binary_path))
    }

    /// 清理本次临时拉起的应用：按 CDP 端口定位监听 PID 逐个发送 SIGTERM，等待进程退出，
    /// 超时后对残留进程 SIGKILL，最后确认端口与进程均已消失。返回是否清理成功。
    fn quit_by_port(&self, port: u16) -> bool {
        let Some(mut pids) = lsof_listen_pids(port) else {
            crate::log::warn(
                "sys",
                &format!("lsof 不可用，无法定位端口 {port} 上的临时客户端进程"),
            );
            return false;
        };
        if pids.is_empty() {
            return true;
        }
        for pid in &pids {
            if let Err(e) = Command::new("kill").args(["-TERM", pid]).status() {
                crate::log::warn("sys", &format!("向 PID {pid} 发送 SIGTERM 失败: {e}"));
            }
        }
        if wait_until_pids_gone(&pids, Duration::from_secs(5))
            && lsof_listen_pids(port).map_or(false, |p| p.is_empty())
        {
            return true;
        }
        // 超时未退出：对仍存活的 PID 与端口上残留的监听进程强制结束。
        let mut remaining: Vec<String> = pids.iter().filter(|pid| pid_alive(pid)).cloned().collect();
        if let Some(current) = lsof_listen_pids(port) {
            for pid in current {
                if !remaining.contains(&pid) {
                    remaining.push(pid);
                }
            }
        }
        crate::log::warn(
            "sys",
            &format!(
                "临时客户端未在 5 秒内退出，强制结束残留进程（端口 {port}）: {}",
                remaining.join(", ")
            ),
        );
        for pid in &remaining {
            let _ = Command::new("kill").args(["-KILL", pid]).status();
        }
        pids = remaining;
        let gone = wait_until_pids_gone(&pids, Duration::from_secs(2));
        let port_free = lsof_listen_pids(port).map_or(false, |p| p.is_empty());
        gone && port_free
    }

    /// 发送 macOS 系统通知。
    fn notify(&self, title: &str, message: &str) {
        let safe_title = title.replace('"', "'");
        let safe_msg = message.replace('"', "'").replace('\n', " ");
        let script = format!("display notification \"{safe_msg}\" with title \"{safe_title}\"");
        let _ = Command::new("osascript").args(["-e", &script]).status();
    }

    fn app_exists(&self, app_path: &str) -> bool {
        Path::new(app_path).exists()
    }

    fn port_in_use(&self, port: u16) -> bool {
        TcpListener::bind(("127.0.0.1", port)).is_err()
    }

    fn free_port(&self) -> Option<u16> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
        listener.local_addr().ok().map(|a| a.port())
    }

    /// 退出已运行的客户端：按可执行文件路径定位主进程与子进程，先 SIGTERM 并等待退出，
    /// 超时后对残留进程 SIGKILL，最后确认进程是否已全部消失。
    fn quit_running(&self, binary_path: &str) -> bool {
        let pids = pids_matching(binary_path);
        if pids.is_empty() {
            return true;
        }
        for pid in &pids {
            let _ = Command::new("kill").args(["-TERM", pid]).status();
        }
        if wait_until_stopped(binary_path, Duration::from_secs(6)) {
            return true;
        }
        crate::log::warn(
            "sys",
            &format!("客户端未在 6 秒内退出，强制结束残留进程: {binary_path}"),
        );
        for pid in pids_matching(binary_path) {
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
        }
        wait_until_stopped(binary_path, Duration::from_secs(2))
    }

    /// 以正常方式重新打开客户端（不带调试端口），尽量不抢占前台焦点。
    fn open_app(&self, app_path: &str) -> Result<(), String> {
        let status = Command::new("open")
            .args(["-g", app_path])
            .status()
            .map_err(|e| format!("执行 open 失败: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("open 退出码异常: {status}"))
        }
    }

    fn http_json(
        &self,
        method: &str,
        url: &str,
        token: &str,
        body: Option<&str>,
    ) -> Result<String, String> {
        let method = method.to_ascii_uppercase();
        if !matches!(method.as_str(), "GET" | "POST") {
            return Err(format!("不支持的 HTTP 方法: {method}"));
        }
        if !url.starts_with("https://www.workbuddy.cn/")
            && !url.starts_with("https://workbuddy.cn/")
        {
            return Err("仅允许请求 workbuddy.cn 官方接口".into());
        }
        if token.trim().is_empty() {
            return Err("登录态为空".into());
        }
        if token.contains('"') || token.contains('\n') || token.contains('\r') {
            return Err("登录态格式异常".into());
        }
        // 通过 curl --config - 从 stdin 传入鉴权头，避免 token 出现在 ps 命令行中。
        let config = format!(
            "header = \"Authorization: Bearer {token}\"\nheader = \"Accept: application/json\"\nheader = \"Content-Type: application/json\"\nheader = \"X-Product-Code: workbuddy\"\n\n"
        );
        let mut args = vec![
            "-sS".to_string(),
            "--max-time".to_string(),
            "12".to_string(),
            "-X".to_string(),
            method,
            "--config".to_string(),
            "-".to_string(),
        ];
        if let Some(body) = body {
            args.push("--data".to_string());
            args.push(body.to_string());
        }
        args.push(url.to_string());
        let mut child = Command::new("/usr/bin/curl")
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("启动 curl 失败: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(config.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("等待 curl 失败: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "curl 请求失败: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// 列出全部进程的 `PID 命令行`，优先 `pgrep -fl`（沙箱下更可用），失败时回退 `ps`。
fn process_list_with_pids() -> Option<String> {
    if let Ok(out) = Command::new("pgrep").args(["-fl", "."]).output() {
        if out.status.success() {
            return Some(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    let out = Command::new("ps").args(["-axo", "pid=,command="]).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 拆分 `PID 命令行` 行，兼容 `pgrep -fl` 与 `ps -axo pid=,command=`。
fn split_pid_command(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start();
    let (pid, command) = line.split_once(char::is_whitespace)?;
    (!pid.is_empty()).then_some((pid.trim(), command.trim_start()))
}

/// 找出命令行以 `binary_path` 开头的进程 PID（客户端主进程及其同可执行文件的子进程）。
fn pids_matching(binary_path: &str) -> Vec<String> {
    let Some(out) = process_list_with_pids() else {
        return Vec::new();
    };
    out.lines()
        .filter_map(split_pid_command)
        .filter(|(_, command)| command.starts_with(binary_path))
        .map(|(pid, _)| pid.to_string())
        .collect()
}

fn wait_until_stopped(binary_path: &str, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !RealSystemOps.is_running(binary_path) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// 列出监听指定端口的 PID。返回 `None` 表示探测本身失败（`lsof` 不可用或异常退出），
/// 返回 `Some(空)` 表示端口上确实没有监听进程。
fn lsof_listen_pids(port: u16) -> Option<Vec<String>> {
    let spec = format!("-iTCP:{port}");
    let out = Command::new("lsof")
        .args(["-nP", "-t", &spec, "-sTCP:LISTEN"])
        .output()
        .ok()?;
    // lsof：0 表示有匹配，1 表示无匹配（命令本身可用）；其他退出码视为探测失败。
    if !out.status.success() && out.status.code() != Some(1) {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// 进程是否仍然存活（僵尸进程视为已退出，避免未被及时回收的僵尸导致误判清理失败）。
fn pid_alive(pid: &str) -> bool {
    match Command::new("ps").args(["-o", "stat=", "-p", pid]).output() {
        Ok(o) if o.status.success() => {
            let stat = String::from_utf8_lossy(&o.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        }
        _ => Command::new("kill")
            .args(["-0", pid])
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
    }
}

fn wait_until_pids_gone(pids: &[String], timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if pids.iter().all(|pid| !pid_alive(pid)) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_port_is_bindable() {
        let ops = RealSystemOps;
        let port = ops.free_port().unwrap();
        assert!(port > 0);
        assert!(!ops.port_in_use(port));
    }

    #[test]
    fn parses_pid_and_command_from_pgrep_and_ps() {
        assert_eq!(
            split_pid_command("  99603 /Applications/Qoder CN.app/Contents/MacOS/Qoder CN"),
            Some(("99603", "/Applications/Qoder CN.app/Contents/MacOS/Qoder CN"))
        );
        assert_eq!(
            split_pid_command("  128 /Applications/Qoder CN.app/Contents/MacOS/Qoder CN --arg"),
            Some(("128", "/Applications/Qoder CN.app/Contents/MacOS/Qoder CN --arg"))
        );
        assert_eq!(split_pid_command(""), None);
    }

    #[test]
    fn pid_alive_detects_current_and_missing_process() {
        assert!(pid_alive(&std::process::id().to_string()));
        assert!(!pid_alive("99999999"));
    }
}
