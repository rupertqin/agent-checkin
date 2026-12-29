//! 本地时间工具：不引入额外时间库，使用 libc 的 localtime_r 获取本地日期/时间。

fn now_tm() -> libc::tm {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    }
}

/// 本地日期，格式 YYYY-MM-DD（与原 `date +%Y-%m-%d` 行为一致）。
pub fn local_date() -> String {
    let tm = now_tm();
    format!(
        "{:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    )
}

/// 本地时间，格式 HH:MM:SS，仅用于日志。
pub fn local_time_hms() -> String {
    let tm = now_tm();
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}
