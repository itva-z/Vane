<script setup lang="ts">
// 诊断页：路由解释器 + 连接记录 + 会话日志 + 生效配置与候选池。
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import {
  api,
  type CandidatePool,
  type DiagnosticEntry,
  type ErrorCodeCount,
  type RouteExplanation,
  type RuntimeConfigView,
  type SiteHit,
} from "../api";
import { errorText, showNotice, state } from "../store";
import { confirmDialog } from "../ui/confirm";

const sites = ref<SiteHit[]>([]);
const logs = ref<DiagnosticEntry[]>([]);
const logLevel = ref("INFO");
const logTarget = ref("");
/** 按错误码过滤日志；空串表示不过滤。 */
const logCode = ref("");
const logTargets = ref<string[]>([]);
/** 运行时过滤条件（影响新产生的日志，不只是当前视图）。 */
const runtimeLevel = ref("info");
const logBusy = ref(false);
const logError = ref("");
const exportPath = ref("");

const routeHost = ref("");
const routePort = ref(443);
const routeBusy = ref(false);
const routeResult = ref<RouteExplanation | null>(null);
let timer = 0;

const decisionText = computed(() => {
  const result = routeResult.value;
  if (!result) return "";
  if (result.rule) return `${result.rule.kind}${result.rule.value ? ` ${result.rule.value}` : ""}`;
  if (result.decision === "dns_required") return "需要先解析域名";
  return "兜底规则 MATCH";
});

/** 目标展示：代理时带上当前线路名。 */
const targetText = computed(() => {
  const result = routeResult.value;
  if (!result) return "";
  if (result.target === "DIRECT") return "直连 DIRECT";
  const node = state.status?.node_name || (state.selection.mode === "auto" ? "自动最快线路" : "当前线路");
  return result.target === "REJECT" ? "拦截 REJECT" : `代理 PROXY → ${node}`;
});

async function loadSites() {
  try {
    sites.value = await api.listSiteLog();
  } catch (error) {
    showNotice(`读取连接记录失败：${errorText(error)}`, "error");
  }
}

async function loadLogs() {
  try {
    logs.value = (
      await api.getDiagnosticLogs(logLevel.value, logTarget.value || undefined)
    ).reverse();
    logError.value = "";
  } catch (error) {
    logError.value = errorText(error);
  }
  await refreshTargets();
}

// ===== 日志按错误码聚合 =====
const errorCodes = ref<ErrorCodeCount[]>([]);

async function loadErrorCodes() {
  try {
    errorCodes.value = await api.errorCodeSummary();
  } catch {
    /* 聚合拿不到不影响看日志 */
  }
}

/** 点某个错误码只看带这个码的日志；再点一次取消。 */
function toggleCode(code: string) {
  logCode.value = logCode.value === code ? "" : code;
}

/** 日志是否包含某个结构化错误码。tracing 会打成 `code="XXX"`。 */
function entryHasCode(entry: DiagnosticEntry, code: string): boolean {
  return (
    entry.message.includes(`code=${code}`) || entry.message.includes(`code="${code}"`)
  );
}

const visibleLogs = computed(() => {
  if (!logCode.value) return logs.value;
  return logs.value.filter((entry) => entryHasCode(entry, logCode.value));
});

async function refreshTargets() {
  try {
    logTargets.value = await api.listLogTargets();
  } catch {
    /* 过滤下拉拿不到不影响看日志 */
  }
}

/** 运行时调级：影响后续产生的日志，1 秒内生效。 */
async function applyRuntimeLevel() {
  try {
    await api.setLogLevel(runtimeLevel.value);
    showNotice(`运行日志级别已切换为 ${runtimeLevel.value}`, "success");
    await refreshLogs();
  } catch (error) {
    showNotice(`切换日志级别失败：${errorText(error)}`, "error");
  }
}

/** 刷新日志的同时重算错误码聚合，两个视图保持一致。 */
async function refreshLogs() {
  await Promise.all([loadLogs(), loadErrorCodes()]);
}

async function openLogDir() {
  try {
    await api.openLogDir();
  } catch (error) {
    showNotice(`打开日志目录失败：${errorText(error)}`, "error");
  }
}

async function exportLogs() {
  const ok = await confirmDialog({
    title: "导出会话日志",
    message: "自动脱敏不等于完全匿名化，分享前请复核导出内容。",
    confirmLabel: "继续导出",
  });
  if (!ok) return;
  logBusy.value = true;
  exportPath.value = "";
  try {
    exportPath.value = await api.exportDiagnostics(logLevel.value);
    showNotice("诊断日志已导出，请在分享前复核", "success");
  } catch (error) {
    showNotice(`导出失败：${errorText(error)}`, "error");
  } finally {
    logBusy.value = false;
  }
}

async function copyLogs() {
  const text = visibleLogs.value
    .map((entry) => `${fmtTime(entry.timestamp)} [${entry.level}] ${entry.target}\n${entry.message}`)
    .join("\n");
  try {
    await navigator.clipboard.writeText(text);
    showNotice("日志已复制到剪贴板", "success");
  } catch {
    showNotice("复制失败，请手动选择文本", "error");
  }
}

async function explainRoute() {
  const host = routeHost.value.trim();
  if (!host || !Number.isInteger(routePort.value) || routePort.value < 1 || routePort.value > 65535) {
    showNotice("请输入主机名和 1 到 65535 的端口", "error");
    return;
  }
  routeBusy.value = true;
  routeResult.value = null;
  try {
    routeResult.value = await api.explainRoute(host, routePort.value);
  } catch (error) {
    showNotice(`解释路由失败：${errorText(error)}`, "error");
  } finally {
    routeBusy.value = false;
  }
}

function refreshAll() {
  void Promise.all([loadSites(), loadLogs(), loadErrorCodes()]);
}

// ===== 当前生效配置（连接后自动读取；断开即失效）=====
const runtimeConfig = ref<RuntimeConfigView | null>(null);
const configBusy = ref(false);
const configError = ref("");
/** YAML 原文默认收起：摘要才是主线，原文按需查。 */
const configOpen = ref(false);
const configFilter = ref("");

const configSummary = computed(() => runtimeConfig.value?.summary ?? null);
const configLines = computed(() => runtimeConfig.value?.yaml.split("\n") ?? []);
const configLineCount = computed(() => configLines.value.length);
const filteredConfig = computed(() => {
  const keyword = configFilter.value.trim().toLowerCase();
  if (!keyword) return configLines.value;
  return configLines.value.filter((line) => line.toLowerCase().includes(keyword));
});
const configMatches = computed(() => filteredConfig.value.length);
const configText = computed(() => filteredConfig.value.join("\n"));

/** 主用 DNS：内核 nameserver 的第一条 + 总量。 */
const dnsSummary = computed(() => {
  const list = configSummary.value?.dns_nameservers ?? [];
  if (!list.length) return "内核默认";
  return list.length > 1 ? `${list[0]}（共 ${list.length} 个）` : list[0];
});

async function loadRuntimeConfig() {
  if (!connected.value) return;
  configBusy.value = true;
  configError.value = "";
  try {
    runtimeConfig.value = await api.getRuntimeConfig();
  } catch (error) {
    runtimeConfig.value = null;
    configError.value = errorText(error);
  } finally {
    configBusy.value = false;
  }
}

async function copyConfig() {
  const text = runtimeConfig.value?.yaml;
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    showNotice("生效配置已复制（凭据已脱敏）", "success");
  } catch {
    showNotice("复制失败，请手动选择文本", "error");
  }
}

// ===== 候选池（为什么是这条线路）=====
const pool = ref<CandidatePool | null>(null);
const poolBusy = ref(false);
const poolError = ref("");
const poolLoadedAt = ref<number | null>(null);

const poolMembers = computed(() => pool.value?.members ?? []);
const poolAliveCount = computed(() => poolMembers.value.filter((member) => member.alive).length);
const poolLatencies = computed(() =>
  poolMembers.value
    .map((member) => member.latency_ms)
    .filter((latency): latency is number => latency != null),
);
const poolFastest = computed(() => (poolLatencies.value.length ? Math.min(...poolLatencies.value) : null));
const poolSlowest = computed(() => (poolLatencies.value.length ? Math.max(...poolLatencies.value) : null));
const poolModeLabel = computed(() => routingModeLabel(pool.value?.routing_mode ?? state.routingMode));
/** 手动指定的目标与实际出口不一致：故障切换过，值得显式告知。 */
const poolMismatch = computed(() => {
  const snapshot = pool.value;
  if (!snapshot?.desired || !snapshot.active || snapshot.desired === snapshot.active) return null;
  return snapshot;
});

function routingModeLabel(mode: string): string {
  if (mode === "global") return "全局代理";
  if (mode === "direct") return "全部直连";
  return "智能分流";
}

/** 延迟色阶与节点页同口径：极佳 <120ms、良好 ≤220ms、较慢 >220ms。 */
function pingClassOf(latency: number | null): string {
  if (latency == null) return "";
  if (latency < 120) return "ping-fast";
  if (latency <= 220) return "ping-medium";
  return "ping-slow";
}

function poolBucket(member: { latency_ms: number | null; alive: boolean }): string {
  if (!member.alive) return "failed";
  if (member.latency_ms == null) return "idle";
  const cls = pingClassOf(member.latency_ms);
  return cls === "ping-fast" ? "fast" : cls === "ping-medium" ? "medium" : "slow";
}

function poolPingClass(member: { latency_ms: number | null; alive: boolean }): string {
  return member.alive ? pingClassOf(member.latency_ms) : "ping-unreachable";
}

/** 延迟条按池内最慢值归一，至少留 6% 宽度以免看不到。 */
function poolBarWidth(member: { latency_ms: number | null }): string {
  const latency = member.latency_ms;
  if (latency == null) return "0%";
  const ceiling = Math.max(220, poolSlowest.value ?? latency);
  return `${Math.max(6, Math.round((latency / ceiling) * 100))}%`;
}

async function loadPool() {
  if (!connected.value) return;
  poolBusy.value = true;
  poolError.value = "";
  try {
    pool.value = await api.getCandidatePool();
    poolLoadedAt.value = Math.floor(Date.now() / 1000);
  } catch (error) {
    poolError.value = errorText(error);
  } finally {
    poolBusy.value = false;
  }
}

// 连接态决定两块诊断数据有没有得看：连上自动补齐，断开清空（不展示过期结论）。
const connected = computed(() => !!state.status?.active);

watch(connected, (isConnected) => {
  if (!isConnected) {
    runtimeConfig.value = null;
    configError.value = "";
    pool.value = null;
    poolError.value = "";
    poolLoadedAt.value = null;
    return;
  }
  void loadRuntimeConfig();
  void loadPool();
});

/** 换线/热切换会重写内核配置：自动重读，避免展示上一份配置。 */
watch(
  () => state.status?.last_switch?.at ?? 0,
  (next, previous) => {
    if (!connected.value || !next || next === previous) return;
    void loadRuntimeConfig();
    void loadPool();
  },
);

/** 切换原因的中文说明。 */
function switchReason(reason: string): string {
  if (reason === "failover") return "当前节点连续失败，自动换线";
  if (reason === "pool-exhausted") return "候选池没有可切换的节点，重新选路";
  if (reason === "subscription-refresh") return "订阅更新导致当前节点消失，重新选路";
  if (reason === "subscription-updated") return "订阅更新导致当前节点消失，重新选路";
  if (reason === "node-removed") return "当前线路被删除或停用，重新选路";
  if (reason === "manual-selection") return "手动切换";
  if (reason === "auto-selection") return "切回自动选择";
  if (reason === "manual") return "手动切换";
  return reason;
}

function fmtTime(timestamp: number | null) {
  return timestamp == null ? "—" : new Date(timestamp * 1000).toLocaleTimeString("zh-CN");
}

onMounted(async () => {
  await Promise.all([loadSites(), loadLogs(), loadErrorCodes()]);
  // 连上代理时两块诊断数据自动补齐：不必让用户逐块点「读取」。
  if (connected.value) {
    void loadRuntimeConfig();
    void loadPool();
  }
  // 轮询间隔从 2 秒放宽到 5 秒：诊断页要整表重绘 300 条连接记录，
  // 2 秒一次纯属浪费（连接记录本身也不是秒级变化的）。
  timer = window.setInterval(() => {
    if (document.hidden) return;
    void loadSites();
  }, 5000);
});

onUnmounted(() => {
  if (timer) window.clearInterval(timer);
});
</script>

<template>
  <section class="page-view">
    <div class="page-heading">
      <div>
        <h1>网络诊断</h1>
        <p class="page-subtitle">排查分流命中规则、实时连接链路与内核黑盒日志。</p>
      </div>
      <div class="heading-actions">
        <button class="secondary-button" @click="refreshAll">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
            <path d="M21.5 2v6h-6M21.34 15.57a10 10 0 1 1-.57-8.38l5.67-5.67"/>
          </svg>
          刷新
        </button>
      </div>
    </div>

    <!-- 顶部两栏并排：路由解释器 + 实时连接记录 -->
    <div class="diag-grid">
      <!-- 路由解释器 -->
      <section class="card diag-card route-tester-card">
        <div class="section-head inline">
          <div>
            <h2>路由分流测试模拟器</h2>
            <p>输入目标域名与端口，模拟真实数据包的路由分流走向。</p>
          </div>
        </div>
        <div class="route-form">
          <input
            v-model="routeHost"
            placeholder="如 github.com 或 bilibili.com"
            @keydown.enter="explainRoute"
          />
          <input
            v-model.number="routePort"
            type="number"
            min="1"
            max="65535"
            placeholder="443"
            @keydown.enter="explainRoute"
          />
          <button class="primary-button" :disabled="routeBusy" @click="explainRoute">
            {{ routeBusy ? "测试中…" : "测试" }}
          </button>
        </div>

        <!-- 判定结果盒 (Verdict Box) -->
        <div
          v-if="routeResult"
          class="route-verdict-box"
          :class="{
            'verdict-direct': routeResult.target === 'DIRECT',
            'verdict-proxy': routeResult.target !== 'DIRECT' && routeResult.target !== 'REJECT',
            'verdict-reject': routeResult.target === 'REJECT',
          }"
        >
          <div class="verdict-header">
            <svg
              v-if="routeResult.target === 'DIRECT'"
              width="16"
              height="16"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2.5"
            >
              <polyline points="20 6 9 17 4 12"/>
            </svg>
            <svg
              v-else-if="routeResult.target === 'REJECT'"
              width="16"
              height="16"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2.5"
            >
              <circle cx="12" cy="12" r="10"/><line x1="15" y1="9" x2="9" y2="15"/><line x1="9" y1="9" x2="15" y2="15"/>
            </svg>
            <svg
              v-else
              width="16"
              height="16"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2.5"
            >
              <polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2"/>
            </svg>
            路由判定：{{ targetText }}
          </div>
          <div class="verdict-body">
            <div class="verdict-row">
              <span class="v-label">命中规则：</span>
              <span class="v-value mono">{{ decisionText }}</span>
            </div>
            <div class="verdict-row">
              <span class="v-label">DNS 解析：</span>
              <span class="v-value mono">{{ routeResult.resolved_ips.join("、") || "未触发域名解析" }}</span>
            </div>
            <div v-if="routeResult.note" class="verdict-row">
              <span class="v-label">判定说明：</span>
              <span class="v-value">{{ routeResult.note }}</span>
            </div>
          </div>
        </div>
        <p v-else class="muted route-hint">输入域名和端口后回车或点击测试，查看该请求会被分流至何处。</p>
      </section>

      <!-- 连接记录 -->
      <section class="card diag-card site-flow-card">
        <div class="section-head inline">
          <div>
            <h2>最近连接流 (Live Connections)</h2>
            <p>实时监听通过本机的网络连接链路与分流动作（最多 300 条；绿点=仍在连接，灰点=已关闭）。</p>
          </div>
          <span class="pulse-indicator">● 监听中</span>
        </div>
        <div class="site-log-list">
          <div v-for="item in sites" :key="item.id" class="site-log-line">
            <time>{{ new Date(item.at * 1000).toLocaleTimeString("zh-CN") }}</time>
            <span class="site-host" :title="item.host">
              <span class="site-host-text">
                {{ item.port && item.port !== 80 && item.port !== 443 ? `${item.host}:${item.port}` : item.host }}
              </span>
              <!-- 状态点：绿=仍建立中，灰=已关闭。宁可区分，也不把历史全画成绿的。 -->
              <i
                class="site-live-dot"
                :class="{ 'is-live': item.active }"
                :title="item.active ? '连接中' : '已关闭'"
                :aria-label="item.active ? '连接中' : '已关闭'"
                role="img"
              ></i>
            </span>
            <span
              class="tag"
              :class="{
                accent: item.via !== '直连' && item.via !== 'REJECT',
                good: item.via === '直连',
                bad: item.via === 'REJECT',
              }"
            >
              {{ item.via }}
            </span>
            <span v-if="item.outbound && item.outbound !== item.via" class="site-outbound">{{ item.outbound }}</span>
          </div>
          <div v-if="!sites.length" class="empty-state-mini">
            <span>📡</span>
            <p>连接后，网络访问记录会在此实时滚动更新</p>
          </div>
        </div>
      </section>
    </div>

    <!-- 终端样式会话日志 (Terminal Console) -->
    <section class="card diag-card terminal-card">
      <div class="terminal-bar">
        <div class="terminal-title">
          <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
            <polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/>
          </svg>
          会话运行日志 (Console Logs)
        </div>
        <div class="terminal-actions">
          <div class="terminal-level-select">
            <label for="diag-level-select" class="sr-only">级别</label>
            <select id="diag-level-select" v-model="logLevel" @change="loadLogs">
              <option v-for="level in ['TRACE', 'DEBUG', 'INFO', 'WARN', 'ERROR']" :key="level">{{ level }}</option>
            </select>
          </div>
          <button
            class="secondary-button mini"
            :disabled="!visibleLogs.length"
            title="复制当前筛选下的全部日志"
            @click="copyLogs"
          >
            复制
          </button>
          <button class="secondary-button mini" :disabled="logBusy" title="导出脱敏日志文件" @click="exportLogs">
            {{ logBusy ? "导出中…" : "导出" }}
          </button>
        </div>
      </div>

      <!-- 终端工具栏：模块 / 采集级别 / 目录 / 刷新，与标题栏分层，避免窄宽度挤成两行 -->
      <div class="terminal-tools">
        <div class="terminal-level-select">
          <label for="diag-target-select">模块</label>
          <select id="diag-target-select" v-model="logTarget" @change="loadLogs">
            <option value="">全部</option>
            <option v-for="target in logTargets" :key="target" :value="target">{{ target }}</option>
          </select>
        </div>
        <div class="terminal-level-select">
          <label for="diag-runtime-level">采集级别</label>
          <select id="diag-runtime-level" v-model="runtimeLevel" @change="applyRuntimeLevel">
            <option v-for="level in ['trace', 'debug', 'info', 'warn', 'error']" :key="level">{{ level }}</option>
          </select>
        </div>
        <button class="secondary-button mini" @click="openLogDir">打开日志目录</button>
        <button class="secondary-button mini" @click="refreshLogs">↻ 刷新</button>
        <span class="terminal-count muted">{{ visibleLogs.length }} 条</span>
      </div>

      <div v-if="errorCodes.length" class="code-summary" role="list">
        <span class="code-summary-label">错误码</span>
        <button
          v-for="item in errorCodes"
          :key="item.code"
          type="button"
          class="code-chip"
          :class="{ 'is-active': logCode === item.code }"
          :aria-pressed="logCode === item.code"
          @click="toggleCode(item.code)"
        >
          <span class="code-chip-name">{{ item.code }}</span>
          <span class="code-chip-count">{{ item.count }}</span>
        </button>
        <button v-if="logCode" type="button" class="code-chip is-clear" @click="logCode = ''">显示全部</button>
      </div>

      <p v-if="exportPath" class="export-path" role="status">已导出脱敏日志到：{{ exportPath }}</p>
      <p v-if="logError" class="diagnostic-error" role="alert">日志读取失败：{{ logError }}</p>

      <div class="terminal-screen">
        <article
          v-for="entry in visibleLogs"
          :key="entry.id"
          class="terminal-line"
          :class="{
            'lvl-err': entry.level === 'ERROR',
            'lvl-warn': entry.level === 'WARN',
            'lvl-info': entry.level === 'INFO',
            'lvl-debug': entry.level === 'DEBUG' || entry.level === 'TRACE',
          }"
        >
          <span class="term-time">[{{ fmtTime(entry.timestamp) }}]</span>
          <span class="term-lvl">[{{ entry.level }}]</span>
          <span class="term-target">{{ entry.target }}</span>
          <pre class="term-msg">{{ entry.message }}</pre>
        </article>
        <div v-if="!visibleLogs.length" class="empty-terminal">
          <span>>_</span>
          <p v-if="logCode">当前错误码 {{ logCode }} 下暂无日志</p>
          <p v-else>当前级别 [{{ logLevel }}] 下暂无日志事件</p>
        </div>
      </div>
    </section>

    <!-- 当前生效配置：连接后自动读取，摘要优先、YAML 原文按需展开 -->
    <section class="card diag-card">
      <div class="section-head inline">
        <div>
          <h2>当前生效配置</h2>
          <p>内核实际加载的配置（凭据已脱敏），用来核对端口、DNS 与规则规模。</p>
        </div>
        <div class="diag-head-actions">
          <span class="diag-state-pill" :class="{ 'is-live': connected }">
            {{ connected ? "已生效" : "未连接" }}
          </span>
          <button
            class="secondary-button mini"
            :disabled="configBusy || !connected"
            @click="loadRuntimeConfig"
          >
            {{ configBusy ? "读取中…" : "刷新" }}
          </button>
        </div>
      </div>

      <p v-if="!connected" class="diag-placeholder">
        代理未连接时没有生效配置；连接后这里会自动显示内核正在使用的端口、DNS 与规则。
      </p>

      <template v-else>
        <p v-if="configError" class="diagnostic-error" role="alert">{{ configError }}</p>
        <p v-else-if="configBusy && !runtimeConfig" class="diag-placeholder">正在读取内核配置…</p>
        <p v-else-if="!runtimeConfig" class="diag-placeholder">
          内核还没有写入生效配置（刚启动或热加载失败）。点「刷新」重试，或到下方日志看内核报错。
        </p>

        <template v-else>
          <div class="diag-metrics">
            <div class="diag-metric">
              <span class="diag-metric-label">混合端口</span>
              <span class="diag-metric-value">{{ configSummary?.mixed_port ?? "—" }}</span>
            </div>
            <div class="diag-metric">
              <span class="diag-metric-label">分流规则</span>
              <span class="diag-metric-value">{{ configSummary?.rule_count ?? 0 }}<small>条</small></span>
            </div>
            <div class="diag-metric">
              <span class="diag-metric-label">接入节点</span>
              <span class="diag-metric-value">{{ configSummary?.proxy_count ?? 0 }}<small>个</small></span>
            </div>
            <div class="diag-metric">
              <span class="diag-metric-label">策略组</span>
              <span class="diag-metric-value">{{ configSummary?.group_count ?? 0 }}<small>个</small></span>
            </div>
          </div>

          <div class="diag-kv">
            <div class="diag-kv-row">
              <span class="diag-kv-key">DNS 解析</span>
              <span class="diag-kv-val mono">{{ dnsSummary }}</span>
              <span class="diag-kv-tag">{{ configSummary?.dns_mode || "默认" }}</span>
            </div>
            <div class="diag-kv-row">
              <span class="diag-kv-key">流量接管</span>
              <span class="diag-kv-val">
                {{ configSummary?.tun_enabled ? "虚拟网卡 TUN（全量接管）" : "系统代理（浏览器与常用客户端）" }}
              </span>
            </div>
            <div class="diag-kv-row">
              <span class="diag-kv-key">内核日志</span>
              <span class="diag-kv-val mono">
                {{ configSummary?.log_level || "—" }}{{ configSummary?.allow_lan ? " · 允许局域网接入" : "" }}
              </span>
            </div>
            <div class="diag-kv-row">
              <span class="diag-kv-key">生成时间</span>
              <span class="diag-kv-val">
                {{ fmtTime(runtimeConfig.generated_at) }}
                <span class="diag-kv-hint">本次连接或热切换后写入</span>
              </span>
            </div>
            <div class="diag-kv-row">
              <span class="diag-kv-key">配置文件</span>
              <span class="diag-kv-val mono" :title="runtimeConfig.path">{{ runtimeConfig.path }}</span>
            </div>
          </div>

          <div class="config-viewer" :class="{ 'is-open': configOpen }">
            <div class="config-bar">
              <button
                type="button"
                class="config-toggle"
                :aria-expanded="configOpen"
                @click="configOpen = !configOpen"
              >
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round">
                  <polyline points="9 18 15 12 9 6"/>
                </svg>
                完整 YAML
                <span class="muted">{{ configLineCount }} 行</span>
              </button>
              <template v-if="configOpen">
                <input
                  v-model="configFilter"
                  class="config-filter"
                  placeholder="过滤关键词，如 dns / rule / tun"
                  spellcheck="false"
                />
                <span class="muted config-hits">{{ configMatches }} 行命中</span>
              </template>
              <button class="secondary-button mini config-copy" @click="copyConfig">复制</button>
            </div>
            <pre v-if="configOpen" class="runtime-config-body">{{ configText }}</pre>
          </div>
        </template>
      </template>
    </section>

    <!-- 候选池：解释「为什么现在走这条线路」 -->
    <section class="card diag-card">
      <div class="section-head inline">
        <div>
          <h2>候选池</h2>
          <p>当前连接放进内核的节点；换线只在这几个里选，不重启内核。</p>
        </div>
        <div class="diag-head-actions">
          <span
            v-if="pool && poolMembers.length"
            class="diag-state-pill"
            :class="poolAliveCount === poolMembers.length ? 'is-live' : 'is-warn'"
          >
            {{ poolAliveCount }}/{{ poolMembers.length }} 可用
          </span>
          <button class="secondary-button mini" :disabled="poolBusy || !connected" @click="loadPool">
            {{ poolBusy ? "读取中…" : "刷新" }}
          </button>
        </div>
      </div>

      <p v-if="!connected" class="diag-placeholder">
        代理未连接时没有候选池；连接后这里会列出内核里可立即切换的节点与各自延迟。
      </p>
      <p v-else-if="poolError" class="diagnostic-error" role="alert">{{ poolError }}</p>
      <p v-else-if="poolBusy && !pool" class="diag-placeholder">正在读取候选池…</p>
      <p v-else-if="pool && !poolMembers.length" class="diag-placeholder">
        当前连接还没有候选池。断开重连后会按可用线路重新挑选。
      </p>

      <template v-else-if="pool">
        <div class="pool-list">
          <div
            v-for="(member, index) in poolMembers"
            :key="member.id"
            class="pool-item"
            :class="{ 'is-current': member.current, 'is-dead': !member.alive }"
          >
            <span class="pool-index">{{ index + 1 }}</span>
            <div class="pool-copy">
              <span class="pool-name" :title="member.name">{{ member.name }}</span>
              <div class="pool-bar-track">
                <div class="pool-bar" :class="poolBucket(member)" :style="{ width: poolBarWidth(member) }"></div>
              </div>
            </div>
            <span class="ping-badge" :class="poolPingClass(member)">
              {{ member.alive ? (member.latency_ms != null ? `${member.latency_ms} ms` : "未测速") : "已失效" }}
            </span>
            <span class="pool-badge" :class="{ 'is-current': member.current, 'is-dead': !member.alive }">
              {{ member.current ? "当前出口" : member.alive ? "备选" : "不可用" }}
            </span>
          </div>
        </div>

        <div v-if="poolMismatch" class="pool-alert" role="status">
          <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
            <path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/>
            <line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/>
          </svg>
          <span>
            手动目标是 <b>{{ poolMismatch.desired }}</b>，实际出口是 <b>{{ poolMismatch.active }}</b>：
            目标线路不可用后已自动换线，恢复后可在节点页重新指定。
          </span>
        </div>

        <div class="pool-summary">
          <span>路由模式 <b>{{ poolModeLabel }}</b></span>
          <span>池内延迟 <b>{{ poolFastest ?? "—" }} – {{ poolSlowest ?? "—" }} ms</b></span>
          <span v-if="pool.last_switch">
            最近换线 <b>{{ switchReason(pool.last_switch.reason) }}</b> · {{ fmtTime(pool.last_switch.at) }}
            <template v-if="pool.last_switch.from || pool.last_switch.to">
              （{{ pool.last_switch.from || "?" }} → {{ pool.last_switch.to || "?" }}）
            </template>
            <template v-if="pool.last_switch.failures">
              · 连续失败 {{ pool.last_switch.failures }} 次
            </template>
            <template v-if="pool.last_switch.latency_delta_ms != null">
              · 延迟差 {{ pool.last_switch.latency_delta_ms }} ms
            </template>
          </span>
          <span v-else>本次连接还没有发生过换线</span>
          <span v-if="poolLoadedAt" class="pool-loaded">读取于 {{ fmtTime(poolLoadedAt) }}</span>
        </div>

        <details v-if="pool.history.length > 1" class="pool-history">
          <summary class="muted">切换时间线（{{ pool.history.length }} 条）</summary>
          <ul class="pool-history-list">
            <li v-for="(item, index) in pool.history" :key="`${item.at}-${index}`">
              <span class="pool-meta">{{ fmtTime(item.at) }}</span>
              <span>{{ switchReason(item.reason) }}</span>
              <span v-if="item.from || item.to" class="pool-meta">
                {{ item.from || "?" }} → {{ item.to || "?" }}
              </span>
              <span v-if="item.failures" class="pool-meta">
                连续失败 {{ item.failures }} 次
              </span>
              <span v-if="item.failure_started_at" class="pool-meta">
                故障始于 {{ fmtTime(item.failure_started_at) }}
              </span>
              <details v-if="item.candidates?.length" class="pool-candidates">
                <summary class="pool-meta">候选结果（{{ item.candidates.length }}）</summary>
                <ul class="pool-candidate-list">
                  <li
                    v-for="probe in item.candidates"
                    :key="`${probe.id}-${probe.name}`"
                  >
                    <span>{{ probe.name }}</span>
                    <span class="pool-meta">
                      {{ probe.latency_ms != null ? `${probe.latency_ms} ms` : (probe.error || "失败") }}
                    </span>
                  </li>
                </ul>
              </details>
            </li>
          </ul>
        </details>
      </template>
    </section>

  </section>
</template>
