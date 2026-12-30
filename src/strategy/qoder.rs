use std::collections::HashSet;

use serde_json::Value;

use super::{poll_until, CheckinContext, CheckinStrategy};
use crate::model::{AppSpec, CheckinOutcome, PointsUnit};

const WORLD_NAME: &str = "agent_checkin";
/// Qoder 每日积分活动 10:00 开放；在此之前无 `hasClaimableCampaign` 只表示「尚未开放」，
/// 绝不能当作「今日已领取」。
const QODER_OPEN_MINUTES: u32 = 10 * 60;
const READY_EXPR: &str = "typeof window.qoderDesktop?.getCampaignStatus === 'function'";
const AUTH_EXPR: &str = "(async()=>{try{const s=await window.qoderDesktop?.getAuthState?.();return s?.status||''}catch(e){return ''}})()";
const STATUS_JS: &str = include_str!("../js/qoder_status.js");
const OPEN_JS: &str = include_str!("../js/qoder_open.js");
const CLICK_JS: &str = include_str!("../js/qoder_click.js");
const CLOSE_JS: &str = include_str!("../js/qoder_close.js");
const READ_TEXT_JS: &str = include_str!("../js/qoder_read_text.js");

pub struct QoderStrategy;

pub fn strategy() -> Box<dyn CheckinStrategy> {
    Box::new(QoderStrategy)
}

pub fn qoder_cn_spec() -> AppSpec {
    AppSpec {
        key: "qoder_cn".into(),
        name: "Qoder CN".into(),
        app_path: "/Applications/Qoder CN.app".into(),
        binary_path: "/Applications/Qoder CN.app/Contents/MacOS/Electron".into(),
        port: 19224,
        url_keywords: vec!["qoder-cn-app://renderer".into(), "qoder".into()],
        bundle_ids: vec!["com.qodercn.app".into()],
        aliases: vec!["Qoder CN".into()],
    }
}

pub fn qoder_intl_spec() -> AppSpec {
    AppSpec {
        key: "qoder_intl".into(),
        name: "Qoder".into(),
        app_path: "/Applications/Qoder.app".into(),
        binary_path: "/Applications/Qoder.app/Contents/MacOS/Electron".into(),
        port: 19225,
        url_keywords: vec!["qoder-app://renderer".into(), "qoder".into()],
        bundle_ids: vec!["com.qoder.app".into()],
        aliases: vec!["Qoder".into()],
    }
}

fn is_external_frame(url: &str) -> bool {
    !url.is_empty() && !url.starts_with("qoder") && !url.starts_with("devtools")
}

fn parse_points(text: &str) -> Option<i64> {
    // 优先匹配紧跟 Credits / 积分 的数字，避免误取倒计时中的数字。
    let lower = text.to_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if let Ok(num) = lower[start..i].parse::<i64>() {
                let rest = lower[i..].trim_start();
                if rest.starts_with("credits") || rest.starts_with("积分") {
                    return Some(num);
                }
            }
        } else {
            i += 1;
        }
    }
    text.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .find_map(|s| s.parse::<i64>().ok())
}

impl CheckinStrategy for QoderStrategy {
    fn checkin(&self, ctx: &mut CheckinContext) -> CheckinOutcome {
        let interval = ctx.timeouts.poll_interval();

        let ready_deadline = ctx.sub_deadline(ctx.timeouts.bridge_timeout());
        let _ = poll_until(ready_deadline, interval, || {
            matches!(ctx.client.evaluate(READY_EXPR), Ok(Some(v)) if v.as_bool() == Some(true))
        });

        let auth_deadline = ctx.sub_deadline(ctx.timeouts.bridge_timeout());
        let auth_ok = poll_until(auth_deadline, interval, || {
            matches!(ctx.client.evaluate(AUTH_EXPR), Ok(Some(v)) if v.as_str() == Some("signed-in"))
        });
        if !auth_ok {
            return CheckinOutcome::failed("未登录");
        }

        // 轮询活动状态接口直到返回对象，替代原先固定 2s sleep。
        let status_deadline = ctx.sub_deadline(ctx.timeouts.settle_timeout());
        let mut last_status: Option<Value> = None;
        let _ = poll_until(status_deadline, interval, || {
            match ctx.client.evaluate(STATUS_JS) {
                Ok(Some(v)) => {
                    let done = v.is_object();
                    last_status = Some(v);
                    done
                }
                _ => false,
            }
        });
        let Some(camp) = last_status else {
            return CheckinOutcome::failed("获取活动状态失败");
        };
        if !camp.is_object() {
            return CheckinOutcome::failed("获取活动状态为空");
        }

        let url = camp
            .get("campaignPopupUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let has_claimable = camp
            .get("hasClaimableCampaign")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // 10:00 前 Qoder 当日活动尚未开放，此时无「可领活动」只代表时间未到：
        // 返回独立的 NotReady 状态（不算成功、不写「今日已签」，也不误报执行失败），
        // 且无需打开活动弹窗；到 10:00 后自动打卡会重新触发。
        if !has_claimable && ctx.now_minutes < QODER_OPEN_MINUTES {
            return CheckinOutcome::not_ready("10:00 后开放");
        }

        match ctx.client.evaluate(OPEN_JS) {
            Ok(Some(v)) => {
                if let Some(s) = v.as_str() {
                    if s.starts_with("ERR:") {
                        let _ = ctx.client.evaluate(CLOSE_JS);
                        return CheckinOutcome::failed(s);
                    }
                }
            }
            Ok(None) => {
                let _ = ctx.client.evaluate(CLOSE_JS);
                return CheckinOutcome::failed("打开活动页面失败");
            }
            Err(e) => {
                crate::log::debug("qoder", &format!("打开活动页面失败: {e}"));
                let _ = ctx.client.evaluate(CLOSE_JS);
                return CheckinOutcome::failed("打开活动页面失败");
            }
        }

        // 轮询等待活动 iframe 出现（兼容同进程 iframe 与 OOPIF 目标），替代固定 3s sleep。
        let frames_deadline = ctx.sub_deadline(ctx.timeouts.settle_timeout());
        let mut frames: Vec<(String, String)> = Vec::new();
        let mut targets: Vec<(String, String)> = Vec::new();
        let _ = poll_until(frames_deadline, interval, || {
            frames = ctx.client.frame_urls().unwrap_or_default();
            targets = ctx.client.iframe_targets().unwrap_or_default();
            frames.iter().any(|(_, u)| is_external_frame(u))
                || targets.iter().any(|(_, u)| is_external_frame(u))
        });

        let mut claimed = false;
        let mut iframe_text = String::new();
        let mut seen_urls: HashSet<String> = HashSet::new();

        for (frame_id, frame_url) in frames {
            if !is_external_frame(&frame_url) {
                continue;
            }
            seen_urls.insert(frame_url);
            let Ok(Some(cid)) = ctx.client.isolated_context(&frame_id, WORLD_NAME) else {
                continue;
            };

            let click_deadline = ctx.sub_deadline(ctx.timeouts.bridge_timeout());
            let mut last_text = String::new();
            let _ = poll_until(click_deadline, interval, || {
                match ctx.client.evaluate_in(CLICK_JS, Some(cid)) {
                    Ok(Some(v)) if v.as_str() == Some("clicked") => {
                        claimed = true;
                        return true;
                    }
                    _ => {}
                }
                if let Ok(Some(v)) = ctx.client.evaluate_in(READ_TEXT_JS, Some(cid)) {
                    if let Some(t) = v.as_str() {
                        let clipped: String = t.chars().take(500).collect();
                        if !clipped.is_empty() {
                            last_text = clipped;
                        }
                        if last_text.contains("已领取")
                            || last_text.to_lowercase().contains("claimed")
                        {
                            return true;
                        }
                    }
                }
                false
            });

            // 点击后轮询读取 iframe 文本（含“已领取”/积分），替代固定 2s sleep。
            if claimed {
                let text_deadline = ctx.sub_deadline(ctx.timeouts.settle_timeout());
                let mut last_text: Option<String> = None;
                let _ = poll_until(text_deadline, interval, || {
                    match ctx.client.evaluate_in(READ_TEXT_JS, Some(cid)) {
                        Ok(Some(v)) => {
                            if let Some(t) = v.as_str() {
                                let clipped: String = t.chars().take(500).collect();
                                let non_empty = !clipped.is_empty();
                                last_text = Some(clipped);
                                return non_empty;
                            }
                            false
                        }
                        _ => false,
                    }
                });
                if let Some(t) = last_text {
                    iframe_text = t;
                }
            } else if !last_text.is_empty() {
                iframe_text = last_text;
            }
        }

        for (target_id, target_url) in targets {
            if !is_external_frame(&target_url) || seen_urls.contains(&target_url) {
                continue;
            }
            seen_urls.insert(target_url);

            let click_deadline = ctx.sub_deadline(ctx.timeouts.bridge_timeout());
            let mut last_text = String::new();
            let _ = poll_until(click_deadline, interval, || {
                match ctx.client.evaluate_in_target(&target_id, CLICK_JS) {
                    Ok(Some(v)) if v.as_str() == Some("clicked") => {
                        claimed = true;
                        return true;
                    }
                    _ => {}
                }
                if let Ok(Some(v)) = ctx.client.evaluate_in_target(&target_id, READ_TEXT_JS) {
                    if let Some(t) = v.as_str() {
                        let clipped: String = t.chars().take(500).collect();
                        if !clipped.is_empty() {
                            last_text = clipped;
                        }
                        if last_text.contains("已领取")
                            || last_text.to_lowercase().contains("claimed")
                        {
                            return true;
                        }
                    }
                }
                false
            });

            if claimed {
                let text_deadline = ctx.sub_deadline(ctx.timeouts.settle_timeout());
                let mut last_text: Option<String> = None;
                let _ = poll_until(text_deadline, interval, || {
                    match ctx.client.evaluate_in_target(&target_id, READ_TEXT_JS) {
                        Ok(Some(v)) => {
                            if let Some(t) = v.as_str() {
                                let clipped: String = t.chars().take(500).collect();
                                let non_empty = !clipped.is_empty();
                                last_text = Some(clipped);
                                return non_empty;
                            }
                            false
                        }
                        _ => false,
                    }
                });
                if let Some(t) = last_text {
                    iframe_text = t;
                }
            } else if !last_text.is_empty() {
                iframe_text = last_text;
            }
        }

        let _ = ctx.client.evaluate(CLOSE_JS);

        let already = !claimed
            && (iframe_text.contains("已领取")
                || iframe_text.to_lowercase().contains("claimed")
                || !has_claimable);
        if claimed || already {
            if already {
                CheckinOutcome::already_with_note("无可领活动")
            } else {
                let pts = parse_points(&iframe_text).unwrap_or(100);
                CheckinOutcome::claimed(pts, PointsUnit::Credits)
            }
        } else if !url.is_empty() {
            CheckinOutcome::failed("未找到可领取按钮")
        } else {
            CheckinOutcome::failed("当前账号未开启签到活动")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use crate::present;
    use crate::strategy::{fast_timeouts, MockCdpClient};
    use serde_json::json;

    fn run_qoder_at(
        status: Value,
        click: &'static str,
        text: &'static str,
        now_minutes: u32,
    ) -> CheckinOutcome {
        let mut client = MockCdpClient::new(move |expr, ctx_id| {
            if expr == READY_EXPR {
                return Ok(Some(json!(true)));
            }
            if expr == AUTH_EXPR {
                return Ok(Some(json!("signed-in")));
            }
            if expr == STATUS_JS {
                return Ok(Some(status.clone()));
            }
            if expr == OPEN_JS {
                return Ok(Some(json!("opened")));
            }
            if expr == CLOSE_JS {
                return Ok(None);
            }
            if expr == CLICK_JS {
                return Ok(Some(json!(click)));
            }
            if expr == READ_TEXT_JS && ctx_id.is_some() {
                return Ok(Some(json!(text)));
            }
            Ok(Some(Value::Null))
        });
        client.targets = vec![(
            "child".into(),
            "https://activity.example.com/checkin".into(),
        )];
        let timeouts = fast_timeouts();
        let mut ctx = CheckinContext {
            client: &mut client,
            timeouts: &timeouts,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            now_minutes,
        };
        QoderStrategy.checkin(&mut ctx)
    }

    fn run_qoder(status: Value, click: &'static str, text: &'static str) -> CheckinOutcome {
        run_qoder_at(status, click, text, 10 * 60 + 5)
    }

    #[test]
    fn before_ten_without_claimable_is_not_ready_not_already_claimed() {
        let outcome = run_qoder_at(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": false}),
            "none",
            "",
            9 * 60 + 59,
        );
        assert_eq!(present::render(&outcome), "未到领取时间（10:00 后开放）");
        assert!(!outcome.ok());
        assert_eq!(outcome.status_str(), "not_ready");
    }

    #[test]
    fn claimed_message() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": true}),
            "clicked",
            "签到成功 100 积分",
        );
        assert_eq!(present::render(&outcome), "签到成功 +100 Credits");
    }

    #[test]
    fn already_claimed_without_claimable() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": false}),
            "none",
            "",
        );
        assert_eq!(present::render(&outcome), "今日已签（无可领活动）");
    }

    #[test]
    fn already_text_contains_claimed() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": true}),
            "none",
            "今日已领取 100 积分",
        );
        assert_eq!(present::render(&outcome), "今日已签（无可领活动）");
    }

    #[test]
    fn already_text_contains_claimed_english() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": true}),
            "none",
            "Claim 100 Credits Daily\n15:36:03\nClaimed",
        );
        assert_eq!(present::render(&outcome), "今日已签（无可领活动）");
    }

    #[test]
    fn claimed_english_uses_credits_number() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": true}),
            "clicked",
            "Claim 100 Credits Daily\n15:36:03\n+ 100 Credits\nClaimed",
        );
        assert_eq!(present::render(&outcome), "签到成功 +100 Credits");
    }

    #[test]
    fn button_missing() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": true}),
            "none",
            "活动进行中",
        );
        assert_eq!(present::render(&outcome), "未找到可领取按钮");
    }

    #[test]
    fn no_campaign_activity() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "", "hasClaimableCampaign": true}),
            "none",
            "",
        );
        assert_eq!(present::render(&outcome), "当前账号未开启签到活动");
    }

    #[test]
    fn null_status_is_treated_as_failure() {
        let outcome = run_qoder(Value::Null, "none", "");
        assert_eq!(present::render(&outcome), "获取活动状态为空");
        assert!(!outcome.ok());
    }

    #[test]
    fn status_failure() {
        let mut client = MockCdpClient::new(|expr, _| {
            if expr == READY_EXPR {
                Ok(Some(json!(true)))
            } else if expr == AUTH_EXPR {
                Ok(Some(json!("signed-in")))
            } else {
                Err(crate::cdp::CdpError::NoValue)
            }
        });
        let timeouts = fast_timeouts();
        let mut ctx = CheckinContext {
            client: &mut client,
            timeouts: &timeouts,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            now_minutes: 10 * 60 + 5,
        };
        let outcome = QoderStrategy.checkin(&mut ctx);
        assert_eq!(present::render(&outcome), "获取活动状态失败");
    }
}
