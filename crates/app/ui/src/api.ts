// Tauri 命令的类型化封装（与 crates/app/src/commands.rs 一一对应）
import { invoke as invokeRaw } from "@tauri-apps/api/core";

/** 常规命令的 IPC 超时：后端卡住时避免界面永久 loading。 */
const DEFAULT_IPC_TIMEOUT_MS = 20_000;
/** 长任务（订阅拉取、测速、备份/恢复、导出、启动内核）放宽上限。 */
const LONG_IPC_TIMEOUT_MS = 120_000;
/** 应用自更新要下载约 40MB 安装包，慢速网络下不能按 120 秒掐断。 */
const APP_UPDATE_IPC_TIMEOUT_MS = 30 * 60_000;

function invoke<T>(
  cmd: string,
  args?: Record<string, unknown>,
  timeoutMs = DEFAULT_IPC_TIMEOUT_MS,
): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => {
      reject(new Error(`操作超时（${cmd}，${Math.round(timeoutMs / 1000)} 秒）`));
    }, timeoutMs);
    invokeRaw<T>(cmd, args).then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

export interface SubscriptionDto {
  id: number;
  name: string;
  url: string;
  user_agent: string | null;
  update_interval_min: number;
  /** 手动启用/禁用：禁用后不参与定时自动更新（手动「更新」仍可用）。 */
  enabled: boolean;
  /** 下载订阅内容是否经本地代理（订阅地址被墙时用）。 */
  via_proxy: boolean;
  last_updated_at: number | null;
  /** 连续拉取失败次数（成功一次即清零）。 */
  consecutive_failures: number;
  /** 最近一次失败时间（Unix 秒）。 */
  last_failure_at: number | null;
  /** 最近一次失败原因（已脱敏、截断）。 */
  last_error: string | null;
  /** 失败退避结束时间（Unix 秒）：到点前不再自动更新。 */
  next_attempt_at: number | null;
  upload_bytes: number;
  download_bytes: number;
  total_bytes: number;
  expire_at: number | null;
  /** 订阅配置的使用方式：rewrite（应用重写）/ passthrough（原样透传）。 */
  clash_mode: ClashMode;
  /** 订阅自带的策略组数量（0 = 该订阅没有策略组）。 */
  clash_groups: number;
  /** 订阅自带的规则条数。 */
  clash_rules: number;
  /** 订阅声明的规则集数量（内容需另行下载，本应用只透传数量）。 */
  clash_providers: number;
  /** 依赖规则集的规则条数（RULE-SET / SUB-RULE）：原样模式下会被剔除。 */
  clash_ruleset_rules: number;
}

/** 编辑订阅时提交的字段。 */
export interface SubscriptionUpdate {
  name: string;
  url: string;
  /** null = 用默认 UA（留空即回到默认）。 */
  user_agent: string | null;
  update_interval_min: number;
  via_proxy: boolean;
}

export type NodeAvailability =
  | "subscription_invalid"
  | "config_invalid"
  | "kernel_unsupported"
  | "credential_unavailable"
  | "unmeasured"
  | "probe_failed"
  | "available";

export interface NodeDto {
  id: number;
  subscription_id: number | null;
  name: string;
  protocol: string;
  server: string;
  port: number;
  latency_ms: number | null;
  /** 是否测速过（false = 未测速；true 且 latency_ms 为 null = 测速失败）。 */
  probed: boolean;
  alive: boolean;
  availability: NodeAvailability;
}

export interface NodeSelection {
  mode: "auto" | "manual";
  node_id: number | null;
}

export interface ImportReport {
  added: number;
  updated: number;
  errors: string[];
}

export interface RefreshReport {
  added: number;
  updated: number;
  removed: number;
  parse_errors: string[];
  /** 本次实际是否经代理下载（回退直连时为 false）。 */
  via_proxy: boolean;
  /** 回退说明：代理不可用改直连时给出。 */
  note: string | null;
  /** 订阅自带的策略组数量（用于「明确降级声明」）。 */
  clash_groups: number;
  /** 订阅自带的规则条数。 */
  clash_rules: number;
  /** 订阅声明的规则集数量。 */
  clash_providers: number;
}

export interface LatencyReport {
  fingerprint: string;
  latency_ms: number | null;
}

export interface KernelDto {
  id: string;
  registered: boolean;
  version: string | null;
  bin_path: string | null;
}

export interface HealthSnapshot {
  status: "off" | "checking" | "healthy" | "unhealthy";
  latency_ms: number | null;
  duration_ms: number | null;
  checked_at: number | null;
  consecutive_failures: number;
  error: string | null;
  /** 本轮失败但未影响整体判定的探测目标。 */
  degraded_targets: string[];
}

export interface SiteHit {
  id: string;
  at: number;
  host: string;
  port: number;
  via: string;
  outbound: string;
  /** 是否仍建立中（出现在最近一次连接快照里）；false 表示已关闭。 */
  active: boolean;
}

export interface DiagnosticEntry {
  id: number;
  timestamp: number;
  level: string;
  target: string;
  message: string;
}

/** 后端结构化错误（实施方案 §4.6）。迁移中的命令仍返回字符串，见 parseCommandError。 */
export interface CommandError {
  code: string;
  message: string;
  hint: string | null;
  retryable: boolean;
}

/** 未迁移命令的兜底错误码：界面按「未知错误」处理，不猜语义。 */
export const LEGACY_ERROR = "LEGACY_ERROR";

/**
 * 把任意 IPC 拒绝值归一化成 CommandError。
 *
 * Tauri 会把 `Result<T, CommandError>` 的 Err 原样序列化成对象；
 * 仍返回 `String` 的旧命令只会给出字符串，统一包成 LEGACY_ERROR。
 */
export function parseCommandError(error: unknown): CommandError {
  if (typeof error === "object" && error !== null && "code" in error && "message" in error) {
    const value = error as Partial<CommandError>;
    return {
      code: typeof value.code === "string" ? value.code : LEGACY_ERROR,
      message: typeof value.message === "string" ? value.message : String(value.message),
      hint: typeof value.hint === "string" ? value.hint : null,
      retryable: value.retryable === true,
    };
  }
  return {
    code: LEGACY_ERROR,
    message: typeof error === "string" ? error : String(error),
    hint: null,
    retryable: false,
  };
}

/** 内核崩溃循环统计（S-02）。 */
export interface CrashInfo {
  count: number;
  last_exit_code: number | null;
  last_exit_at: number | null;
  gave_up: boolean;
}

export type RoutingMode = "smart" | "global" | "direct";

export interface ProxyStatus {
  kernel: string | null;
  running: boolean;
  port: number;
  /** 仅单活模式：off = 未连接，single = 运行中。 */
  mode: "off" | "single";
  active: boolean;
  tun: boolean;
  routing_mode: RoutingMode;
  kernels: { id: string; running: boolean }[];
  health: HealthSnapshot;
  node_name: string | null;
  /** 磁盘上的 exe 比运行中的实例更新（换了构建没重启）。 */
  stale_build: boolean;
  /** 内核崩溃循环统计；未连接时 count=0、gave_up=false。 */
  crash: CrashInfo;
  active_node: string | null;
  desired_node: string | null;
  last_switch: SwitchRecord | null;
}

export interface CandidateProbe {
  id: number;
  name: string;
  /** 成功时的端到端延迟；失败为 null。 */
  latency_ms: number | null;
  /** 失败分类（node_unreachable / controller_unavailable 等）。 */
  error: string | null;
}

export interface SwitchRecord {
  reason: string;
  at: number;
  latency_delta_ms: number | null;
  /** 切换前的节点名。 */
  from?: string | null;
  /** 切换后的节点名。 */
  to?: string | null;
  /** 当前出口第一次探测失败的时间（Unix 秒）。 */
  failure_started_at?: number | null;
  /** 触发时的连续失败次数；0 表示非故障触发。 */
  failures?: number;
  /** 本次换线尝试过的候选结果。 */
  candidates?: CandidateProbe[];
}

export type CheckStatus = "ok" | "warn" | "error";

export interface CheckItem {
  id: string;
  title: string;
  status: CheckStatus;
  detail: string;
  fix_label: string | null;
}

export interface AutostartStatus {
  enabled: boolean;
  command: string | null;
}

export interface SummaryDto {
  total_nodes: number;
  alive_nodes: number;
  avg_latency_ms: number | null;
  subscriptions: number;
  enabled_rules: number;
  /** 随包 geoip.dat / geosite.dat 是否可用（缺失时 geosite/geoip 规则无效）。 */
  geo_available: boolean;
}

export interface BootstrapDto {
  status: ProxyStatus;
  system_proxy: SystemProxy;
  kernels: KernelDto[];
  summary: SummaryDto;
  issues: CheckItem[];
  autostart: AutostartStatus;
  version: string;
  /** 构建时间（Unix 秒）与构建号（git 短哈希，脏树带 -dirty）。 */
  build_ts: number;
  build_rev: string;
}

export interface RuleDto {
  id: number;
  kind: string;
  value: string;
  target: string;
  enabled: boolean;
}
export interface RouteExplanation {
  host: string;
  port: number;
  resolved_ips: string[];
  dns_attempted: boolean;
  dns_succeeded: boolean;
  rule_index: number | null;
  rule: RuleDto | null;
  decision: "matched" | "no_match" | "dns_required";
  target: string;
  /// 一句话说明（给人看）。
  note: string;
}

export interface SystemProxy {
  enable: boolean;
  host: string;
  port: number;
  bypass: string;
}

/// 实时速率（字节/秒）。
export interface TrafficRate {
  down_bps: number;
  up_bps: number;
}

/// 本次连接累计流量（字节）。内核重启/断开后归零。
export interface TrafficTotals {
  down_bytes: number;
  up_bytes: number;
}

/// 2 秒轮询聚合快照：一次 IPC 带回原来 4 个命令的数据（P-02 状态轮询合并）。
export interface RuntimeSnapshot {
  status: ProxyStatus;
  system_proxy: SystemProxy;
  traffic: TrafficRate;
  traffic_totals: TrafficTotals;
  sysproxy_alert: CheckItem | null;
}

/// 入口层探活结果。
export interface EntryProbe {
  ok: boolean;
  latency_ms: number | null;
  error: string | null;
}

/** 出口 IP 观测结果（经本机代理真实访问）。 */
export interface ExitIp {
  ip: string;
  latency_ms: number;
  /** ISO 3166-1 alpha-2 国家/地区代码；归属地查不到时为 null。 */
  country: string | null;
  /** 省/州。 */
  region: string | null;
  city: string | null;
  /** 运营商 / ASN 组织名。 */
  org: string | null;
  /** 接入商（比 org 更接近「谁提供的线路」）。 */
  isp: string | null;
  /** 网络类型：datacenter / mobile / proxy / residential；查不到时为 null。 */
  ip_type: string | null;
}

/** 一键带宽测速结果（下行，Mbps）。 */
export interface SpeedTest {
  mbps: number;
  bytes: number;
  duration_ms: number;
  /** 实际出结果的测速源（主源限流时会自动换源）。 */
  source: string;
}

/** 测速进度（事件 `speed-progress`）：真实下载字节数，界面据此画进度条。 */
export interface SpeedProgress {
  bytes: number;
  total_bytes: number;
  elapsed_ms: number;
}

/** 生效配置里从 YAML 反解出的关键事实。 */
export interface RuntimeConfigSummary {
  mixed_port: number | null;
  log_level: string | null;
  allow_lan: boolean | null;
  dns_mode: string | null;
  dns_nameservers: string[];
  tun_enabled: boolean | null;
  proxy_count: number;
  group_count: number;
  rule_count: number;
  rule_provider_count: number;
}

/** 当前生效的内核配置：脱敏 YAML + 摘要。 */
export interface RuntimeConfigView {
  yaml: string;
  generated_at: number;
  path: string;
  summary: RuntimeConfigSummary;
}

/// 应用偏好（设置页）。
export interface AppPreferences {
  auto_on_connect: boolean;
  /** 启动时自动连接代理。 */
  auto_connect: boolean;
  close_behavior: "tray" | "exit";
  silent_start: boolean;
  kernel_default: string;
  /// 连接时启用 TUN 虚拟网卡。
  tun_enabled: boolean;
  /// 提权助手是否已就绪（TUN 的实际前提；未就绪时开启会弹 UAC）。
  tun_ready: boolean;
  /// TUN 严格路由（SM-4）：阻止多宿主 DNS 泄漏，默认关闭。
  tun_strict_route: boolean;
  /** IPv6（实验）：允许内核使用 IPv6 出口，默认关闭。 */
  ipv6_enabled: boolean;
  /** 系统代理绕过列表（分号分隔，WinINET 语法）。 */
  sysproxy_bypass: string;
  /** AI 网站自动走非香港节点（默认开启）。 */
  ai_non_hk: boolean;
  /** DNS 兼容模式：DoH 不可达时回退明文 DNS（默认关闭，会削弱防泄漏）。 */
  dns_compat: boolean;
  data_dir: string;
}

/// DoH 优选单组主备状态（SM-4，只读）。
export interface DohGroupStatus {
  primary: string;
  backup: string;
  primary_latency_ms: number | null;
  backup_latency_ms: number | null;
  degraded: boolean;
  last_switch_reason: string;
  last_switch_at: number;
}

/// DoH 优选运行状态。未探测过时各组为 null。
export interface DohStatus {
  foreign: DohGroupStatus | null;
  cn: DohGroupStatus | null;
}

/// 内核更新检查结果。
export interface KernelUpdateInfo {
  id: string;
  current: string | null;
  latest: string | null;
  update_available: boolean;
  error: string | null;
}

/// 应用自更新检查结果。
export interface AppUpdateInfo {
  current: string;
  latest: string | null;
  available: boolean;
  page: string | null;
  error: string | null;
}

/// 应用自更新进度（后端 `app-update-progress` 事件）。
export interface AppUpdateProgress {
  stage: "downloading" | "verifying" | "ready";
  downloaded: number;
  total: number | null;
  percent: number | null;
}

/** 订阅配置的使用方式。 */
export type ClashMode = "rewrite" | "passthrough";

/** 候选池成员（只读）。 */
export interface PoolMember {
  id: number;
  name: string;
  latency_ms: number | null;
  /** 节点在库里是否仍然有效（订阅刷新可能已删除它）。 */
  alive: boolean;
  /** 是否为当前实际出口。 */
  current: boolean;
}

/** 候选池快照。 */
export interface CandidatePool {
  members: PoolMember[];
  active: string | null;
  desired: string | null;
  last_switch: SwitchRecord | null;
  /** 切换时间线（新的在前，最多 20 条）。 */
  history: SwitchRecord[];
  routing_mode: RoutingMode;
}

/** 日志里某一类错误出现了多少次。 */
export interface ErrorCodeCount {
  code: string;
  count: number;
}

/** 批量添加订阅的结果。 */
export interface SubsBatchReport {
  total: number;
  added: number;
  refreshed: number;
  failed: string[];
}

export const api = {
  listSubscriptions: () => invoke<SubscriptionDto[]>("list_subscriptions"),
  addSubscription: (
    name: string,
    url: string,
    userAgent: string | null,
    interval: number,
    viaProxy: boolean,
  ) =>
    invoke<number>("add_subscription", {
      name,
      url,
      userAgent,
      updateIntervalMin: interval,
      viaProxy,
    }),
  /** 编辑订阅：改名称/地址/UA/更新间隔/下载路线（启停状态不在这里改）。 */
  updateSubscription: (id: number, input: SubscriptionUpdate) =>
    invoke<number>("update_subscription", {
      id,
      name: input.name,
      url: input.url,
      userAgent: input.user_agent,
      updateIntervalMin: input.update_interval_min,
      viaProxy: input.via_proxy,
    }),
  deleteSubscription: (id: number) => invoke<void>("delete_subscription", { id }),
  /** 启用/禁用订阅；禁用后其线路立即从节点列表移除（可重新启用恢复）。 */
  setSubscriptionEnabled: (id: number, enabled: boolean) =>
    invoke<string>("set_subscription_enabled", { id, enabled }),
  /** 切换订阅下载路线：直连 / 经本地代理；只影响后续下载。 */
  setSubscriptionViaProxy: (id: number, viaProxy: boolean) =>
    invoke<void>("set_subscription_via_proxy", { id, viaProxy }),
  refreshSubscription: (id: number) =>
    invoke<RefreshReport>("refresh_subscription", { id }, LONG_IPC_TIMEOUT_MS),
  importLinks: (text: string) =>
    invoke<ImportReport>("import_links", { text }, LONG_IPC_TIMEOUT_MS),
  /** 从本地文件导入（Clash/mihomo YAML 或分享链接列表）。 */
  importNodeFile: (path: string) =>
    invoke<ImportReport>("import_node_file", { path }, LONG_IPC_TIMEOUT_MS),
  listNodes: (onlyAlive: boolean) => invoke<NodeDto[]>("list_nodes", { onlyAlive }),
  /** 返回用户可读结果说明（如已换线/代理已停止）。 */
  deleteNode: (id: number) => invoke<string>("delete_node", { id }),
  testLatencies: () => invoke<LatencyReport[]>("test_latencies", undefined, LONG_IPC_TIMEOUT_MS),
  cancelLatencyTest: () => invoke<void>("cancel_latency_test"),
  getNodeSelection: () => invoke<NodeSelection>("get_node_selection"),
  setNodeSelection: (mode: NodeSelection["mode"], nodeId: number | null) =>
    invoke<void>("set_node_selection", { mode, nodeId }),
  bootstrap: () => invoke<BootstrapDto>("bootstrap"),
  checkup: () => invoke<CheckItem[]>("checkup"),
  /** 当前生效的内核配置（脱敏 YAML + 摘要）；未连接时为 null。 */
  getRuntimeConfig: () => invoke<RuntimeConfigView | null>("get_runtime_config"),
  getAutostart: () => invoke<AutostartStatus>("get_autostart"),
  setAutostart: (enabled: boolean) => invoke<string>("set_autostart", { enabled }),
  repairIssues: (ids: string[]) => invoke<string[]>("repair_issues", { ids }),
  startProxy: (kernelId: string, tun: boolean, routingMode: RoutingMode) =>
    invoke<string>("start_proxy", { kernelId, tun, routingMode }, LONG_IPC_TIMEOUT_MS),
  setRoutingMode: (mode: RoutingMode) =>
    invoke<string>("set_routing_mode", { mode }),
  getRoutingMode: () => invoke<RoutingMode>("get_routing_mode"),
  stopProxy: () => invoke<void>("stop_proxy"),
  proxyStatus: () => invoke<ProxyStatus>("proxy_status"),
  /** 2 秒轮询聚合快照：一次 IPC 带回 status + system_proxy + traffic + totals。 */
  runtimeSnapshot: () => invoke<RuntimeSnapshot>("runtime_snapshot"),
  getProxyPort: () => invoke<number>("get_proxy_port"),
  setProxyPort: (port: number) => invoke<void>("set_proxy_port", { port }),
  listKernels: () => invoke<KernelDto[]>("list_kernels"),
  checkKernelUpdates: () =>
    invoke<KernelUpdateInfo[]>("check_kernel_updates", undefined, LONG_IPC_TIMEOUT_MS),
  installKernelUpdate: (id: string) =>
    invoke<string>("install_kernel_update", { id }, LONG_IPC_TIMEOUT_MS),
  checkAppUpdate: () =>
    invoke<AppUpdateInfo>("check_app_update", undefined, LONG_IPC_TIMEOUT_MS),
  installAppUpdate: () => invoke<string>("install_app_update", undefined, APP_UPDATE_IPC_TIMEOUT_MS),
  listRules: () => invoke<RuleDto[]>("list_rules"),
  addRule: (kind: string, value: string, target: string) =>
    invoke<number>("add_rule", { kind, value, target }),
  deleteRule: (id: number) => invoke<void>("delete_rule", { id }),
  setRuleEnabled: (id: number, enabled: boolean) =>
    invoke<void>("set_rule_enabled", { id, enabled }),
  urlPing: () => invoke<HealthSnapshot>("url_ping"),
  /** 当前出口 IP（经本机代理真实访问）。 */
  getExitIp: () => invoke<ExitIp>("get_exit_ip"),
  /** 一键带宽测速（下行；主用测速源限流时自动换备用源，每次尝试约 10 MB）。 */
  runSpeedTest: () => invoke<SpeedTest>("run_speed_test", undefined, LONG_IPC_TIMEOUT_MS),
  explainRoute: (host: string, port: number) => invoke<RouteExplanation>("explain_route", { host, port }),
  listSiteLog: () => invoke<SiteHit[]>("list_site_log"),
  traffic: () => invoke<TrafficRate>("traffic"),
  /** 本次连接累计流量（内核上报的 downloadTotal/uploadTotal）。 */
  trafficTotals: () => invoke<TrafficTotals>("traffic_totals"),
  probeEntry: (port: number) => invoke<EntryProbe>("probe_entry", { port }),
  getAppPreferences: () => invoke<AppPreferences>("get_app_preferences"),
  /** DoH 优选当前主备（只读）。 */
  getDohStatus: () => invoke<DohStatus>("get_doh_status"),
  setAppPreference: (key: string, value: string) =>
    invoke<void>("set_app_preference", { key, value }),
  /** 开关 TUN：首次开启会弹一次 UAC；界面不重启，连接中会热切换。返回给用户看的结果。 */
  setTunEnabled: (enabled: boolean) =>
    invoke<string>("set_tun_enabled", { enabled }, LONG_IPC_TIMEOUT_MS),
  /** 开关 TUN 严格路由：连接中且开着 TUN 时热加载（不断流）。返回给用户看的结果。 */
  setTunStrictRoute: (enabled: boolean) =>
    invoke<string>("set_tun_strict_route", { enabled }, LONG_IPC_TIMEOUT_MS),
  getDiagnosticLogs: (minLevel: string, target?: string) =>
    invoke<DiagnosticEntry[]>("get_diagnostic_logs", { minLevel, target: target || null }),
  /** 当前日志缓冲里出现过的模块名，用于过滤下拉。 */
  listLogTargets: () => invoke<string[]>("list_log_targets"),
  /** 运行时调级（reload::Layer，1 秒内生效）。支持 `debug`、`info,vane_app=debug`。 */
  setLogLevel: (level: string) => invoke<void>("set_log_level", { level }),
  openLogDir: () => invoke<void>("open_log_dir"),
  exportDiagnostics: (minLevel: string) =>
    invoke<string>("export_diagnostics", { minLevel }, LONG_IPC_TIMEOUT_MS),
  setSystemProxy: (enable: boolean, port: number) =>
    invoke<void>("set_system_proxy", { enable, port }),
  getSystemProxy: () => invoke<SystemProxy>("get_system_proxy"),
  openDataDir: () => invoke<void>("open_data_dir"),

  // ===== 订阅原样模式（passthrough）=====

  /** 切换订阅的配置使用方式；连接中会热加载（不断流）。 */
  setSubscriptionClashMode: (id: number, mode: ClashMode) =>
    invoke<string>("set_subscription_clash_mode", { id, mode }, LONG_IPC_TIMEOUT_MS),
  /** 候选池快照：池内成员、延迟、当前出口与最近一次切换原因。 */
  getCandidatePool: () => invoke<CandidatePool>("get_candidate_pool"),
  /** 日志按错误码聚合（WARN 及以上，次数多的在前）。 */
  errorCodeSummary: () => invoke<ErrorCodeCount[]>("error_code_summary"),

  // ===== 批量添加订阅（多条 / base64 包裹）=====

  /** 从粘贴文本批量添加订阅：自动提取订阅地址（支持 base64 包裹与拼接），逐条入库并拉取线路。 */
  addSubscriptionsFromText: (text: string, minutes: number, viaProxy: boolean) =>
    invoke<SubsBatchReport>(
      "add_subscriptions_from_text",
      { text, updateIntervalMin: minutes, viaProxy },
      LONG_IPC_TIMEOUT_MS,
    ),
};
