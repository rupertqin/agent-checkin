//! 领域模型：应用规格与结构化签到结果，不依赖任何 IO。

/// 积分单位，决定展示文案中的后缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointsUnit {
    Points,
    Credits,
}

/// 签到结果状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeKind {
    /// 本次实际完成签到。
    Claimed,
    /// 今日已签；`note` 用于“缓存命中”“无可领活动”等补充说明。
    AlreadyClaimed { note: Option<String> },
    /// 失败，携带可读错误信息。
    Failed { message: String },
}

/// 结构化签到结果，展示层据此渲染文案，缓存层据此记录状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckinOutcome {
    pub kind: OutcomeKind,
    pub points: Option<i64>,
    pub streak_days: Option<i64>,
    pub remaining: Option<String>,
    pub unit: Option<PointsUnit>,
}

impl CheckinOutcome {
    pub fn claimed(points: i64, unit: PointsUnit) -> Self {
        Self {
            kind: OutcomeKind::Claimed,
            points: Some(points),
            streak_days: None,
            remaining: None,
            unit: Some(unit),
        }
    }

    pub fn already_claimed(points: i64, unit: PointsUnit) -> Self {
        Self {
            kind: OutcomeKind::AlreadyClaimed { note: None },
            points: Some(points),
            streak_days: None,
            remaining: None,
            unit: Some(unit),
        }
    }

    pub fn already_with_note(note: impl Into<String>) -> Self {
        Self {
            kind: OutcomeKind::AlreadyClaimed {
                note: Some(note.into()),
            },
            points: None,
            streak_days: None,
            remaining: None,
            unit: None,
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            kind: OutcomeKind::Failed {
                message: message.into(),
            },
            points: None,
            streak_days: None,
            remaining: None,
            unit: None,
        }
    }

    pub fn with_progress(mut self, remaining: Option<String>, streak_days: Option<i64>) -> Self {
        self.remaining = remaining;
        self.streak_days = streak_days;
        self
    }

    pub fn ok(&self) -> bool {
        !matches!(self.kind, OutcomeKind::Failed { .. })
    }

    /// 写入缓存的稳定状态标识，兼容旧版仅含 `ok` 布尔字段的数据。
    pub fn status_str(&self) -> &'static str {
        match self.kind {
            OutcomeKind::Claimed => "claimed",
            OutcomeKind::AlreadyClaimed { .. } => "already_claimed",
            OutcomeKind::Failed { .. } => "failed",
        }
    }
}

/// 应用规格：默认值内置，可被配置文件覆盖。
#[derive(Debug, Clone)]
pub struct AppSpec {
    pub key: String,
    pub name: String,
    pub app_path: String,
    pub binary_path: String,
    pub port: u16,
    pub url_keywords: Vec<String>,
}
