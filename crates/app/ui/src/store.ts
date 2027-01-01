// 全局状态：连接状态、节点、订阅、偏好。所有视图共用，避免每个页面各自拉一遍。
import { computed, reactive, ref } from "vue";
import {
  api,
  parseCommandError,
  type AppPreferences,
  type AutostartStatus,
  type CheckItem,
  type CommandError,
  type EntryProbe,
  type HealthSnapshot,
  type KernelDto,
  type NodeDto,
  type NodeSelection,
  type ProxyStatus,
  type RoutingMode,
  type SubscriptionDto,
  type SummaryDto,
} from "./api";

export type NoticeKind = "success" | "error" | "info";

export interface Notice {
  message: string;
  kind: NoticeKind;
  action?: { label: string; run: () => void };
  /** 后端错误码；同码同文案在 10 秒内只提示一次。 */
  code?: string;
}

const emptyHealth: HealthSnapshot = {
  status: "off",
  latency_ms: null,
  duration_ms: null,
  checked_at: null,
  consecutive_failures: 0,
  error: null,
  degraded_targets: [],
};

/**
 * 最近一次已知的实际出口节点名（连接期间随状态轮询持续更新）。
 *
 * 断开连接后 status 里的节点名会清空，首页「自动」开关切回手动时
 * 仍需要知道「刚才用的是哪条」，用这个缓存兜底。
 */
let lastCurrentNodeName: string | null = null;

export const state = reactive({
  status: null as ProxyStatus | null,
  statusError: "",
  busy: false,
  /**
   * TUN 开关进行中（可能要等管理员授权，最长 20 秒）。
   *
   * 单独一个标志位：这个等待很长，不能把整个界面都锁死——
   * 只禁用 TUN 相关的按钮，其余操作照常可用。
   */
  tunBusy: false,

  /** 系统代理当前指向本应用（已接管）。 */
  sysProxyOwned: false,
  sysProxyPort: 0,

  /** 入口层：本地端口能否连上。 */
  entry: null as EntryProbe | null,
  /** 应用层：真实请求是否成功。 */
  health: { ...emptyHealth } as HealthSnapshot,
  traffic: { down_bps: 0, up_bps: 0 },
  /** 本次连接累计流量（字节）。 */
  trafficTotals: { down_bytes: 0, up_bytes: 0 },

  nodes: [] as NodeDto[],
  nodesReady: false,
  subs: [] as SubscriptionDto[],
  subsReady: false,
  selection: { mode: "auto", node_id: null } as NodeSelection,
  selectionReady: false,
  kernels: [] as KernelDto[],
  summary: {
    total_nodes: 0,
    alive_nodes: 0,
    avg_latency_ms: null,
    subscriptions: 0,
    enabled_rules: 0,
    geo_available: true,
  } as SummaryDto,
  issues: [] as CheckItem[],
  repairing: false,
  autostart: { enabled: false, command: null } as AutostartStatus,
  preferences: null as AppPreferences | null,
  port: 7890,
  portReady: false,
  routingMode: "smart" as RoutingMode,
  /** 上一次连接失败的原因（一句话）。 */
  connectError: "",
  /** 最近一次后端错误的完整结构：页面内错误条据此给出 code/hint/重试。 */
  lastError: null as CommandError | null,
  /** 健康观测宽限期：切换/重启刚结束时先不判红。 */
  healthGrace: false,

  /** 应用版本与构建标识（侧栏/设置页展示，核对运行的是否为最新构建）。 */
  appVersion: "",
  appBuildTs: 0,
  appBuildRev: "",
  /** 磁盘上的 exe 比运行中的实例更新——需退出托盘重启才生效。 */
  appBuildStale: false,
  /** 测速进度(由后端 `latency-progress` 事件推送)。 */
  latencyTest: { running: false, done: 0, total: 0 },
});

export const notice = reactive<{ current: Notice | null }>({ current: null });
let noticeTimer: number | undefined;
/** 同一条提示 10 秒内只弹一次：轮询失败会在几秒内重复触发同一次错误。 */
const NOTICE_DEDUPE_MS = 10_000;
let lastNotice: { key: string; at: number } | null = null;

export function showNotice(
  message: string,
  kind: NoticeKind = "info",
  action?: Notice["action"],
  code?: string,
) {
  const key = `${code ?? kind}:${message}`;
  const now = Date.now();
  if (lastNotice && lastNotice.key === key && now - lastNotice.at < NOTICE_DEDUPE_MS) {
    return;
  }
  lastNotice = { key, at: now };
  notice.current = { message, kind, action, code };
  if (noticeTimer) window.clearTimeout(noticeTimer);
  noticeTimer = undefined;
  // 带动作的提示保留到用户处理：错误最需要「重试」，不能被 5 秒静默吞掉。
  if (action) return;
  noticeTimer = window.setTimeout(
    () => {
      notice.current = null;
    },
    kind === "error" ? 8000 : 5000,
  );
}

export function errorText(error: unknown): string {
  return parseCommandError(error).message;
}

/** 统一展示一条后端错误：toast 去重 + 页面内持久提示。 */
export function reportError(context: string, error: unknown) {
  const parsed = parseCommandError(error);
  state.lastError = parsed;
  showNotice(`${context}：${parsed.message}`, "error", undefined, parsed.code);
}

/** 清掉页面内错误条（用户已处理或选择忽略）。 */
export function clearError() {
  state.lastError = null;
  state.connectError = "";
}

// ---------- 派生状态 ----------

export const registeredKernels = computed(() => state.kernels.filter((k) => k.registered));

export const statusLabel = computed(() => {
  if (state.statusError) return "状态暂时未知";
  if (!state.status?.active) return "未连接";
  if (!state.status.running) return "连接异常";
  return "已连接";
});

/** 三层健康：进程 / 入口 / 真实请求。 */
export const healthLayers = computed(() => {
  const status = state.status;
  const processOk = !!status?.kernels.length && status.kernels.every((k) => k.running);
  const entryOk = state.entry?.ok === true;
  const requestOk = state.health.status === "healthy";
  // 过渡期（切换/重启/检测中/单次波动）只算灰色待定，不报红。
  const transient =
    state.busy ||
    state.healthGrace ||
    state.health.status === "checking" ||
    (state.health.status === "unhealthy" && state.health.consecutive_failures < 2);
  return {
    process: { ok: processOk, label: "进程", detail: processOk ? "内核运行中" : "内核未运行" },
    entry: {
      ok: entryOk,
      pending: transient && !entryOk,
      label: "入口",
      detail: entryOk
        ? `本地端口 ${formatLatency(state.entry?.latency_ms)}`
        : state.entry?.error
          ? "本地端口没起来"
          : "未检测",
    },
    request: {
      ok: requestOk,
      pending: transient && !requestOk,
      label: "请求",
      detail:
        requestOk
          ? `${state.health.latency_ms ?? 0} ms`
          : state.health.status === "unhealthy"
            ? "真实请求失败"
            : state.health.status === "checking"
              ? "检测中…"
              : "未检测",
    },
  };
});

/** 健康告警：仅「非过渡期 + 连续失败 ≥2 + 明确不健康」才标红。 */
export const healthAlarm = computed(() => {
  if (state.busy || state.healthGrace) return false;
  return state.health.status === "unhealthy" && state.health.consecutive_failures >= 2;
});

/** 进入健康观测宽限期（切换模式/重启内核/连接断开后调用，避免瞬态误报红）。 */
let healthGraceTimer = 0;
export function enterHealthGrace(ms = 4000) {
  state.healthGrace = true;
  if (healthGraceTimer) window.clearTimeout(healthGraceTimer);
  healthGraceTimer = window.setTimeout(() => {
    state.healthGrace = false;
    healthGraceTimer = 0;
  }, ms);
}

export const selectedNodeLabel = computed(() => {
  if (state.status?.active && state.status.node_name) return state.status.node_name;
  if (state.selection.mode === "auto") return "自动选择最快线路";
  return state.nodes.find((node) => node.id === state.selection.node_id)?.name || "还没有选择";
});

/** 区段指示符：国旗 emoji 由两个连续的这类字符组成。 */
function isRegionalIndicator(char: string): boolean {
  const code = char.codePointAt(0) ?? 0;
  return code >= 0x1f1e6 && code <= 0x1f1ff;
}

/** 按码点切分，国旗 emoji 视为一个整体，避免截断时把旗子劈成两半。 */
function toUnits(text: string): string[] {
  const chars = Array.from(text);
  const units: string[] = [];
  for (let index = 0; index < chars.length; index += 1) {
    const current = chars[index];
    const next = chars[index + 1];
    if (next && isRegionalIndicator(current) && isRegionalIndicator(next)) {
      units.push(current + next);
      index += 1;
    } else {
      units.push(current);
    }
  }
  return units;
}

/**
 * 节点名过长时截断：保留开头并在末尾加省略号。
 * 省略号放在末尾，这样即使 CSS 的 ellipsis 再次生效，也只会剩一个省略号。
 * 完整名字由调用方放在 title 里。
 */
export function truncateNodeName(name: string | null | undefined, max = 28): string {
  const text = (name ?? "").trim();
  if (!text) return "";
  const units = toUnits(text);
  if (units.length <= max) return text;
  return `${units.slice(0, Math.max(1, max - 1)).join("")}…`;
}

export const selectedNodeLatency = computed(() => {
  if (state.selection.mode === "auto") return null;
  return state.nodes.find((node) => node.id === state.selection.node_id)?.latency_ms ?? null;
});

export const aliveNodeCount = computed(() => state.nodes.filter((node) => node.alive).length);

/** 真正可用（订阅有效且测速可达）的节点数。 */
export const usableNodeCount = computed(
  () => state.nodes.filter((node) => node.alive && node.latency_ms != null).length,
);

export type NodeStatusClass = "good" | "bad" | "muted";

export interface NodeStatus {
  label: string;
  cls: NodeStatusClass;
}

/**
 * 节点状态：失效（订阅移除）/ 未测速 / 测速失败 / 可用。
 *
 * 返回的是模块级常量对象：表格里每个节点渲染两次（class + label），
 * 每次都新建对象就是几百次多余分配。
 */
const NODE_STATUS_INVALID: NodeStatus = { label: "失效", cls: "bad" };
const NODE_STATUS_UNPROBED: NodeStatus = { label: "未测速", cls: "muted" };
const NODE_STATUS_FAILED: NodeStatus = { label: "测速失败", cls: "bad" };
const NODE_STATUS_CONFIG_INVALID: NodeStatus = { label: "配置无效", cls: "bad" };
const NODE_STATUS_UNSUPPORTED: NodeStatus = { label: "协议不支持", cls: "bad" };
const NODE_STATUS_CREDENTIALS: NodeStatus = { label: "凭据不可用", cls: "bad" };
const NODE_STATUS_OK: NodeStatus = { label: "可用", cls: "good" };

export function nodeStatus(node: NodeDto): NodeStatus {
  switch (node.availability) {
    case "subscription_invalid":
      return NODE_STATUS_INVALID;
    case "config_invalid":
      return NODE_STATUS_CONFIG_INVALID;
    case "kernel_unsupported":
      return NODE_STATUS_UNSUPPORTED;
    case "credential_unavailable":
      return NODE_STATUS_CREDENTIALS;
    case "probe_failed":
      return NODE_STATUS_FAILED;
    case "unmeasured":
      return NODE_STATUS_UNPROBED;
    case "available":
      return NODE_STATUS_OK;
  }
}

export const hasNodes = computed(() => state.summary.total_nodes > 0 || state.nodes.length > 0);

// ---------- 订阅健康派生量（首页空态四分支 + 顶部徽标共用） ----------

/** 已过期（且仍启用）的订阅。 */
export const expiredSubs = computed(() =>
  state.subs.filter(
    (sub) => sub.enabled && sub.expire_at != null && sub.expire_at * 1000 < Date.now(),
  ),
);

/** 流量已用尽的订阅（总量为 0 表示服务商未提供，不判定）。 */
export const exhaustedSubs = computed(() =>
  state.subs.filter(
    (sub) =>
      sub.enabled &&
      sub.total_bytes > 0 &&
      sub.upload_bytes + sub.download_bytes >= sub.total_bytes,
  ),
);

/** 有订阅却一条线路都没有：通常是拉取失败或内容全部解析失败。 */
export const subsWithoutNodes = computed(
  () => state.subsReady && state.subs.length > 0 && !hasNodes.value,
);

/** 最近一条失败订阅的错误（用于空态里说清楚「为什么没有线路」）。 */
export const lastSubError = computed(() => {
  const failed = state.subs
    .filter((sub) => sub.last_error)
    .sort((a, b) => (b.last_failure_at ?? 0) - (a.last_failure_at ?? 0));
  return failed[0]?.last_error ?? null;
});

/** 有线路但一条都没测过延迟：建议先测速再连接。 */
export const nodesUnmeasured = computed(
  () => hasNodes.value && state.nodes.length > 0 && state.nodes.every((node) => node.latency_ms == null),
);

/** 订阅将在 3 天内到期（已连接时的非阻塞提醒）。 */
export const subsExpiringSoon = computed(() => {
  const soon = Date.now() + 3 * 24 * 3600 * 1000;
  return state.subs.filter(
    (sub) => sub.enabled && sub.expire_at != null && sub.expire_at * 1000 > Date.now() && sub.expire_at * 1000 <= soon,
  );
});

// ---------- 动作 ----------

let statusRequest = 0;
/** 状态轮询是否已有请求在飞：防止慢响应时请求堆积。 */
let statusInFlight = false;

function applyStatus(st: ProxyStatus, request: number) {
  if (request !== statusRequest) return;
  state.statusError = "";
  state.status = st;
  state.health = st.health;
  state.routingMode = st.routing_mode;
  state.port = st.port;
  state.portReady = true;
  // 记住最近一次实际出口（内核 active_node 优先，计划节点名兜底）：
  // 断开后首页「自动」开关切回手动时，仍能把这条线路固定住。
  const currentName = st.active_node ?? st.node_name;
  if (currentName) lastCurrentNodeName = currentName;
  if (!st.active) state.entry = null;
  // 换了 exe 没重启：提示一次（状态每 2 秒轮询，防刷屏）
  if (st.stale_build && !state.appBuildStale) {
    showNotice("磁盘上的 Vane.exe 已更新，当前运行的还是旧实例——请从托盘退出后重新打开", "error");
  }
  state.appBuildStale = st.stale_build;
}

export async function refreshStatus(silent = true) {
  // 并发上限：上一轮还没回来就不再发新请求。
  // 否则后端变慢（例如切内核时要取 lifecycle 锁）时，每 2 秒叠加一个 pending
  // 请求，响应会被越拖越久。
  if (statusInFlight) return;
  statusInFlight = true;
  const request = ++statusRequest;
  const wasActive = state.status?.active ?? false;
  try {
    // 聚合快照：一次 IPC 带回状态 + 系统代理 + 流量 + 累计（P-02 轮询合并，
    // 可见时从 4 次 IPC/2s 降到 1 次）。流量分量随取随更新。
    const snap = await api.runtimeSnapshot();
    if (request !== statusRequest) return;
    applyStatus(snap.status, request);
    if (snap.status.active !== wasActive) void probeEntry();
    state.sysProxyOwned =
      snap.system_proxy.enable &&
      snap.system_proxy.host === "127.0.0.1" &&
      snap.system_proxy.port === state.port;
    state.sysProxyPort = snap.system_proxy.port;
    state.traffic = snap.traffic;
    state.trafficTotals = snap.traffic_totals;
    mergeSysproxyAlert(snap.sysproxy_alert);
  } catch (error) {
    if (request !== statusRequest) return;
    state.statusError = errorText(error);
    state.portReady = false;
    if (!silent) showNotice(`读取代理运行状态失败：${errorText(error)}`, "error");
  } finally {
    statusInFlight = false;
  }
}

/** 断开/重启内核时把「本次连接」计数清零，不要留着上一次的累计值。 */
function resetTraffic() {
  state.traffic = { down_bps: 0, up_bps: 0 };
  state.trafficTotals = { down_bytes: 0, up_bytes: 0 };
}

/**
 * 字节数 → 人类可读，单位固定两位有效数字级别（1.2 MB / 320 KB）。
 * 0 显示 `0 B`（不是 `—`）：累计流量为 0 是有效状态。
 */
export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index += 1;
  }
  const text = index === 0 || value >= 100 ? Math.round(value).toString() : value.toFixed(1);
  return `${text} ${units[index]}`;
}

/** 入口层探活：本地端口能不能连上。 */
export async function probeEntry() {
  if (!state.status?.active || !state.portReady) {
    state.entry = null;
    return;
  }
  try {
    state.entry = await api.probeEntry(state.port);
  } catch (error) {
    state.entry = { ok: false, latency_ms: null, error: errorText(error) };
  }
}

export async function loadKernels() {
  try {
    state.kernels = await api.listKernels();
  } catch (error) {
    showNotice(`读取内核失败：${errorText(error)}`, "error");
  }
}

export async function loadNodes() {
  try {
    // 拉全量（含失效）：状态列可展示「失效」，节点页可删除订阅 diff 掉的旧节点。
    const list = await api.listNodes(false);
    state.nodes = list;
    state.nodesReady = true;
    recalcNodeSummary();
  } catch (error) {
    showNotice(`读取节点失败：${errorText(error)}`, "error");
  }
}

/** 重新计算概览里的节点统计（整表加载与逐条测速回填共用）。 */
function recalcNodeSummary() {
  const measured = state.nodes.map((n) => n.latency_ms).filter((v): v is number => v != null);
  state.summary = {
    ...state.summary,
    alive_nodes: state.nodes.filter((n) => n.alive).length,
    // 以接口返回为准：用 Math.max 会让删除后的总数永远停留在历史峰值。
    total_nodes: state.nodes.length,
    avg_latency_ms: measured.length
      ? Math.round(measured.reduce((a, b) => a + b, 0) / measured.length)
      : null,
  };
}

/**
 * 单台节点的测速结果实时回填（后端 `latency-result` 事件）。
 *
 * 实测一圈几百个节点时整轮要十几秒，等结束再刷表会让用户以为"没反应"；
 * 这里按 node_id 直接改对应行，列表/抽屉/概览计数同时更新。
 *
 * 概览统计做了节流：一圈测速会产生几百个事件，每个事件都全表重算统计
 * 是 O(N²)。改成每 200ms 最多算一次。
 */
export function applyLatencyResult(nodeId: number, latencyMs: number | null) {
  const node = state.nodes.find((item) => item.id === nodeId);
  if (!node) return;
  node.latency_ms = latencyMs;
  node.probed = true;
  node.availability = latencyMs == null ? "probe_failed" : "available";
  scheduleSummaryRecalc();
}

/** 概览统计的节流句柄（0 表示无待处理的重算）。 */
let summaryTimer: number | null = null;

/** 把概览统计的重算合并到 200ms 窗口里。 */
function scheduleSummaryRecalc() {
  if (summaryTimer != null) return;
  summaryTimer = window.setTimeout(() => {
    summaryTimer = null;
    recalcNodeSummary();
  }, 200);
}

/**
 * 延迟文案。0 是"不到 1 毫秒"（`as_millis()` 截断的结果，本地/局域网节点常见），
 * 直接显示 `0 ms` 会让人以为计时没生效，因此统一渲染成 `<1 ms`。
 */
export function formatLatency(ms: number | null | undefined): string {
  if (ms == null) return "—";
  return ms <= 0 ? "<1 ms" : `${ms} ms`;
}

export async function loadSubs() {
  try {
    state.subs = await api.listSubscriptions();
    state.subsReady = true;
  } catch (error) {
    showNotice(`读取订阅失败：${errorText(error)}`, "error");
  }
}

export async function loadNodeSelection() {
  try {
    state.selection = await api.getNodeSelection();
    state.selectionReady = true;
  } catch (error) {
    showNotice(`读取节点选择失败：${errorText(error)}，请刷新重试`, "error");
  }
}

export async function loadPreferences() {
  try {
    state.preferences = await api.getAppPreferences();
  } catch (error) {
    showNotice(`读取设置失败：${errorText(error)}`, "error");
  }
}

export async function refreshIssues() {
  try {
    state.issues = await api.checkup();
  } catch (error) {
    showNotice(`自检失败：${errorText(error)}`, "error");
  }
}

function mergeSysproxyAlert(alert: CheckItem | null) {
  const rest = state.issues.filter((item) => item.id !== "sysproxy_takeover");
  const next = alert ? [...rest, alert] : rest;
  const unchanged =
    next.length === state.issues.length &&
    next.every((item, index) => {
      const current = state.issues[index];
      return (
        current.id === item.id &&
        current.status === item.status &&
        current.detail === item.detail &&
        current.fix_label === item.fix_label
      );
    });
  if (!unchanged) state.issues = next;
}

/** 保存节点选择。抽屉和节点页共用，失败时保留原选择。 */
export async function saveNodeSelection(mode: "auto" | "manual", nodeId: number | null) {
  try {
    await api.setNodeSelection(mode, nodeId);
    state.selection = { mode, node_id: nodeId };
    await refreshStatus();
    return true;
  } catch (error) {
    await loadNodeSelection();
    showNotice(`保存节点选择失败：${errorText(error)}`, "error");
    return false;
  }
}

/** 首页「自动」开关：自动⇄手动直接切换，不打开抽屉。 */
export async function toggleAutoSelection() {
  if (state.busy) return false;
  if (state.selection.mode === "auto") {
    // 目标：把「当前正在用的线路」固定为手动选择。
    // active_node 是内核实际出口（换线后仍准确），node_name 是计划的选中节点，
    // 断开后退到最近一次已知出口。节点名不是唯一键（不同订阅可能有同名节点），
    // 匹配到多条时不猜，交给用户点选。
    const currentName = state.status?.active_node ?? state.status?.node_name ?? lastCurrentNodeName;
    if (currentName) {
      const matches = state.nodes.filter((n) => n.name === currentName);
      if (matches.length === 1) return saveNodeSelection("manual", matches[0].id);
      if (matches.length > 1) {
        showNotice("存在同名线路，请在列表中点选要固定的那条", "info");
        return false;
      }
    }
    // 名字对不上（订阅刷新改名/节点被删）时，上次的显式选择若仍有效就用它
    if (
      state.selection.node_id != null &&
      state.nodes.some((n) => n.id === state.selection.node_id)
    ) {
      return saveNodeSelection("manual", state.selection.node_id);
    }
    // 没有可回落的节点：引导去抽屉选一个
    showNotice("请在列表中点选一条线路", "info");
    return false;
  }
  return saveNodeSelection("auto", null);
}

export async function toggleSysProxy() {
  const next = !state.sysProxyOwned;
  state.busy = true;
  try {
    await api.setSystemProxy(next, state.port);
    state.sysProxyOwned = next;
    // 手动关闭系统代理时同步记住「连接时不自动接管」，
    // 否则下次点「连接」代理又会被悄悄打开，与用户刚才的操作矛盾。
    if (!next && state.preferences?.auto_on_connect) {
      await api.setAppPreference("auto_on_connect", "0");
      state.preferences = { ...state.preferences, auto_on_connect: false };
    }
    showNotice(next ? "系统代理已接管" : "系统代理已关闭", "success");
  } catch (error) {
    showNotice(`切换系统代理失败：${errorText(error)}`, "error");
  } finally {
    state.busy = false;
    await refreshStatus();
  }
}

/**
 * TUN 开关（首页徽标与设置页共用）。
 *
 * 点一下就直接弹管理员授权：授权后由提权助手托管内核，界面不重启、不丢状态；
 * 原来连着的话后端立刻按新偏好重连，用户不需要再点一次「连接」。
 */
export async function toggleTun() {
  if (state.busy || state.tunBusy) return;
  const next = !(state.preferences?.tun_enabled ?? false);
  // TUN 要弹管理员授权（最长 20 秒）：用独立标志位，
  // 不把整个界面锁死在这段等待里。
  state.tunBusy = true;
  try {
    const message = await api.setTunEnabled(next);
    await loadPreferences();
    showNotice(message, "success");
  } catch (error) {
    showNotice(errorText(error), "error");
    await loadPreferences();
  } finally {
    state.tunBusy = false;
    enterHealthGrace();
    await refreshStatus();
    await probeEntry();
  }
}

export async function changeRouting(mode: RoutingMode) {
  if (state.busy || state.routingMode === mode) return;
  const previous = state.routingMode;
  state.routingMode = mode;
  state.busy = true;
  try {
    await api.setRoutingMode(mode);
    showNotice("已切换模式", "success");
  } catch (error) {
    state.routingMode = previous;
    showNotice(errorText(error), "error");
  } finally {
    state.busy = false;
    enterHealthGrace();
    await refreshStatus();
  }
}

export async function startProxy(kernelId?: string, tun?: boolean) {
  state.busy = true;
  state.connectError = "";
  state.lastError = null;
  try {
    const preferred = kernelId ?? state.preferences?.kernel_default ?? registeredKernels.value[0]?.id ?? "mihomo";
    const message = await api.startProxy(
      preferred,
      tun ?? state.preferences?.tun_enabled ?? false,
      state.routingMode,
    );
    showNotice(message, "success");
    return true;
  } catch (error) {
    const parsed = parseCommandError(error);
    state.lastError = parsed;
    state.connectError = parsed.message;
    showNotice(`连接失败：${parsed.message}`, "error", undefined, parsed.code);
    return false;
  } finally {
    state.busy = false;
    enterHealthGrace();
    await refreshStatus();
    await probeEntry();
  }
}

export async function stopProxy() {
  state.busy = true;
  try {
    await api.stopProxy();
    // 断开后速率与累计量一起归零，不留在屏幕上假装还在跑
    resetTraffic();
    showNotice("已断开", "success");
  } catch (error) {
    showNotice(errorText(error), "error");
  } finally {
    state.busy = false;
    enterHealthGrace();
    await refreshStatus();
  }
}

/** 重启内核：入口不通等故障的恢复动作（首页失败卡片的「重启内核」）。 */
export async function restartKernel() {
  if (state.busy) return false;
  state.busy = true;
  try {
    await api.stopProxy();
    resetTraffic();
  } catch {
    /* 停不掉也继续尝试启动 */
  } finally {
    state.busy = false;
  }
  const ok = await startProxy();
  if (ok) showNotice("内核已重启", "success");
  return ok;
}

export type ThemeMode = "system" | "light" | "dark";

function getStoredTheme(): ThemeMode {
  try {
    return (localStorage.getItem("vane_theme") as ThemeMode) || "system";
  } catch {
    return "system";
  }
}

export const currentTheme = ref<ThemeMode>(getStoredTheme());

export function applyTheme(mode: ThemeMode) {
  currentTheme.value = mode;
  try {
    localStorage.setItem("vane_theme", mode);
  } catch {
    /* 忽略安全沙箱限制 */
  }
  if (typeof document !== "undefined" && document.documentElement) {
    if (mode === "system") {
      document.documentElement.removeAttribute("data-theme");
    } else {
      document.documentElement.setAttribute("data-theme", mode);
    }
  }
}

export function cycleTheme() {
  const next: ThemeMode =
    currentTheme.value === "system" ? "dark" : currentTheme.value === "dark" ? "light" : "system";
  applyTheme(next);
}
