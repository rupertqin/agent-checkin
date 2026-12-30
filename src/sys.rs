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
    fn quit_by_port(&self, port: u16);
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
}

pub struct RealSystemOps;

impl SystemOps for RealSystemOps {
    /// 后台不激活窗口地以指定 CDP 端口启动 Electron 应用。
    /// `--remote-allow-origins` 收紧为本地回环与 devtools，不再使用通配符。
    fn launch_with_cdp(&self, app_path: &str, port: u16) -> Result<(), String> {
        let origins =
            format!("http://127.0.0.1:{port},http://localhost:{port},devtools://devtools");
        let status = Command::new("open")
            .args([
                "-ga",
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
        let out = match Command::new("ps").args(["-axo", "command="]).output() {
            Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
            Err(_) => return false,
        };
        out.lines().any(|line| line.contains(binary_path))
    }

    /// 清理本次临时拉起的应用：按 CDP 端口定位监听 PID 逐个发送 SIGTERM，
    /// 等待端口释放；多 PID 场景逐行处理，避免把多行字符串传给 kill。
    fn quit_by_port(&self, port: u16) {
        let pids = lsof_listen_pids(port);
        if pids.is_empty() {
            return;
        }
        for pid in &pids {
            if let Err(e) = Command::new("kill").args(["-TERM", pid]).status() {
                crate::log::warn("sys", &format!("向 PID {pid} 发送 SIGTERM 失败: {e}"));
            }
        }
        for _ in 0..15 {
            if lsof_listen_pids(port).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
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
}

/// 找出命令行以 `binary_path` 开头的进程 PID（客户端主进程及其同可执行文件的子进程）。
fn pids_matching(binary_path: &str) -> Vec<String> {
    let out = match Command::new("ps").args(["-axo", "pid=,command="]).output() {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, command) = line.split_once(char::is_whitespace)?;
            if command.trim_start().starts_with(binary_path) {
                Some(pid.trim().to_string())
            } else {
                None
            }
        })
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

fn lsof_listen_pids(port: u16) -> Vec<String> {
    let spec = format!("-iTCP:{port}");
    let out = match Command::new("lsof")
        .args(["-nP", "-t", &spec, "-sTCP:LISTEN"])
        .output()
    {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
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
}
