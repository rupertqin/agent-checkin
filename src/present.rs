//! 展示层：把结构化结果渲染为面向用户的中文文案，与业务逻辑解耦。

use crate::model::{CheckinOutcome, OutcomeKind, PointsUnit};

pub fn render(outcome: &CheckinOutcome) -> String {
    let mut text = match &outcome.kind {
        OutcomeKind::Failed { message } => message.clone(),
        OutcomeKind::Claimed => format!("签到成功{}", detail(outcome)),
        OutcomeKind::AlreadyClaimed { note: Some(note) } => format!("今日已签（{note}）"),
        OutcomeKind::AlreadyClaimed { note: None } => format!("今日已签{}", detail(outcome)),
        OutcomeKind::NotReady { reason } => format!("未到领取时间（{reason}）"),
    };
    if let Some(extra) = outcome.extra.as_deref().filter(|s| !s.is_empty()) {
        text.push_str(&format!(" | {extra}"));
    }
    text
}

fn detail(outcome: &CheckinOutcome) -> String {
    let points = outcome.points.unwrap_or(0);
    let unit = match outcome.unit {
        Some(PointsUnit::Points) => " 积分",
        Some(PointsUnit::Credits) => " Credits",
        None => "",
    };
    let mut text = format!(" +{points}{unit}");
    if let Some(remaining) = &outcome.remaining {
        text.push_str(&format!(" | 剩余 {remaining}"));
    }
    if let Some(streak) = outcome.streak_days {
        text.push_str(&format!(" | 连签 {streak} 天"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workbuddy_claimed_message_matches_legacy() {
        let outcome = CheckinOutcome::claimed(100, PointsUnit::Points)
            .with_progress(Some("201.05".into()), Some(73));
        assert_eq!(render(&outcome), "签到成功 +100 积分 | 剩余 201.05 | 连签 73 天");
    }

    #[test]
    fn workbuddy_already_message_matches_legacy() {
        let outcome = CheckinOutcome::already_claimed(100, PointsUnit::Points)
            .with_progress(Some("?".into()), Some(0));
        assert_eq!(render(&outcome), "今日已签 +100 积分 | 剩余 ? | 连签 0 天");
    }

    #[test]
    fn trae_messages_match_legacy() {
        let claimed = CheckinOutcome::claimed(150, PointsUnit::Credits);
        assert_eq!(render(&claimed), "签到成功 +150 Credits");
        let already = CheckinOutcome::already_claimed(150, PointsUnit::Credits);
        assert_eq!(render(&already), "今日已签 +150 Credits");
    }

    #[test]
    fn qoder_messages_match_legacy() {
        let claimed = CheckinOutcome::claimed(100, PointsUnit::Credits);
        assert_eq!(render(&claimed), "签到成功 +100 Credits");
        let already = CheckinOutcome::already_with_note("无可领活动");
        assert_eq!(render(&already), "今日已签（无可领活动）");
    }

    #[test]
    fn cache_hit_message_matches_legacy() {
        let hit = CheckinOutcome::already_with_note("缓存命中");
        assert_eq!(render(&hit), "今日已签（缓存命中）");
    }

    #[test]
    fn not_ready_message_is_distinct_from_already_claimed() {
        let not_ready = CheckinOutcome::not_ready("10:00 后开放");
        assert_eq!(render(&not_ready), "未到领取时间（10:00 后开放）");
        assert!(!not_ready.ok());
        assert_eq!(not_ready.status_str(), "not_ready");
    }

    #[test]
    fn failure_message_is_passthrough() {
        let failed = CheckinOutcome::failed("未检测到 __wbInvoke 桥");
        assert_eq!(render(&failed), "未检测到 __wbInvoke 桥");
    }
}
