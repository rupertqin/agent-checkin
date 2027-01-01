use serde_json::Value;

use super::{poll_until, workbuddy_travel, CheckinContext, CheckinStrategy};
use crate::model::{AppSpec, CheckinOutcome, OutcomeKind, PointsUnit};

const JS: &str = include_str!("../js/workbuddy.js");
const READY_JS: &str = include_str!("../js/workbuddy_ready.js");
const BRIDGE_EXPR: &str = "typeof window.__wbInvoke === 'function'";

pub struct WorkbuddyStrategy;

pub fn strategy() -> Box<dyn CheckinStrategy> {
    Box::new(WorkbuddyStrategy)
}

pub fn workbuddy_spec() -> AppSpec {
    AppSpec {
        key: "workbuddy".into(),
        name: "WorkBuddy".into(),
        app_path: "/Applications/WorkBuddy.app".into(),
        binary_path: "/Applications/WorkBuddy.app/Contents/MacOS/Electron".into(),
        port: 19222,
        url_keywords: vec!["renderer/index.html".into(), "workbuddy".into()],
        bundle_ids: vec!["com.tencent.workbuddy.mac".into()],
        aliases: vec!["WorkBuddy".into()],
    }
}

pub fn workbuddy_intl_spec() -> AppSpec {
    AppSpec {
        key: "workbuddy_intl".into(),
        name: "WorkBuddy AI".into(),
        app_path: "/Applications/WorkBuddy AI.app".into(),
        binary_path: "/Applications/WorkBuddy AI.app/Contents/MacOS/Electron".into(),
        port: 19226,
        url_keywords: vec!["renderer/index.html".into(), "workbuddy".into()],
        bundle_ids: vec!["com.workbuddy.workbuddy-ai".into()],
        aliases: vec![
            "WorkBuddy AI".into(),
            "WorkBuddyAI".into(),
            "WorkBuddy International".into(),
        ],
    }
}

impl CheckinStrategy for WorkbuddyStrategy {
    fn checkin(&self, ctx: &mut CheckinContext) -> CheckinOutcome {
        let interval = ctx.timeouts.poll_interval();
        let bridge_deadline = ctx.sub_deadline(ctx.timeouts.bridge_timeout());
        let ready = poll_until(bridge_deadline, interval, || {
            matches!(ctx.client.evaluate(BRIDGE_EXPR), Ok(Some(v)) if v.as_bool() == Some(true))
        });
        if !ready {
            return CheckinOutcome::failed("未检测到 __wbInvoke 桥");
        }

        // 以状态接口可返回作为就绪条件，替代原先固定 1.5s sleep；超时后仍继续执行以保留原错误语义。
        let settle_deadline = ctx.sub_deadline(ctx.timeouts.settle_timeout());
        let _ = poll_until(settle_deadline, interval, || {
            matches!(ctx.client.evaluate(READY_JS), Ok(Some(v)) if v.as_bool() == Some(true))
        });

        let outcome = match ctx.client.evaluate(JS) {
            Ok(Some(v)) => parse_result(&v),
            Ok(None) => CheckinOutcome::failed("CDP 执行异常"),
            Err(e) => {
                crate::log::warn("workbuddy", &format!("CDP 执行异常: {e}"));
                CheckinOutcome::failed("CDP 执行异常")
            }
        };
        // 每日打卡时顺带处理猫猫旅行：先领回已到站积分，再派出新的一趟；
        // 旅行接口异常只记日志、不影响签到成功状态。
        if outcome.ok() {
            workbuddy_travel::run_and_attach(ctx, outcome)
        } else {
            outcome
        }
    }
}

fn parse_result(v: &Value) -> CheckinOutcome {
    let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let err = v.get("error").and_then(Value::as_str).unwrap_or("未知错误");
        return CheckinOutcome::failed(err);
    }
    let already = v
        .get("already_claimed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let points = v.get("points").and_then(Value::as_i64).unwrap_or(0);
    let streak = v.get("streak_days").and_then(Value::as_i64).unwrap_or(0);
    let remaining = v
        .get("remaining")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let kind = if already {
        OutcomeKind::AlreadyClaimed { note: None }
    } else {
        OutcomeKind::Claimed
    };
    CheckinOutcome {
        kind,
        points: Some(points),
        streak_days: Some(streak),
        remaining: Some(remaining),
        unit: Some(PointsUnit::Points),
        extra: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use crate::model::OutcomeKind;
    use crate::present;
    use crate::strategy::{fast_timeouts, MockCdpClient};
    use serde_json::json;

    fn run(main_result: Value) -> CheckinOutcome {
        let mut client = MockCdpClient::new(move |expr, _| {
            if expr == BRIDGE_EXPR {
                Ok(Some(json!(true)))
            } else if expr == READY_JS {
                Ok(Some(json!(true)))
            } else {
                Ok(Some(main_result.clone()))
            }
        });
        let timeouts = fast_timeouts();
        let mut ctx = CheckinContext {
            client: &mut client,
            timeouts: &timeouts,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            now_minutes: 10 * 60 + 5,
            ops: None,
        };
        WorkbuddyStrategy.checkin(&mut ctx)
    }

    #[test]
    fn claimed_message() {
        let outcome = run(json!({
            "ok": true, "already_claimed": false, "points": 100,
            "streak_days": 73, "remaining": "201.05"
        }));
        assert_eq!(present::render(&outcome), "签到成功 +100 积分 | 剩余 201.05 | 连签 73 天");
        assert_eq!(outcome.kind, OutcomeKind::Claimed);
    }

    #[test]
    fn already_message() {
        let outcome = run(json!({
            "ok": true, "already_claimed": true, "points": 100,
            "streak_days": 73, "remaining": "201.05"
        }));
        assert_eq!(present::render(&outcome), "今日已签 +100 积分 | 剩余 201.05 | 连签 73 天");
    }

    #[test]
    fn bridge_missing_returns_legacy_error() {
        let mut client = MockCdpClient::new(|_, _| Ok(Some(json!(false))));
        let timeouts = fast_timeouts();
        let mut ctx = CheckinContext {
            client: &mut client,
            timeouts: &timeouts,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            now_minutes: 10 * 60 + 5,
            ops: None,
        };
        let outcome = WorkbuddyStrategy.checkin(&mut ctx);
        assert_eq!(present::render(&outcome), "未检测到 __wbInvoke 桥");
        assert!(!outcome.ok());
    }

    #[test]
    fn error_message_from_js() {
        let outcome = run(json!({ "ok": false, "error": "获取签到状态为空" }));
        assert_eq!(present::render(&outcome), "获取签到状态为空");
    }

    #[test]
    fn cdp_error_returns_legacy_message() {
        let mut client = MockCdpClient::new(|expr, _| {
            if expr == BRIDGE_EXPR || expr == READY_JS {
                Ok(Some(json!(true)))
            } else {
                Err(crate::cdp::CdpError::Closed)
            }
        });
        let timeouts = fast_timeouts();
        let mut ctx = CheckinContext {
            client: &mut client,
            timeouts: &timeouts,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            now_minutes: 10 * 60 + 5,
            ops: None,
        };
        let outcome = WorkbuddyStrategy.checkin(&mut ctx);
        assert_eq!(present::render(&outcome), "CDP 执行异常");
    }
}
