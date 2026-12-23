//! 连接耗时六段计时（P-04，实施方案 §4.2）。
//!
//! 只落一行 `target="connect"` 的结构化日志，不进 `AppState`、不改 DTO：
//! 诊断页的「模块」下拉里选 `connect` 就能看到，避免为了一个指标扩一圈 API。
//!
//! 六段与总耗时的关系：`total` 包含未分段的开销（UAC 等待、停旧实例、接管系统代理），
//! 所以六段之和 ≤ 总量，差值即「其它」，不硬造第七段。

use vane_core_manager::StartReport;

/// 日志目标：诊断页按模块过滤用的就是它。
pub const CONNECT_TARGET: &str = "connect";

/// 一段连接的六段耗时快照（毫秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectTimingSummary {
    pub total_ms: u64,
    pub read_meta_ms: u64,
    pub select_ms: u64,
    pub hydrate_ms: u64,
    pub config_ms: u64,
    pub spawn_ms: u64,
    pub listen_ms: u64,
    /// 内核启动轮数（geo 规则重试时 >1）。
    pub attempts: u32,
    /// 自动模式因凭据缺失跳过的线路数。
    pub credential_skipped: usize,
}

impl ConnectTimingSummary {
    /// 单行摘要：顺序固定，便于人工对比与脚本解析。
    pub fn line(&self) -> String {
        format!(
            "总={}ms 读元数据={}ms 选路={}ms 水合={}ms 生成配置={}ms 启动={}ms 就绪={}ms 尝试={} 凭据跳过={}",
            self.total_ms,
            self.read_meta_ms,
            self.select_ms,
            self.hydrate_ms,
            self.config_ms,
            self.spawn_ms,
            self.listen_ms,
            self.attempts,
            self.credential_skipped
        )
    }
}

/// 记录一次连接的分段计时。
///
/// 用法：`start()` → 各段结束时 `mark_*` → 成功 `log_success` / 失败 `log_failure`。
#[derive(Debug)]
pub struct ConnectTiming {
    started: std::time::Instant,
    read_meta: Option<std::time::Duration>,
    select: Option<std::time::Duration>,
    hydrate: Option<std::time::Duration>,
    config: Option<std::time::Duration>,
    spawn_ms: u64,
    listen_ms: u64,
    attempts: u32,
    credential_skipped: usize,
}

impl ConnectTiming {
    pub fn start() -> Self {
        Self {
            started: std::time::Instant::now(),
            read_meta: None,
            select: None,
            hydrate: None,
            config: None,
            spawn_ms: 0,
            listen_ms: 0,
            attempts: 0,
            credential_skipped: 0,
        }
    }

    /// 记录「从启动到该段结束」的累计耗时（而不是段内耗时）。
    ///
    /// 这样即使调用点之间还有别的开销，每段也都不会被重复计算。
    fn mark(&mut self) -> std::time::Duration {
        self.started.elapsed()
    }

    pub fn mark_read_meta(&mut self) {
        self.read_meta = Some(self.mark());
    }

    pub fn mark_select(&mut self) {
        self.select = Some(self.mark());
    }

    pub fn mark_hydrate(&mut self) {
        self.hydrate = Some(self.mark());
    }

    pub fn mark_config(&mut self) {
        self.config = Some(self.mark());
    }

    /// 合并内核侧的 config/spawn/listen 累加值。
    ///
    /// 注意这里用「增量累加」而不是覆盖：`config` 段既有内存 dry-run
    /// （`validate_start`）也有内核侧的真实生成与落盘。
    pub fn apply_start_report(&mut self, report: &StartReport) {
        self.config = self
            .config
            .map(|value| value + std::time::Duration::from_millis(report.timing.config_ms));
        self.spawn_ms += report.timing.spawn_ms;
        self.listen_ms += report.timing.listen_ms;
        self.attempts = report.timing.attempts;
    }

    pub fn skipped_credential(&mut self, count: usize) {
        self.credential_skipped = count;
    }

    pub fn summary(&self) -> ConnectTimingSummary {
        let total_ms = self.started.elapsed().as_millis() as u64;
        ConnectTimingSummary {
            total_ms,
            read_meta_ms: ms(self.read_meta),
            // 选路段是「到 select 结束」的累计值，要减去之前累计的读元数据段，
            // 才是真正的段内耗时。
            select_ms: ms(self.select).saturating_sub(ms(self.read_meta)),
            hydrate_ms: ms(self.hydrate).saturating_sub(ms(self.select)),
            config_ms: ms(self.config).saturating_sub(ms(self.hydrate)),
            spawn_ms: self.spawn_ms,
            listen_ms: self.listen_ms,
            attempts: self.attempts,
            credential_skipped: self.credential_skipped,
        }
    }

    pub fn log_success(&self, node: &str) {
        let summary = self.summary();
        if summary.attempts > 1 {
            tracing::warn!(
                target: CONNECT_TARGET,
                "geo 规则启动失败后重试成功，attempts={}",
                summary.attempts
            );
        }
        tracing::info!(
            target: CONNECT_TARGET,
            total_ms = summary.total_ms,
            read_meta_ms = summary.read_meta_ms,
            select_ms = summary.select_ms,
            hydrate_ms = summary.hydrate_ms,
            config_ms = summary.config_ms,
            spawn_ms = summary.spawn_ms,
            listen_ms = summary.listen_ms,
            attempts = summary.attempts,
            credential_skipped = summary.credential_skipped,
            node,
            "{}",
            summary.line()
        );
    }

    /// 启动失败：只记已采集到的段，未发生的段记 0，并标出失败阶段。
    pub fn log_failure(&self, stage: &'static str, error: &str) {
        let summary = self.summary();
        tracing::error!(
            target: CONNECT_TARGET,
            stage,
            total_ms = summary.total_ms,
            read_meta_ms = summary.read_meta_ms,
            select_ms = summary.select_ms,
            hydrate_ms = summary.hydrate_ms,
            credential_skipped = summary.credential_skipped,
            "{}",
            error
        );
    }
}

fn ms(value: Option<std::time::Duration>) -> u64 {
    value.map(|value| value.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vane_core_manager::StartPhaseTiming;

    #[test]
    fn summary_line_has_six_segments_in_fixed_order() {
        let mut timing = ConnectTiming::start();
        timing.mark_read_meta();
        timing.mark_select();
        timing.mark_hydrate();
        timing.mark_config();
        timing.apply_start_report(&StartReport {
            included: 1,
            skipped: 0,
            timing: StartPhaseTiming {
                config_ms: 5,
                spawn_ms: 7,
                listen_ms: 3,
                attempts: 1,
            },
        });
        timing.skipped_credential(1);
        let summary = timing.summary();
        let line = summary.line();
        for label in [
            "总=",
            "读元数据=",
            "选路=",
            "水合=",
            "生成配置=",
            "启动=",
            "就绪=",
            "尝试=",
            "凭据跳过=",
        ] {
            assert!(line.contains(label), "{line}");
        }
        assert_eq!(summary.attempts, 1);
        assert_eq!(summary.credential_skipped, 1);
        assert!(summary.total_ms >= summary.read_meta_ms);
    }

    #[test]
    fn geo_retry_accumulates_instead_of_overwriting() {
        let mut timing = ConnectTiming::start();
        timing.mark_read_meta();
        timing.mark_select();
        timing.mark_hydrate();
        timing.mark_config();
        // 第一轮：dry-run 已记入 config 段（含 validate_start 的耗时）
        let first = timing.summary().config_ms;
        timing.apply_start_report(&StartReport {
            included: 1,
            skipped: 0,
            timing: StartPhaseTiming {
                config_ms: 10,
                spawn_ms: 2,
                listen_ms: 4,
                attempts: 1,
            },
        });
        timing.apply_start_report(&StartReport {
            included: 1,
            skipped: 0,
            timing: StartPhaseTiming {
                config_ms: 20,
                spawn_ms: 6,
                listen_ms: 8,
                attempts: 2,
            },
        });
        let summary = timing.summary();
        // 两轮相加，且 attempts 取最大（实际启动轮数）
        assert_eq!(summary.spawn_ms, 8);
        assert_eq!(summary.listen_ms, 12);
        assert_eq!(summary.attempts, 2);
        assert!(summary.config_ms >= first + 30, "{}", summary.config_ms);
    }
}
