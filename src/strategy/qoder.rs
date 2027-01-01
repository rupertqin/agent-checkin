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

/// 注入活动弹窗 URL 后再执行打开脚本，使其只认与活动同源的 iframe。
fn open_js(campaign_url: &str) -> String {
    let url = serde_json::to_string(campaign_url).unwrap_or_else(|_| "\"\"".to_string());
    format!("window.__ACH_CAMPAIGN_URL__={url};{OPEN_JS}")
}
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
        binary_path: "/Applications/Qoder CN.app/Contents/MacOS/Qoder CN".into(),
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
        binary_path: "/Applications/Qoder.app/Contents/MacOS/Qoder".into(),
        port: 19225,
        url_keywords: vec!["qoder-app://renderer".into(), "qoder".into()],
        bundle_ids: vec!["com.qoder.app".into()],
        aliases: vec!["Qoder".into()],
    }
}

fn is_external_frame(url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && !url.starts_with("qoder")
        && !url.starts_with("devtools")
}

/// 取 URL 的 host（含端口），用于优先选择与活动弹窗 URL 同源的 iframe / page 目标，
/// 避免把页面上其他第三方 iframe 当成签到活动页。
fn host_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    (!authority.is_empty()).then_some(authority)
}

fn matches_campaign(url: &str, campaign_url: &str) -> bool {
    match (host_of(url), host_of(campaign_url)) {
        (Some(a), Some(b)) => a == b,
        // 未能从状态接口拿到活动 URL 时，所有外部活动页都是候选。
        _ => campaign_url.is_empty() || host_of(campaign_url).is_none(),
    }
}

/// 外部 frame / target 按与活动 URL 的 host 匹配度排序，同源优先；未能识别时保持原顺序。
fn prioritize_by_campaign(
    items: impl Iterator<Item = (String, String)>,
    campaign_url: &str,
) -> Vec<(String, String)> {
    let mut list: Vec<(String, String)> = items
        .filter(|(_, u)| is_external_frame(u))
        .collect();
    list.sort_by_key(|(_, u)| usize::from(!matches_campaign(u, campaign_url)));
    list
}

fn is_already_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    text.contains("已领取")
        || text.contains("无可领活动")
        || lower.contains("claimed")
        || lower.contains("no claimable")
}

/// 在给定表达式求值器上尝试点击领取按钮并读取页面文本；返回是否成功点击。
fn inspect_context(
    eval: &mut impl FnMut(&str) -> Result<Option<Value>, crate::cdp::CdpError>,
    interval: std::time::Duration,
    click_deadline: std::time::Instant,
    text_deadline: std::time::Instant,
    click_diag: &mut Option<String>,
    iframe_text: &mut String,
) -> bool {
    let mut last_text = String::new();
    let mut claimed = false;
    let _ = poll_until(click_deadline, interval, || {
        match eval(CLICK_JS) {
            Ok(Some(v)) if v.as_str() == Some("clicked") => {
                claimed = true;
                return true;
            }
            Ok(Some(v)) => {
                if let Some(s) = v.as_str().filter(|s| s.starts_with("DIAG:")) {
                    *click_diag = Some(s[5..].to_string());
                }
            }
            _ => {}
        }
        if let Ok(Some(v)) = eval(READ_TEXT_JS) {
            if let Some(t) = v.as_str() {
                let clipped: String = t.chars().take(500).collect();
                if !clipped.is_empty() {
                    last_text = clipped;
                }
                if is_already_text(&last_text) {
                    return true;
                }
            }
        }
        false
    });

    if claimed {
        let mut after_click: Option<String> = None;
        let _ = poll_until(text_deadline, interval, || {
            match eval(READ_TEXT_JS) {
                Ok(Some(v)) => {
                    if let Some(t) = v.as_str() {
                        let clipped: String = t.chars().take(500).collect();
                        let non_empty = !clipped.is_empty();
                        after_click = Some(clipped);
                        return non_empty;
                    }
                    false
                }
                _ => false,
            }
        });
        if let Some(t) = after_click {
            *iframe_text = t;
        }
    } else if !last_text.is_empty() {
        *iframe_text = last_text;
    }
    claimed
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

        // 若活动弹窗已作为独立 page 窗口打开（如权益中心弹窗），直接复用，不再重复点菜单。
        let mut pages = ctx.client.page_targets().unwrap_or_default();
        let campaign_page_open = prioritize_by_campaign(pages.iter().cloned(), &url)
            .iter()
            .any(|(_, u)| matches_campaign(u, &url));
        if !campaign_page_open {
            match ctx.client.evaluate(&open_js(&url)) {
                Ok(Some(v)) => {
                    if let Some(s) = v.as_str().filter(|s| s.starts_with("ERR:")) {
                        // 活动页可能是独立 page 窗口而非 iframe：重新检查 page 目标。
                        pages = ctx.client.page_targets().unwrap_or_default();
                        if !prioritize_by_campaign(pages.iter().cloned(), &url)
                            .iter()
                            .any(|(_, u)| matches_campaign(u, &url))
                        {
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
        }

        // 轮询等待活动 iframe / OOPIF / 独立 page 目标出现。
        let frames_deadline = ctx.sub_deadline(ctx.timeouts.settle_timeout());
        let mut frames: Vec<(String, String)> = Vec::new();
        let mut targets: Vec<(String, String)> = Vec::new();
        let _ = poll_until(frames_deadline, interval, || {
            frames = ctx.client.frame_urls().unwrap_or_default();
            targets = ctx.client.iframe_targets().unwrap_or_default();
            pages = ctx.client.page_targets().unwrap_or_default();
            frames.iter().any(|(_, u)| is_external_frame(u))
                || targets.iter().any(|(_, u)| is_external_frame(u))
                || pages.iter().any(|(_, u)| is_external_frame(u))
        });

        let mut claimed = false;
        let mut iframe_text = String::new();
        let mut click_diag: Option<String> = None;
        let mut seen_urls: HashSet<String> = HashSet::new();
        let click_deadline = ctx.sub_deadline(ctx.timeouts.bridge_timeout());
        let text_deadline = ctx.sub_deadline(ctx.timeouts.settle_timeout());

        for (frame_id, frame_url) in prioritize_by_campaign(frames.into_iter(), &url) {
            seen_urls.insert(frame_url.clone());
            let Ok(Some(cid)) = ctx.client.isolated_context(&frame_id, WORLD_NAME) else {
                continue;
            };
            let mut eval = |expr: &str| ctx.client.evaluate_in(expr, Some(cid));
            if inspect_context(
                &mut eval,
                interval,
                click_deadline,
                text_deadline,
                &mut click_diag,
                &mut iframe_text,
            ) {
                claimed = true;
                break;
            }
            if is_already_text(&iframe_text) {
                break;
            }
        }

        let target_iter = targets
            .into_iter()
            .filter(|(_, u)| !seen_urls.contains(u));
        if !claimed && !is_already_text(&iframe_text) {
            for (target_id, target_url) in prioritize_by_campaign(target_iter, &url) {
                seen_urls.insert(target_url.clone());
                let mut eval = |expr: &str| ctx.client.evaluate_in_target(&target_id, expr);
                if inspect_context(
                    &mut eval,
                    interval,
                    click_deadline,
                    text_deadline,
                    &mut click_diag,
                    &mut iframe_text,
                ) {
                    claimed = true;
                    break;
                }
                if is_already_text(&iframe_text) {
                    break;
                }
            }
        }

        // 独立 page 窗口中的活动弹窗（例如「Exclusive activity benefits」）。
        let page_iter = pages.into_iter().filter(|(_, u)| !seen_urls.contains(u));
        if !claimed && !is_already_text(&iframe_text) {
            for (page_id, page_url) in prioritize_by_campaign(page_iter, &url) {
                seen_urls.insert(page_url.clone());
                let mut eval = |expr: &str| ctx.client.evaluate_in_target(&page_id, expr);
                if inspect_context(
                    &mut eval,
                    interval,
                    click_deadline,
                    text_deadline,
                    &mut click_diag,
                    &mut iframe_text,
                ) {
                    claimed = true;
                    break;
                }
                if is_already_text(&iframe_text) {
                    break;
                }
            }
        }

        let _ = ctx.client.evaluate(CLOSE_JS);

        // 只有页面文本明确显示「已领取 / Claimed」才认定为今日已签；
        // 不能仅凭 hasClaimableCampaign=false 就写绿色「今日已签」。
        let already = !claimed && is_already_text(&iframe_text);
        if claimed {
            let pts = parse_points(&iframe_text).unwrap_or(100);
            CheckinOutcome::claimed(pts, PointsUnit::Credits)
        } else if already {
            CheckinOutcome::already_with_note("无可领活动")
        } else if !url.is_empty() || !seen_urls.is_empty() {
            crate::log::warn(
                "qoder",
                &format!(
                    "未找到可领取按钮 url={url} has_claimable={has_claimable} iframe_text={iframe_text:?} buttons={click_diag:?} targets={seen_urls:?}"
                ),
            );
            CheckinOutcome::failed("未找到可领取按钮")
        } else {
            crate::log::warn(
                "qoder",
                &format!(
                    "当前账号未开启签到活动 url={url} has_claimable={has_claimable} buttons={click_diag:?}"
                ),
            );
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
            if expr.ends_with(OPEN_JS) {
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
            ops: None,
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
    fn has_claimable_false_without_claim_text_is_not_green_already_claimed() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": false}),
            "none",
            "",
        );
        assert_eq!(present::render(&outcome), "未找到可领取按钮");
        assert_eq!(outcome.status_str(), "failed");
        assert!(!outcome.ok());
    }

    #[test]
    fn has_claimable_false_with_claim_button_still_claims() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": false}),
            "clicked",
            "Claim 100 Credits Daily\n+ 100 Credits",
        );
        assert_eq!(present::render(&outcome), "签到成功 +100 Credits");
    }

    #[test]
    fn claim_button_in_separate_page_target_is_clicked() {
        let status = json!({"campaignPopupUrl": "https://activity.qoder.com/popup", "hasClaimableCampaign": false});
        let mut client = MockCdpClient::new(move |expr, _| {
            if expr == READY_EXPR {
                Ok(Some(json!(true)))
            } else if expr == AUTH_EXPR {
                Ok(Some(json!("signed-in")))
            } else if expr == STATUS_JS {
                Ok(Some(status.clone()))
            } else if expr.ends_with(OPEN_JS) {
                Ok(Some(json!("ERR:活动页面未加载")))
            } else if expr == CLICK_JS {
                Ok(Some(json!("clicked")))
            } else if expr == READ_TEXT_JS {
                Ok(Some(json!("Claim 100 Credits Daily\n+ 100 Credits")))
            } else {
                Ok(None)
            }
        });
        client.pages = vec![(
            "popup".into(),
            "https://activity.qoder.com/popup".into(),
        )];
        let timeouts = fast_timeouts();
        let mut ctx = CheckinContext {
            client: &mut client,
            timeouts: &timeouts,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            now_minutes: 16 * 60 + 31,
            ops: None,
        };
        let outcome = QoderStrategy.checkin(&mut ctx);
        assert_eq!(present::render(&outcome), "签到成功 +100 Credits");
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
        let status = json!({"campaignPopupUrl": "", "hasClaimableCampaign": true});
        let mut client = MockCdpClient::new(move |expr, _| {
            if expr == READY_EXPR {
                Ok(Some(json!(true)))
            } else if expr == AUTH_EXPR {
                Ok(Some(json!("signed-in")))
            } else if expr == STATUS_JS {
                Ok(Some(status.clone()))
            } else if expr.ends_with(OPEN_JS) {
                Ok(Some(json!("opened")))
            } else {
                Ok(None)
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
        let outcome = QoderStrategy.checkin(&mut ctx);
        assert_eq!(present::render(&outcome), "当前账号未开启签到活动");
        assert!(!outcome.ok());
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
            ops: None,
        };
        let outcome = QoderStrategy.checkin(&mut ctx);
        assert_eq!(present::render(&outcome), "获取活动状态失败");
    }

    #[test]
    fn prioritize_by_campaign_prefers_same_host_iframe() {
        let items = [
            ("other".to_string(), "https://ads.example.net/banner".to_string()),
            ("qoder_page".to_string(), "qoder-app://renderer".to_string()),
            (
                "campaign".to_string(),
                "https://activity.qoder.com/checkin?from=desktop".to_string(),
            ),
        ];
        let ordered = prioritize_by_campaign(items.into_iter(), "https://activity.qoder.com/popup");
        assert_eq!(ordered[0].0, "campaign");
        assert_eq!(ordered[1].0, "other");
        assert_eq!(ordered.len(), 2);
    }

    #[test]
    fn open_js_injects_campaign_url() {
        let expr = open_js("https://activity.qoder.com/popup?x=1");
        assert!(expr.starts_with("window.__ACH_CAMPAIGN_URL__=\"https://activity.qoder.com/popup?x=1\";"));
        assert!(expr.ends_with(OPEN_JS));
    }

    #[test]
    fn click_diag_does_not_change_failure_message() {
        let outcome = run_qoder(
            json!({"campaignPopupUrl": "https://x", "hasClaimableCampaign": true}),
            "DIAG:{\"buttons\":[\"立即领取 100 积分\"]}",
            "活动进行中",
        );
        assert_eq!(present::render(&outcome), "未找到可领取按钮");
    }
}
