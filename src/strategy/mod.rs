//! 业务策略层：每个应用独立模块实现 `CheckinStrategy`，只依赖 CDP 抽象与领域模型。

pub mod qoder;
pub mod trae_cn;
pub mod workbuddy;
pub mod workbuddy_travel;

use std::time::{Duration, Instant};

use crate::cdp::CdpClient;
use crate::config::Timeouts;
use crate::model::CheckinOutcome;
use crate::sys::SystemOps;

pub trait CheckinStrategy: Send + Sync {
    fn checkin(&self, ctx: &mut CheckinContext) -> CheckinOutcome;
}

pub struct CheckinContext<'a> {
    pub client: &'a mut dyn CdpClient,
    pub timeouts: &'a Timeouts,
    pub deadline: Instant,
    /// 当前本地时刻（分钟数，0..1440），供策略区分「未到开放时间」与「今日已签」。
    pub now_minutes: u32,
    /// 系统操作能力（可选），供策略调用本机受限的官方 HTTPS 接口。
    pub ops: Option<&'a dyn SystemOps>,
}

impl<'a> CheckinContext<'a> {
    /// 取局部超时与全局 deadline 的较小值。
    pub fn sub_deadline(&self, timeout: Duration) -> Instant {
        let target = Instant::now() + timeout;
        if target < self.deadline {
            target
        } else {
            self.deadline
        }
    }
}

/// 条件轮询：至少执行一次 `probe`，未满足则按 interval 休眠直到 deadline。
pub fn poll_until(deadline: Instant, interval: Duration, mut probe: impl FnMut() -> bool) -> bool {
    let interval = if interval.is_zero() {
        Duration::from_millis(100)
    } else {
        interval
    };
    loop {
        if probe() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(interval.min(deadline.saturating_duration_since(now)));
    }
}

#[cfg(test)]
pub(crate) const TARGET_CONTEXT: u64 = u64::MAX;

#[cfg(test)]
pub(crate) struct MockCdpClient {
    pub handler: Box<dyn FnMut(&str, Option<u64>) -> Result<Option<serde_json::Value>, crate::cdp::CdpError>>,
    pub frames: Vec<(String, String)>,
    pub targets: Vec<(String, String)>,
    pub pages: Vec<(String, String)>,
    pub isolated: Option<u64>,
}

#[cfg(test)]
impl MockCdpClient {
    pub fn new(
        handler: impl FnMut(&str, Option<u64>) -> Result<Option<serde_json::Value>, crate::cdp::CdpError>
            + 'static,
    ) -> Self {
        Self {
            handler: Box::new(handler),
            frames: Vec::new(),
            targets: Vec::new(),
            pages: Vec::new(),
            isolated: Some(1),
        }
    }
}

#[cfg(test)]
impl CdpClient for MockCdpClient {
    fn evaluate(&mut self, expr: &str) -> Result<Option<serde_json::Value>, crate::cdp::CdpError> {
        (self.handler)(expr, None)
    }

    fn evaluate_in(
        &mut self,
        expr: &str,
        context_id: Option<u64>,
    ) -> Result<Option<serde_json::Value>, crate::cdp::CdpError> {
        (self.handler)(expr, context_id)
    }

    fn frame_urls(&mut self) -> Result<Vec<(String, String)>, crate::cdp::CdpError> {
        Ok(self.frames.clone())
    }

    fn isolated_context(
        &mut self,
        _frame_id: &str,
        _world_name: &str,
    ) -> Result<Option<u64>, crate::cdp::CdpError> {
        Ok(self.isolated)
    }

    fn iframe_targets(&mut self) -> Result<Vec<(String, String)>, crate::cdp::CdpError> {
        Ok(self.targets.clone())
    }

    fn page_targets(&mut self) -> Result<Vec<(String, String)>, crate::cdp::CdpError> {
        Ok(self.pages.clone())
    }

    fn evaluate_in_target(
        &mut self,
        _target_id: &str,
        expr: &str,
    ) -> Result<Option<serde_json::Value>, crate::cdp::CdpError> {
        (self.handler)(expr, Some(TARGET_CONTEXT))
    }
}

#[cfg(test)]
pub(crate) fn fast_timeouts() -> Timeouts {
    Timeouts {
        poll_interval_ms: 10,
        bridge_timeout_ms: 100,
        settle_timeout_ms: 100,
        ..Timeouts::default()
    }
}
