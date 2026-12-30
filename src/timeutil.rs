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

/// 本地日期时间，格式 YYYY-MM-DD HH:MM:SS（用于签到记录时间戳与打卡周期比较）。
pub fn local_datetime() -> String {
    let tm = now_tm();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// 昨天的本地日期，格式 YYYY-MM-DD。
pub fn yesterday_date() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        // 取正午再回退一天，避免夏令时切换把日期推错；mktime 会规范化越界的 tm_mday。
        tm.tm_mday -= 1;
        tm.tm_hour = 12;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm);
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    }
}

/// 纯函数：由当前日期 / 昨天日期 / 当前分钟数推导打卡周期边界。
/// 返回 `(周期标识 = 周期起始日期 YYYY-MM-DD, 周期起始时刻 "YYYY-MM-DD HH:MM:00")`。
/// 周期以每日 `hour:minute` 为日界：当前时刻已到/过了今天该时刻，周期从今天该时刻开始；
/// 否则周期从昨天该时刻开始（即仍处于昨天开始的周期内）。
pub fn cycle_bounds(
    today: &str,
    yesterday: &str,
    now_minutes: u32,
    hour: u32,
    minute: u32,
) -> (String, String) {
    let target = hour * 60 + minute;
    if now_minutes >= target {
        (
            today.to_string(),
            format!("{today} {hour:02}:{minute:02}:00"),
        )
    } else {
        (
            yesterday.to_string(),
            format!("{yesterday} {hour:02}:{minute:02}:00"),
        )
    }
}

/// 当前打卡周期（以每日自动打卡时刻为日界），返回 `(周期标识, 周期起始时刻)`。
pub fn checkin_cycle(hour: u32, minute: u32) -> (String, String) {
    let tm = now_tm();
    let today = format!(
        "{:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    );
    let now_minutes = (tm.tm_hour as u32) * 60 + tm.tm_min as u32;
    cycle_bounds(&today, &yesterday_date(), now_minutes, hour, minute)
}

/// 规范化记录时间戳为 "YYYY-MM-DD HH:MM:SS"；旧记录的纯日期时间戳按当日 00:00:00 处理。
pub fn normalize_timestamp(timestamp: &str) -> String {
    let ts = timestamp.trim();
    if ts.len() == 10 {
        format!("{ts} 00:00:00")
    } else {
        ts.to_string()
    }
}

/// 记录时间戳是否落在从 `cycle_start`（"YYYY-MM-DD HH:MM:00"）开始的打卡周期内。
/// 两个时间均为零填充的本地时间字符串，可直接按字典序比较。
pub fn timestamp_in_cycle(timestamp: &str, cycle_start: &str) -> bool {
    let normalized = normalize_timestamp(timestamp);
    !normalized.is_empty() && normalized.as_str() >= cycle_start
}

/// 本地时间距当日 00:00 的分钟数（0..1440），用于每日定时判断。
pub fn local_minutes() -> u32 {
    let tm = now_tm();
    (tm.tm_hour as u32) * 60 + tm.tm_min as u32
}

/// 距离下一个本地 HH:MM 时刻的秒数（1..=86400）。当前已过该时刻则返回明天的间隔。
pub fn seconds_until(hour: u32, minute: u32) -> u64 {
    let tm = now_tm();
    let now_secs = (tm.tm_hour as i64) * 3600 + (tm.tm_min as i64) * 60 + tm.tm_sec as i64;
    let target_secs = (hour as i64) * 3600 + (minute as i64) * 60;
    let mut diff = target_secs - now_secs;
    if diff <= 0 {
        diff += 86_400;
    }
    diff as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_minutes_and_next_trigger_are_in_range() {
        assert!(local_minutes() < 1440);
        let wait = seconds_until(0, 5);
        assert!((1..=86_400).contains(&wait));
    }

    #[test]
    fn local_datetime_and_yesterday_are_well_formed() {
        let now = local_datetime();
        assert_eq!(now.len(), 19, "YYYY-MM-DD HH:MM:SS: {now}");
        assert!(now.starts_with(&local_date()));
        let yesterday = yesterday_date();
        assert_eq!(yesterday.len(), 10, "YYYY-MM-DD: {yesterday}");
        assert_ne!(yesterday, local_date());
    }

    #[test]
    fn cycle_bounds_anchor_on_scheduled_time() {
        // 00:30 已过 00:05：周期从今天 00:05 开始。
        assert_eq!(
            cycle_bounds("2026-12-31", "2026-12-30", 30, 0, 5),
            ("2026-12-31".to_string(), "2026-12-31 00:05:00".to_string())
        );
        // 00:03 尚未到 00:05：仍处于昨天 00:05 开始的周期。
        assert_eq!(
            cycle_bounds("2026-12-31", "2026-12-30", 3, 0, 5),
            ("2026-12-30".to_string(), "2026-12-30 00:05:00".to_string())
        );
        // 恰好到达边界时刻：属于新周期。
        assert_eq!(
            cycle_bounds("2026-12-31", "2026-12-30", 9 * 60, 9, 0),
            ("2026-12-31".to_string(), "2026-12-31 09:00:00".to_string())
        );
        // 09:00 前仍属于昨天的周期。
        assert_eq!(
            cycle_bounds("2026-12-31", "2026-12-30", 9 * 60 - 1, 9, 0),
            ("2026-12-30".to_string(), "2026-12-30 09:00:00".to_string())
        );
    }

    #[test]
    fn timestamp_freshness_respects_cycle_start() {
        let start = "2026-12-31 00:05:00";
        // 边界前 1 秒的记录属于上一周期（同一自然日也视为过期）。
        assert!(!timestamp_in_cycle("2026-12-31 00:04:59", start));
        // 边界时刻及之后的记录属于当前周期。
        assert!(timestamp_in_cycle("2026-12-31 00:05:00", start));
        assert!(timestamp_in_cycle("2026-12-31 09:30:12", start));
        // 旧记录只有日期：按当日 00:00:00 处理。
        assert!(!timestamp_in_cycle("2026-12-31", start));
        assert!(timestamp_in_cycle("2026-12-31", "2026-12-31 00:00:00"));
        assert!(!timestamp_in_cycle("2026-12-30", "2026-12-31 00:05:00"));
        // 空时间戳视为无效。
        assert!(!timestamp_in_cycle("", start));
    }
}
