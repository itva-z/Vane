//! 换线记录：原因、故障起点与候选探测结果。
//!
//! 这些类型只描述“发生了什么”，不依赖 `AppState` 或网络栈：
//! - 诊断页用它展示可解释的切换时间线；
//! - 运行日志用它落结构化字段，事后能统计换线频率、原因和候选结果；
//! - 测试可以直接构造事件，不必启动内核。

use serde::Serialize;

/// 切换时间线保留条数。
pub const SWITCH_HISTORY_LIMIT: usize = 20;

/// 单条记录保留的候选结果上限（池最大 8，留出扩池余量）。
pub const CANDIDATE_LIMIT: usize = 10;

/// 单个候选的探测结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CandidateProbe {
    pub id: i64,
    pub name: String,
    /// 成功时的端到端延迟；失败为 None。
    #[serde(default)]
    pub latency_ms: Option<u32>,
    /// 失败分类（`node_unreachable` / `controller_unavailable` 等），不含 URL 与凭据。
    #[serde(default)]
    pub error: Option<String>,
}

impl CandidateProbe {
    pub fn alive(id: i64, name: impl Into<String>, latency_ms: u32) -> Self {
        Self {
            id,
            name: name.into(),
            latency_ms: Some(latency_ms),
            error: None,
        }
    }

    pub fn failed(id: i64, name: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            latency_ms: None,
            error: Some(error.into()),
        }
    }

    /// 日志里的一行摘要：`name=50ms` / `name=node_unreachable`。
    pub fn label(&self) -> String {
        match (self.latency_ms, self.error.as_deref()) {
            (Some(ms), _) => format!("{}={ms}ms", self.name),
            (None, Some(error)) => format!("{}={error}", self.name),
            (None, None) => self.name.clone(),
        }
    }
}

/// 一次换线的完整记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SwitchRecord {
    pub reason: String,
    pub at: u64,
    #[serde(default)]
    pub latency_delta_ms: Option<i64>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    /// 当前出口第一次探测失败的时间（Unix 秒）。
    /// 手动切换、订阅刷新、节点删除等非故障触发时为触发时刻。
    #[serde(default)]
    pub failure_started_at: Option<u64>,
    /// 触发时的连续失败次数（0 = 非故障触发）。
    #[serde(default)]
    pub failures: u32,
    /// 本次换线尝试过的候选，按尝试顺序；最多 [`CANDIDATE_LIMIT`] 条。
    #[serde(default)]
    pub candidates: Vec<CandidateProbe>,
}

/// 构造一条待写入缓存与日志的换线事件。
#[derive(Debug, Clone)]
pub struct SwitchEvent {
    pub reason: String,
    pub from: Option<String>,
    pub to: String,
    pub latency_delta_ms: Option<i64>,
    pub failure_started_at: Option<u64>,
    pub failures: u32,
    pub candidates: Vec<CandidateProbe>,
}

impl SwitchEvent {
    pub fn new(reason: impl Into<String>, from: Option<String>, to: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            from,
            to: to.into(),
            latency_delta_ms: None,
            failure_started_at: None,
            failures: 0,
            candidates: Vec::new(),
        }
    }

    /// 故障起点与连续失败次数。
    pub fn cause(mut self, failure_started_at: Option<u64>, failures: u32) -> Self {
        self.failure_started_at = failure_started_at;
        self.failures = failures;
        self
    }

    pub fn latency_delta(mut self, latency_delta_ms: Option<i64>) -> Self {
        self.latency_delta_ms = latency_delta_ms;
        self
    }

    pub fn candidates(mut self, candidates: Vec<CandidateProbe>) -> Self {
        self.candidates = candidates.into_iter().take(CANDIDATE_LIMIT).collect();
        self
    }

    /// 固定时间戳后转成可缓存的记录；`at` 由调用方传入，测试可控。
    pub fn into_record(self, at: u64) -> SwitchRecord {
        SwitchRecord {
            reason: self.reason,
            at,
            latency_delta_ms: self.latency_delta_ms,
            from: self.from,
            to: Some(self.to),
            failure_started_at: self.failure_started_at,
            failures: self.failures,
            candidates: self.candidates,
        }
    }
}

/// Unix 秒。时间戳只用于展示与排序，不参与决策。
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_label_keeps_latency_or_error() {
        let ok = CandidateProbe::alive(1, "A", 50);
        let failed = CandidateProbe::failed(2, "B", "node_unreachable");
        assert_eq!(ok.label(), "A=50ms");
        assert_eq!(failed.label(), "B=node_unreachable");
    }

    #[test]
    fn event_into_record_keeps_cause_and_candidates() {
        let record = SwitchEvent::new("failover", Some("old".into()), "new")
            .cause(Some(1_700_000_000), 3)
            .latency_delta(Some(-20))
            .candidates(vec![
                CandidateProbe::failed(1, "A", "node_unreachable"),
                CandidateProbe::alive(2, "B", 40),
            ])
            .into_record(1_700_000_030);
        assert_eq!(record.reason, "failover");
        assert_eq!(record.at, 1_700_000_030);
        assert_eq!(record.from.as_deref(), Some("old"));
        assert_eq!(record.to.as_deref(), Some("new"));
        assert_eq!(record.failure_started_at, Some(1_700_000_000));
        assert_eq!(record.failures, 3);
        assert_eq!(record.latency_delta_ms, Some(-20));
        assert_eq!(record.candidates.len(), 2);
    }

    #[test]
    fn candidate_list_is_capped() {
        let many: Vec<_> = (0..CANDIDATE_LIMIT + 5)
            .map(|id| CandidateProbe::alive(id as i64, format!("n{id}"), 10))
            .collect();
        let record = SwitchEvent::new("pool-exhausted", None, "n0")
            .candidates(many)
            .into_record(1);
        assert_eq!(record.candidates.len(), CANDIDATE_LIMIT);
    }
}
