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
    /// 尚未到开放领取时间（与「今日已签」严格区分；不算成功，也不写失败）。
    NotReady { reason: String },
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
    /// 附加说明（如 WorkBuddy 猫猫旅行领奖/派发结果），渲染时追加到文案末尾。
    pub extra: Option<String>,
}

impl CheckinOutcome {
    pub fn claimed(points: i64, unit: PointsUnit) -> Self {
        Self {
            kind: OutcomeKind::Claimed,
            points: Some(points),
            streak_days: None,
            remaining: None,
            unit: Some(unit),
            extra: None,
        }
    }

    pub fn already_claimed(points: i64, unit: PointsUnit) -> Self {
        Self {
            kind: OutcomeKind::AlreadyClaimed { note: None },
            points: Some(points),
            streak_days: None,
            remaining: None,
            unit: Some(unit),
            extra: None,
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
            extra: None,
        }
    }

    /// 未到活动开放领取时间，例如 Qoder 10:00 前尚未开放当日积分。
    /// `ok()` 为 false（不会命中签到缓存），但不是执行失败。
    pub fn not_ready(reason: impl Into<String>) -> Self {
        Self {
            kind: OutcomeKind::NotReady {
                reason: reason.into(),
            },
            points: None,
            streak_days: None,
            remaining: None,
            unit: None,
            extra: None,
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
            extra: None,
        }
    }

    pub fn with_progress(mut self, remaining: Option<String>, streak_days: Option<i64>) -> Self {
        self.remaining = remaining;
        self.streak_days = streak_days;
        self
    }

    pub fn with_extra(mut self, extra: impl Into<String>) -> Self {
        let extra = extra.into();
        if !extra.is_empty() {
            self.extra = Some(extra);
        }
        self
    }

    pub fn ok(&self) -> bool {
        matches!(
            self.kind,
            OutcomeKind::Claimed | OutcomeKind::AlreadyClaimed { .. }
        )
    }

    /// 写入缓存的稳定状态标识，兼容旧版仅含 `ok` 布尔字段的数据。
    pub fn status_str(&self) -> &'static str {
        match self.kind {
            OutcomeKind::Claimed => "claimed",
            OutcomeKind::AlreadyClaimed { .. } => "already_claimed",
            OutcomeKind::NotReady { .. } => "not_ready",
            OutcomeKind::Failed { .. } => "failed",
        }
    }
}

/// 应用路径来源：手动选择 > 配置文件 > 自动扫描 > 内置默认路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppSource {
    /// 界面 / CLI 手动选择并持久化到状态目录 `app_paths.json`。
    Manual,
    /// 配置文件 `apps.<key>.app_path`。
    Config,
    /// 自动扫描默认应用目录匹配得到。
    Scanned,
    /// 未找到覆盖或扫描结果，回退到内置默认路径。
    Default,
}

impl AppSource {
    pub fn label(&self) -> &'static str {
        match self {
            AppSource::Manual => "手动选择",
            AppSource::Config => "配置文件",
            AppSource::Scanned => "自动扫描",
            AppSource::Default => "默认路径",
        }
    }
}

/// 应用规格：默认值内置，可被配置文件覆盖；`bundle_ids` / `aliases` 用于自动发现匹配。
#[derive(Debug, Clone)]
pub struct AppSpec {
    pub key: String,
    pub name: String,
    pub app_path: String,
    pub binary_path: String,
    pub port: u16,
    pub url_keywords: Vec<String>,
    /// 可识别的 macOS Bundle Identifier（优先按此匹配）。
    pub bundle_ids: Vec<String>,
    /// 可识别的应用文件名（不含 `.app`，忽略大小写），用于无法确认 Bundle ID 的客户端。
    pub aliases: Vec<String>,
}
