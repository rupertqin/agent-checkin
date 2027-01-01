use serde_json::Value;

use super::{poll_until, CheckinContext, CheckinStrategy};
use crate::model::{AppSpec, CheckinOutcome, OutcomeKind, PointsUnit};

const JS: &str = include_str!("../js/trae_cn.js");
const READY_JS: &str = include_str!("../js/trae_ready.js");
const IPC_READY_EXPR: &str = "typeof window.vscode?.ipcRenderer?.invoke === 'function'";

pub struct TraeCnStrategy;

pub fn strategy() -> Box<dyn CheckinStrategy> {
    Box::new(TraeCnStrategy)
}

pub fn spec() -> AppSpec {
    AppSpec {
        key: "trae_cn".into(),
        name: "TRAE CN".into(),
        app_path: "/Applications/Trae CN.app".into(),
        binary_path: "/Applications/Trae CN.app/Contents/MacOS/Electron".into(),
        port: 19223,
        url_keywords: vec!["workbench.html".into(), "solo-lite.html".into()],
        bundle_ids: vec!["cn.trae.app".into()],
        aliases: vec!["Trae CN".into()],
    }
}

impl CheckinStrategy for TraeCnStrategy {
    fn checkin(&self, ctx: &mut CheckinContext) -> CheckinOutcome {
        let interval = ctx.timeouts.poll_interval();
        let ready_deadline = ctx.sub_deadline(ctx.timeouts.bridge_timeout());
        let _ = poll_until(ready_deadline, interval, || {
            matches!(ctx.client.evaluate(IPC_READY_EXPR), Ok(Some(v)) if v.as_bool() == Some(true))
        });

        // 轮询签到状态接口替代固定 3.5s sleep；超时后继续执行主脚本以保留原错误文案。
        let settle_deadline = ctx.sub_deadline(ctx.timeouts.settle_timeout());
        let _ = poll_until(settle_deadline, interval, || {
            matches!(ctx.client.evaluate(READY_JS), Ok(Some(v)) if v.as_bool() == Some(true))
        });

        match ctx.client.evaluate(JS) {
            Ok(Some(v)) => parse_result(&v),
            Ok(None) => CheckinOutcome::failed("CDP 执行异常"),
            Err(e) => {
                crate::log::warn("trae_cn", &format!("CDP 执行异常: {e}"));
                CheckinOutcome::failed("CDP 执行异常")
            }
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
    let kind = if already {
        OutcomeKind::AlreadyClaimed { note: None }
    } else {
        OutcomeKind::Claimed
    };
    CheckinOutcome {
        kind,
        points: Some(points),
        streak_days: None,
        remaining: None,
        unit: Some(PointsUnit::Credits),
        extra: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use crate::present;
    use crate::strategy::{fast_timeouts, MockCdpClient};
    use serde_json::json;

    fn run(main_result: Value) -> CheckinOutcome {
        let mut client = MockCdpClient::new(move |expr, _| {
            if expr == IPC_READY_EXPR || expr == READY_JS {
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
        TraeCnStrategy.checkin(&mut ctx)
    }

    #[test]
    fn claimed_message() {
        let outcome = run(json!({ "ok": true, "already_claimed": false, "points": 150 }));
        assert_eq!(present::render(&outcome), "签到成功 +150 Credits");
    }

    #[test]
    fn already_message() {
        let outcome = run(json!({ "ok": true, "already_claimed": true, "points": 150 }));
        assert_eq!(present::render(&outcome), "今日已签 +150 Credits");
    }

    #[test]
    fn error_message() {
        let outcome = run(json!({ "ok": false, "error": "当前账号未开启签到活动" }));
        assert_eq!(present::render(&outcome), "当前账号未开启签到活动");
    }
}
