//! WorkBuddy 成长计划「派猫猫（Buddy）去旅行」每日时间差流程：
//! 每次打卡时先领回上一趟已到站的旅行积分，再派出一趟新旅行。
//! 登录态通过已登录客户端的 `__wbInvoke('auth:getToken')` 在内存中获取，不落盘、不回显。

use serde_json::Value;

use super::CheckinContext;
use crate::model::CheckinOutcome;

const TOKEN_JS: &str = include_str!("../js/workbuddy_travel_token.js");
const BASE: &str = "https://www.workbuddy.cn";
const STATUS_PATH: &str = "/activity/growth/buddy/travel/status";
const INFO_PATH: &str = "/v2/activity/growth/buddy/info";
const CLAIM_PATH: &str = "/activity/growth/buddy/travel/claim";
const DEPART_PATH: &str = "/activity/growth/buddy/travel/depart";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TravelResult {
    pub claimed_points: Option<i64>,
    pub dispatched: bool,
    pub note: String,
}

impl TravelResult {
    pub fn skip(note: impl Into<String>) -> Self {
        Self {
            claimed_points: None,
            dispatched: false,
            note: note.into(),
        }
    }

    /// 用于追加到签到结果后的简短中文摘要；无实质动作时返回空串。
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(points) = self.claimed_points {
            parts.push(format!("猫猫旅行领回 +{points} 积分"));
        }
        if self.dispatched {
            parts.push("已派猫猫旅行".to_string());
        }
        if parts.is_empty() {
            String::new()
        } else {
            parts.join("；")
        }
    }
}

fn request_json(
    ctx: &CheckinContext<'_>,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&str>,
) -> Result<Value, String> {
    let ops = ctx
        .ops
        .ok_or_else(|| "当前环境不支持 HTTP 请求".to_string())?;
    let url = format!("{BASE}{path}");
    let raw = ops.http_json(method, &url, token, body)?;
    serde_json::from_str(&raw).map_err(|e| format!("解析响应失败: {e}"))
}

fn unwrap_data(v: &Value) -> Result<Value, String> {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = v
                .get("msg")
                .or_else(|| v.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("接口返回错误");
            return Err(format!("{msg} (code={code})"));
        }
        return Ok(v.get("data").cloned().unwrap_or_else(|| Value::Null));
    }
    Ok(v.clone())
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

fn bool_field(v: &Value, keys: &[&str]) -> bool {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_bool))
        .unwrap_or(false)
}

fn points_field(v: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|k| {
        v.get(*k)
            .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f.round() as i64)))
            .filter(|n| *n > 0)
    })
}

/// 在每日打卡流程中执行一次「领回已到站奖励 + 派出新旅行」。
/// 旅行接口异常只记录并跳过，不影响当日签到结果。
pub fn run_travel(ctx: &mut CheckinContext<'_>) -> TravelResult {
    if ctx.ops.is_none() {
        return TravelResult::skip("未启用猫猫旅行");
    }
    let token = match ctx.client.evaluate(TOKEN_JS) {
        Ok(Some(v)) => v.as_str().unwrap_or("").trim().to_string(),
        _ => String::new(),
    };
    if token.is_empty() {
        return TravelResult::skip("未获取到猫猫旅行登录态");
    }

    let status = match request_json(ctx, "GET", STATUS_PATH, &token, None) {
        Ok(v) => match unwrap_data(&v) {
            Ok(data) if data.is_object() => data,
            Ok(_) => return TravelResult::skip("猫猫旅行状态为空"),
            Err(e) => {
                crate::log::debug("workbuddy_travel", &format!("旅行状态接口失败: {e}"));
                return TravelResult::skip("查询猫猫旅行状态失败");
            }
        },
        Err(e) => {
            crate::log::debug("workbuddy_travel", &format!("旅行状态请求失败: {e}"));
            // 兼容部分版本仅提供 /v2/activity/growth/buddy/info。
            match request_json(ctx, "GET", INFO_PATH, &token, None).and_then(|v| unwrap_data(&v)) {
                Ok(data) if data.is_object() => data,
                _ => return TravelResult::skip("查询猫猫旅行状态失败"),
            }
        }
    };

    let nested = status.get("travel").filter(|v| v.is_object());
    let state = str_field(&status, &["state", "travel_state", "status"])
        .or_else(|| nested.and_then(|n| str_field(n, &["state", "travel_state", "status"])))
        .unwrap_or("")
        .to_ascii_lowercase();
    let claim_status = str_field(&status, &["claim_status", "reward_status"])
        .or_else(|| nested.and_then(|n| str_field(n, &["claim_status", "reward_status"])))
        .unwrap_or("")
        .to_ascii_lowercase();
    let daily_limit = bool_field(&status, &["daily_limit_reached", "daily_limit"])
        || nested.is_some_and(|n| bool_field(n, &["daily_limit_reached", "daily_limit"]));
    let traveling = matches!(
        state.as_str(),
        "traveling" | "travelling" | "on_trip" | "in_progress" | "out" | "departed"
    );

    let mut result = TravelResult::skip("猫猫暂不可派遣");
    let unclaimed = claim_status.contains("unclaimed")
        || state == "arrived"
        || state == "completed"
        || points_field(&status, &["reward_credit", "unclaimed_credit", "reward_points"])
            .is_some_and(|p| p > 0 && !claim_status.contains("claimed"));

    if unclaimed {
        match request_json(ctx, "POST", CLAIM_PATH, &token, Some("{}")) {
            Ok(v) => match unwrap_data(&v) {
                Ok(data) => {
                    let points = points_field(&data, &["reward_credit", "credit", "points", "amount"])
                        .or_else(|| points_field(&v, &["reward_credit", "credit", "points"]));
                    result.claimed_points = points;
                    if points.is_none() {
                        result.note = "已领取猫猫旅行奖励".to_string();
                    }
                }
                Err(e) => {
                    crate::log::debug("workbuddy_travel", &format!("领取旅行奖励失败: {e}"));
                    result.note = "领取猫猫旅行奖励失败".to_string();
                }
            },
            Err(e) => {
                crate::log::debug("workbuddy_travel", &format!("领取旅行奖励请求失败: {e}"));
                result.note = "领取猫猫旅行奖励失败".to_string();
            }
        }
    }

    if !traveling && !daily_limit {
        match request_json(ctx, "POST", DEPART_PATH, &token, Some("{\"location_id\":1}")) {
            Ok(v) => match unwrap_data(&v) {
                Ok(data) => {
                    result.dispatched = true;
                    if let Some(hours) = data
                        .get("duration_hours")
                        .or_else(|| data.get("travel_duration_hours"))
                        .and_then(Value::as_f64)
                    {
                        result.note = format!("约 {hours:.0} 小时后到站");
                    } else if let Some(name) =
                        str_field(&data, &["location_name", "location", "place"])
                    {
                        result.note = format!("目的地：{name}");
                    }
                }
                Err(e) => {
                    let lower = e.to_ascii_lowercase();
                    if lower.contains("daily_limit") || lower.contains("上限") {
                        result.note = "今日派遣次数已用完".to_string();
                    } else {
                        crate::log::debug("workbuddy_travel", &format!("派猫猫旅行失败: {e}"));
                        result.note = "派猫猫旅行失败".to_string();
                    }
                }
            },
            Err(e) => {
                crate::log::debug("workbuddy_travel", &format!("派猫猫旅行请求失败: {e}"));
                result.note = "派猫猫旅行失败".to_string();
            }
        }
    } else if traveling {
        result.note = "猫猫旅行中，未到站".to_string();
    } else if daily_limit {
        result.note = "今日派遣次数已用完".to_string();
    }

    crate::log::info(
        "workbuddy_travel",
        &format!(
            "状态={} 领奖={:?} 派发={} 说明={}",
            state, result.claimed_points, result.dispatched, result.note
        ),
    );
    result
}

/// 附加猫猫旅行结果到签到文案，保持签到本身的状态与积分不变。
pub fn attach(outcome: CheckinOutcome, travel: &TravelResult) -> CheckinOutcome {
    let summary = travel.summary();
    if summary.is_empty() {
        outcome
    } else {
        outcome.with_extra(summary)
    }
}

/// 供策略层调用的便捷入口。
pub fn run_and_attach(ctx: &mut CheckinContext<'_>, outcome: CheckinOutcome) -> CheckinOutcome {
    attach(outcome, &run_travel(ctx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Timeouts;
    use crate::model::PointsUnit;
    use crate::present;
    use crate::strategy::{fast_timeouts, MockCdpClient};
    use crate::sys::SystemOps;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Instant;

    struct MockHttpOps {
        responses: Mutex<VecDeque<Result<String, String>>>,
        calls: Mutex<Vec<(String, String)>>,
    }

    impl MockHttpOps {
        fn new(responses: Vec<Result<String, String>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl SystemOps for MockHttpOps {
        fn app_exists(&self, _: &str) -> bool {
            false
        }
        fn is_running(&self, _: &str) -> bool {
            false
        }
        fn launch_with_cdp(&self, _: &str, _: u16) -> Result<(), String> {
            Ok(())
        }
        fn quit_by_port(&self, _: u16) -> bool {
            true
        }
        fn notify(&self, _: &str, _: &str) {}
        fn port_in_use(&self, _: u16) -> bool {
            false
        }
        fn free_port(&self) -> Option<u16> {
            None
        }
        fn http_json(
            &self,
            method: &str,
            url: &str,
            _token: &str,
            _body: Option<&str>,
        ) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_string(), url.to_string()));
            self.responses.lock().unwrap().pop_front().unwrap_or_else(|| {
                Err("多余的 HTTP 请求".into())
            })
        }
    }

    fn context<'a>(
        client: &'a mut MockCdpClient,
        timeouts: &'a Timeouts,
        ops: &'a MockHttpOps,
    ) -> CheckinContext<'a> {
        CheckinContext {
            client,
            timeouts,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            now_minutes: 10 * 60 + 5,
            ops: Some(ops),
        }
    }

    fn token_client(token: &'static str) -> MockCdpClient {
        MockCdpClient::new(move |expr, _| {
            if expr == TOKEN_JS {
                Ok(Some(json!(token)))
            } else {
                Ok(Some(Value::Null))
            }
        })
    }

    #[test]
    fn claims_arrived_reward_then_departs_new_trip() {
        let ops = MockHttpOps::new(vec![
            Ok(json!({"code":0,"data":{"state":"arrived","claim_status":"unclaimed"}}).to_string()),
            Ok(json!({"code":0,"data":{"reward_credit":7}}).to_string()),
            Ok(json!({"code":0,"data":{"location_id":1,"duration_hours":2}}).to_string()),
        ]);
        let mut client = token_client("test-token");
        let timeouts = fast_timeouts();
        let mut ctx = context(&mut client, &timeouts, &ops);
        let result = run_travel(&mut ctx);
        assert_eq!(result.claimed_points, Some(7));
        assert!(result.dispatched);
        assert_eq!(result.summary(), "猫猫旅行领回 +7 积分；已派猫猫旅行");
        let calls = ops.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], ("GET".into(), format!("{BASE}{STATUS_PATH}")));
        assert_eq!(calls[1], ("POST".into(), format!("{BASE}{CLAIM_PATH}")));
        assert_eq!(calls[2], ("POST".into(), format!("{BASE}{DEPART_PATH}")));
    }

    #[test]
    fn traveling_skips_claim_and_depart() {
        let ops = MockHttpOps::new(vec![Ok(
            json!({"code":0,"data":{"state":"traveling"}}).to_string(),
        )]);
        let mut client = token_client("test-token");
        let timeouts = fast_timeouts();
        let mut ctx = context(&mut client, &timeouts, &ops);
        let result = run_travel(&mut ctx);
        assert_eq!(result.claimed_points, None);
        assert!(!result.dispatched);
        assert_eq!(result.note, "猫猫旅行中，未到站");
        assert_eq!(ops.calls().len(), 1);
    }

    #[test]
    fn daily_limit_reached_only_claims_arrived_reward() {
        let ops = MockHttpOps::new(vec![
            Ok(json!({"code":0,"data":{"state":"arrived","daily_limit_reached":true}}).to_string()),
            Ok(json!({"code":0,"data":{"reward_credit":5}}).to_string()),
        ]);
        let mut client = token_client("test-token");
        let timeouts = fast_timeouts();
        let mut ctx = context(&mut client, &timeouts, &ops);
        let result = run_travel(&mut ctx);
        assert_eq!(result.claimed_points, Some(5));
        assert!(!result.dispatched);
        assert_eq!(ops.calls().len(), 2);
    }

    #[test]
    fn missing_token_skips_without_http() {
        let ops = MockHttpOps::new(vec![]);
        let mut client = token_client("");
        let timeouts = fast_timeouts();
        let mut ctx = context(&mut client, &timeouts, &ops);
        let result = run_travel(&mut ctx);
        assert_eq!(result.note, "未获取到猫猫旅行登录态");
        assert!(ops.calls().is_empty());
    }

    #[test]
    fn travel_failure_does_not_break_daily_checkin() {
        let ops = MockHttpOps::new(vec![Err("网络不可用".into())]);
        let mut client = token_client("test-token");
        let timeouts = fast_timeouts();
        let mut ctx = context(&mut client, &timeouts, &ops);
        let outcome = CheckinOutcome::claimed(100, PointsUnit::Points);
        let outcome = run_and_attach(&mut ctx, outcome);
        assert_eq!(present::render(&outcome), "签到成功 +100 积分");
    }

    #[test]
    fn extra_summary_is_appended_to_rendered_message() {
        let outcome = CheckinOutcome::claimed(100, PointsUnit::Points)
            .with_progress(Some("768.13".into()), Some(1))
            .with_extra("猫猫旅行领回 +7 积分；已派猫猫旅行");
        assert_eq!(
            present::render(&outcome),
            "签到成功 +100 积分 | 剩余 768.13 | 连签 1 天 | 猫猫旅行领回 +7 积分；已派猫猫旅行"
        );
    }
}
