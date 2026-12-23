//! 数据库行模型。

use vane_config_ir::ProxyNode;

#[derive(Debug, Clone)]
pub struct SubscriptionRecord {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub user_agent: Option<String>,
    /// 0 表示不自动更新。
    pub update_interval_min: i64,
    /// 手动启用/禁用：禁用后不参与定时自动更新（显式刷新仍可用）。
    pub enabled: bool,
    /// 下载订阅内容时是否经本地代理（订阅地址被墙时用）。
    pub via_proxy: bool,
    /// 订阅配置代次：URL、UA、下载路线和原样配置变化时递增。
    /// 刷新提交必须匹配开始时的代次，防止旧结果覆盖用户的新配置。
    pub config_revision: i64,
    pub last_updated_at: Option<i64>,
    /// 连续拉取失败次数（成功一次即清零）。用于自动更新的失败退避。
    pub consecutive_failures: i64,
    /// 最近一次失败时间（Unix 秒）；None 表示从未失败过。
    pub last_failure_at: Option<i64>,
    /// 最近一次失败原因（截断存储，供界面提示）。
    pub last_error: Option<String>,
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub total_bytes: u64,
    /// Unix 秒。
    pub expire_at: Option<i64>,
    /// 订阅配置的使用方式：rewrite（应用重写规则与策略组）/ passthrough（原样透传）。
    pub clash_mode: String,
    /// 订阅自带的策略组（JSON 文本）；None = 该订阅不是 Clash YAML 或没有策略组。
    pub clash_groups: Option<String>,
    /// 订阅自带的规则（每行一条，换行分隔）。
    pub clash_rules: Option<String>,
    /// 订阅声明的规则集数量（内容需另行下载，本应用只透传数量）。
    pub clash_providers: i64,
}

#[derive(Debug, Clone)]
pub struct NodeRecord {
    pub id: i64,
    pub subscription_id: Option<i64>,
    pub fingerprint: String,
    pub node: ProxyNode,
    /// 最近一次测速延迟；None 表示未测速或最近一次测速失败（结合 `probed_at` 区分）。
    pub latency_ms: Option<u32>,
    /// 最近一次测速时间（Unix 秒）；None 表示从未测速。
    pub probed_at: Option<i64>,
    /// 导入/订阅有效状态，与测速成功或失败无关。
    pub alive: bool,
}

#[derive(Debug, Clone)]
pub struct KernelRecord {
    /// 内核 id（当前只有 "mihomo"）。
    pub id: String,
    pub version: Option<String>,
    pub bin_path: String,
    pub enabled: bool,
}
