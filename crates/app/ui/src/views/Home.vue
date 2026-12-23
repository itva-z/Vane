<script setup lang="ts">
// 首页：一屏现代化仪表盘。只回答 4 个核心问题——连上了吗 / 走哪条路 / 用哪条线 / 状况如何。
import { computed, ref, watch } from "vue";
import { api, type ExitIp } from "../api";
import ErrorPanel from "../components/ErrorPanel.vue";
import { networkKindLabel, regionName } from "../ui/region";
import {
  aliveNodeCount,
  changeRouting,
  clearError,
  errorText,
  formatBytes,
  formatLatency,
  hasNodes,
  healthAlarm,
  healthLayers,
  expiredSubs,
  exhaustedSubs,
  lastSubError,
  loadNodes,
  loadSubs,
  nodesUnmeasured,
  registeredKernels,
  subsExpiringSoon,
  subsWithoutNodes,
  restartKernel,
  selectedNodeLabel,
  selectedNodeLatency,
  showNotice,
  startProxy,
  state,
  stopProxy,
  toggleAutoSelection,
  toggleSysProxy,
  toggleTun,
  truncateNodeName,
} from "../store";

const emit = defineEmits<{
  (e: "open-drawer"): void;
  (e: "goto", tab: "nodes" | "subs" | "settings" | "diagnostics"): void;
  /** 请求由外壳切到节点页并立即开始一轮测速。 */
  (e: "speed-test"): void;
}>();

const welcomeUrl = ref("");
const firstRunBusy = ref(false);
const welcomeError = ref("");

// 实时吞吐波形历史队列（最多保留 16 个采样点）
const downloadHistory = ref<number[]>([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

watch(
  () => state.traffic.down_bps,
  (newVal) => {
    const list = [...downloadHistory.value.slice(1), newVal || 0];
    downloadHistory.value = list;
  },
);

const routingModes = [
  { value: "smart", label: "智能分流", hint: "国内直连 · 海外自动加速 (推荐)" },
  { value: "global", label: "全局代理", hint: "所有外发流量均经代理节点" },
  { value: "direct", label: "全部直连", hint: "停用代理转发 · 保持本地网络" },
] as const;

const active = computed(() => state.status?.active === true);
const running = computed(() => state.status?.running === true);
const connected = computed(() => active.value && running.value);
/** 内核崩溃循环（S-02）：达到上限后后端不再自动重启，界面必须给出原因和下一步。 */
const crash = computed(() => state.status?.crash ?? null);

const statusTitle = computed(() => {
  if (state.busy) return "正在处理…";
  if (!active.value) return "代理未连接";
  if (!running.value) return "连接异常";
  return "代理已连接";
});

const statusBadge = computed(() => {
  if (state.busy) return { text: "处理中", class: "offline" };
  if (!active.value) return { text: "直连上网中", class: "offline" };
  if (!running.value) return { text: "连接异常", class: "error" };
  return { text: "在线保障中", class: "online" };
});

const exitIp = ref<ExitIp | null>(null);

/**
 * 出境 IP 后面跟的归属地标注，形如 `[新加坡 机房IP]`。
 * 类型由后端查 ip-api 得到（hosting/mobile 判定），查不到就只给国家名。
 */
const exitGeo = computed(() => {
  const view = exitIp.value;
  if (!view) return null;
  const name = regionName(view.country);
  if (!name) return null;
  const kind = networkKindLabel(view.ip_type);
  return kind ? `[${name} ${kind}]` : `[${name}]`;
});

/** 悬停时给出反查依据：ISP/ASN 原文 + 数据来源，方便用户自行核对。 */
const exitGeoHint = computed(() => {
  const view = exitIp.value;
  if (!view) return "";
  const detail = view.org || view.isp;
  return detail
    ? `${detail}（归属地与 IP 类型由 ip-api.com 反查，仅供参考）`
    : "归属地与 IP 类型由 ip-api.com 反查，仅供参考";
});

async function refreshExitIp() {
  if (!connected.value) {
    exitIp.value = null;
    return;
  }
  try {
    exitIp.value = await api.getExitIp();
  } catch {
    exitIp.value = null;
  }
}

watch(
  connected,
  (val) => {
    if (val) {
      void refreshExitIp();
    } else {
      exitIp.value = null;
    }
  },
  { immediate: true },
);

const statusSubtitle = computed(() => {
  if (!active.value) return "点击右侧「连接」开始使用智能加速与分流";
  const mode = routingModes.find((item) => item.value === state.routingMode);
  const detail = mode ? `${mode.label} · ${mode.hint}` : "";
  return state.sysProxyOwned ? `${detail} · 系统代理已就绪 (127.0.0.1:${state.port})` : detail;
});

/** 连接成功后展示在标题旁的节点名 */
const connectedNode = computed(() => (connected.value ? state.status?.node_name : null));

/** 节点名过长时截断显示，完整名字留在 title 里 */
const shortConnectedNode = computed(() => truncateNodeName(connectedNode.value));

/** 当前选中的节点完整 DTO（获取协议、端口等信息） */
const currentNode = computed(() => {
  if (!state.nodes.length) return null;
  if (state.selection.mode === "manual" && state.selection.node_id != null) {
    return state.nodes.find((n) => n.id === state.selection.node_id) || null;
  }
  if (state.status?.node_name) {
    return state.nodes.find((n) => n.name === state.status?.node_name) || null;
  }
  return state.nodes[0] || null;
});

/** 线路卡片里的节点名：过长时截断，完整名字留在 title 里 */
const shortNodeLabel = computed(() => truncateNodeName(selectedNodeLabel.value));

/** 依据节点名称智能提取地区国旗 emoji */
function getNodeFlag(name: string): string {
  if (!name) return "🌐";
  const upper = name.toUpperCase();
  if (upper.includes("HK") || upper.includes("香港") || upper.includes("HONG KONG")) return "🇭🇰";
  if (upper.includes("JP") || upper.includes("日本") || upper.includes("JAPAN") || upper.includes("东京")) return "🇯🇵";
  if (upper.includes("SG") || upper.includes("新加坡") || upper.includes("SINGAPORE") || upper.includes("狮城")) return "🇸🇬";
  if (upper.includes("US") || upper.includes("美国") || upper.includes("UNITED STATES")) return "🇺🇸";
  if (upper.includes("TW") || upper.includes("台湾") || upper.includes("TAIWAN")) return "🇨🇳";
  if (upper.includes("KR") || upper.includes("韩国") || upper.includes("KOREA")) return "🇰🇷";
  if (upper.includes("UK") || upper.includes("英国") || upper.includes("BRITAIN")) return "🇬🇧";
  if (upper.includes("DE") || upper.includes("德国") || upper.includes("GERMANY")) return "🇩🇪";
  if (upper.includes("CA") || upper.includes("加拿大") || upper.includes("CANADA")) return "🇨🇦";
  if (upper.includes("AU") || upper.includes("澳大利亚") || upper.includes("AUSTRALIA")) return "🇦🇺";
  return "⚡";
}

/** 虚拟网卡徽标：开关一打开就变绿，不必等内核重启完成 */
const tunBadge = computed(() => {
  const on = state.status?.tun === true;
  const want = state.preferences?.tun_enabled === true;
  if (on) return { online: true, text: "已开启" };
  if (want) return { online: true, text: active.value ? "切换中…" : "连接时生效" };
  return { online: false, text: "已关闭" };
});

/** 三档滑块位置 */
const modeIndex = computed(() => {
  const index = routingModes.findIndex((item) => item.value === state.routingMode);
  return index < 0 ? 0 : index;
});

/** 连接失败提示及对应动作 */
const failure = computed(() => {
  if (!active.value) return null;
  if (running.value) return null;
  if (state.health.status === "unhealthy" && state.entry?.ok === false) {
    return {
      text: "本地端口未响应",
      action: "重启内核",
      run: () => void restartKernel(),
    };
  }
  if (state.health.status === "unhealthy") {
    return { text: "已连上但无法正常联网", action: "更换节点", run: () => emit("open-drawer") };
  }
  return { text: "连接异常", action: "换节点", run: () => emit("open-drawer") };
});

/** 实时速率图表 SVG 计算（320 x 42） */
const sparklinePoints = computed(() => {
  const data = downloadHistory.value;
  const width = 320;
  const height = 40;
  const max = Math.max(...data, 1024 * 1024 * 2); // 至少 2MB 为量程底线
  const step = width / (data.length - 1);

  const pts = data.map((val, i) => {
    const x = Math.round(i * step * 10) / 10;
    // 留出 4px 上下 padding
    const y = Math.round((height - 4 - (val / max) * (height - 8)) * 10) / 10;
    return { x, y };
  });

  const lineD = pts.reduce((acc, pt, i) => (i === 0 ? `M ${pt.x},${pt.y}` : `${acc} L ${pt.x},${pt.y}`), "");
  const fillD = `${lineD} L ${width},${height} L 0,${height} Z`;

  return { lineD, fillD };
});

async function connect() {
  await startProxy();
}

async function disconnect() {
  await stopProxy();
}

async function firstRun() {
  const url = welcomeUrl.value.trim();
  if (!url || firstRunBusy.value) return;
  firstRunBusy.value = true;
  welcomeError.value = "";
  try {
    const id = await api.addSubscription("", url, null, 360, false);
    const result = await api.refreshSubscription(id);
    if (!result.added && !result.updated) {
      welcomeError.value = "没有获取到可用线路";
      return;
    }
    welcomeUrl.value = "";
    await Promise.all([loadNodes(), loadSubs()]);
    const ok = await startProxy();
    if (!ok) {
      const reason = state.connectError || "没能连上";
      welcomeError.value = reason;
      showNotice(`订阅已导入，但连接失败：${reason}`, "error");
      return;
    }
    showNotice("已连接，浏览器可直接上网", "success");
  } catch (error) {
    welcomeError.value = errorText(error);
  } finally {
    firstRunBusy.value = false;
  }
}

/**
 * 有订阅但没线路时的「重新拉取」：把启用的订阅逐个刷新一遍。
 *
 * 逐个 await 而不是并发：订阅刷新在后端本来就按 URL 串行化，
 * 这里并发只会让失败提示互相覆盖，用户看不出是哪一条坏了。
 */
async function retrySubscriptions() {
  if (firstRunBusy.value) return;
  firstRunBusy.value = true;
  try {
    let refreshed = 0;
    for (const sub of state.subs.filter((item) => item.enabled)) {
      try {
        await api.refreshSubscription(sub.id);
        refreshed += 1;
      } catch (error) {
        welcomeError.value = errorText(error);
      }
    }
    await Promise.all([loadNodes(), loadSubs()]);
    if (hasNodes.value) {
      showNotice("订阅已恢复，可以连接了", "success");
    } else {
      welcomeError.value = welcomeError.value || "订阅仍未返回可用线路，请检查订阅设置";
      showNotice("仍然没有拿到线路，请到订阅页检查地址", "error");
    }
    if (refreshed === 0 && !welcomeError.value) {
      welcomeError.value = "没有启用的订阅可刷新，请到订阅页添加或启用";
    }
  } finally {
    firstRunBusy.value = false;
  }
}

function fmtRate(bytes: number): string {
  if (!bytes) return "0";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index++;
  }
  return `${value.toFixed(value >= 100 || index === 0 ? 0 : 1)} ${units[index]}`;
}
</script>

<template>
  <section class="page-view">
    <div class="page-heading">
      <div>
        <h1>连接总览</h1>
        <p class="page-subtitle">实时网络加速引擎状态、智能分流与性能仪表盘。</p>
      </div>
      <div v-if="hasNodes" class="heading-actions">
        <button class="btn-ghost" title="快速更换线路" @click="emit('open-drawer')">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><path d="M12 20h9"/><path d="M16.5 3.5a2.121 2.121 0 0 1 3 3L7 19l-4 1 1-4L16.5 3.5z"/></svg>
          换节点
        </button>
        <button class="btn-ghost" title="切到节点页并立即开始测速" @click="emit('speed-test')">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2"/></svg>
          一键测速
        </button>
      </div>
    </div>

    <!-- 订阅到期提醒：已连接时的非阻塞徽标，不打断使用 -->
    <section
      v-if="connected && (expiredSubs.length || exhaustedSubs.length || subsExpiringSoon.length)"
      class="card issue-banner"
      role="status"
    >
      <div class="crash-copy">
        <strong v-if="expiredSubs.length || exhaustedSubs.length">
          订阅{{ expiredSubs.length ? "已过期" : "流量已用尽" }}，换线会失败
        </strong>
        <strong v-else>订阅将在 3 天内到期</strong>
        <p>
          <template v-if="expiredSubs.length">
            {{ expiredSubs[0].name }} 已到期，当前线路还能用，但续费后请重新更新订阅。
          </template>
          <template v-else-if="exhaustedSubs.length">
            {{ exhaustedSubs[0].name }} 流量已用尽，服务商可能随时断开。
          </template>
          <template v-else>
            {{ subsExpiringSoon[0].name }} 将于
            {{ new Date((subsExpiringSoon[0].expire_at ?? 0) * 1000).toLocaleDateString("zh-CN") }}
            到期。
          </template>
        </p>
      </div>
      <div class="crash-actions">
        <button class="secondary-button mini" @click="emit('goto', 'subs')">去订阅页</button>
      </div>
    </section>

    <!-- 有线路但一次都没测速：给一个明确的下一步，而不是让用户直接连上才发现慢 -->
    <section v-if="nodesUnmeasured && !state.latencyTest.running" class="card issue-banner" role="status">
      <div class="crash-copy">
        <strong>有 {{ state.nodes.length }} 条线路尚未测速</strong>
        <p>先测一次速能选到更快的出口；不测速也能连接，会自动使用缓存/首个可用线路。</p>
      </div>
      <div class="crash-actions">
        <button class="secondary-button mini" @click="emit('goto', 'nodes')">去测速</button>
      </div>
    </section>

    <!-- 内核崩溃循环：持续故障，给出一键重启与日志入口，而不是让用户对着「连接异常」猜 -->
    <section v-if="crash?.gave_up" class="card crash-banner" role="alert">
      <div class="crash-copy">
        <strong>内核连续 {{ crash.count }} 次异常退出，已停止自动重启</strong>
        <p>
          最近一次退出码：{{ crash.last_exit_code ?? "未知" }}。常见原因是内核配置非法、
          端口被占用，或被安全软件拦截。
        </p>
      </div>
      <div class="crash-actions">
        <button class="primary-button mini" :disabled="state.busy" @click="restartKernel">
          重新连接
        </button>
        <button class="secondary-button mini" @click="emit('goto', 'diagnostics')">查看日志</button>
      </div>
    </section>

    <!-- 持续错误：留在页面内，带 code / 建议 / 重试 -->
    <ErrorPanel
      v-if="state.lastError"
      :error="state.lastError"
      :busy="state.busy"
      @retry="startProxy()"
      @dismiss="clearError"
      @diagnostics="emit('goto', 'diagnostics')"
    />

    <!-- 空态四分支：每种「装了却用不起来」的情况都给出下一步，而不是笼统的「连不上」 -->
    <section v-if="!hasNodes" class="home-hero card">
      <!-- 1) 订阅到期 -->
      <div v-if="expiredSubs.length" class="home-welcome">
        <h2>订阅已过期</h2>
        <p>
          {{ expiredSubs[0].name }} 已于
          {{ new Date((expiredSubs[0].expire_at ?? 0) * 1000).toLocaleDateString("zh-CN") }}
          到期，线路无法再使用。
        </p>
        <div class="home-welcome-row">
          <button class="primary-button large" @click="emit('goto', 'subs')">
            去订阅页续费或更换
          </button>
        </div>
      </div>

      <!-- 2) 流量用尽 -->
      <div v-else-if="exhaustedSubs.length" class="home-welcome">
        <h2>订阅流量已用尽</h2>
        <p>
          {{ exhaustedSubs[0].name }} 的已用流量达到套餐上限（
          {{ fmtRate(exhaustedSubs[0].download_bytes + exhaustedSubs[0].upload_bytes) }} /
          {{ fmtRate(exhaustedSubs[0].total_bytes) }}）。
        </p>
        <div class="home-welcome-row">
          <button class="primary-button large" @click="emit('goto', 'subs')">
            去订阅页续费或更换
          </button>
        </div>
      </div>

      <!-- 3) 有订阅但没拿到线路 -->
      <div v-else-if="subsWithoutNodes" class="home-welcome">
        <h2>订阅里没有可用线路</h2>
        <p v-if="lastSubError" class="diagnostic-error" role="alert">
          {{ lastSubError }}
        </p>
        <p v-else>订阅地址可能失效，或内容格式不受支持。</p>
        <div class="home-welcome-row">
          <button class="primary-button large" :disabled="firstRunBusy" @click="retrySubscriptions">
            {{ firstRunBusy ? "正在刷新…" : "重新拉取订阅" }}
          </button>
          <button class="secondary-button" @click="emit('goto', 'subs')">检查订阅设置</button>
        </div>
      </div>

      <!-- 4) 全新安装：直接贴订阅 -->
      <div v-else class="home-welcome">
        <h2>贴上订阅即可使用</h2>
        <p>不用改设置。国内网站直连，其余自动选择最快线路。</p>
        <div class="home-welcome-row">
          <input
            v-model="welcomeUrl"
            placeholder="粘贴订阅地址"
            aria-label="订阅地址"
            :disabled="firstRunBusy"
            @keydown.enter="firstRun"
          />
          <button
            class="primary-button large"
            :disabled="firstRunBusy || !welcomeUrl.trim() || !registeredKernels.length"
            @click="firstRun"
          >
            {{ firstRunBusy ? "正在获取线路…" : "开始使用" }}
          </button>
        </div>
        <p v-if="welcomeError" class="diagnostic-error" role="alert">{{ welcomeError }}</p>
        <button class="text-button welcome-link" @click="emit('goto', 'nodes')">已有分享链接？去节点页导入</button>
      </div>
    </section>

    <template v-else>
      <!-- 主状态面板：光圈状态、模式分段控制器、核心控制按钮 -->
      <section class="home-hero card">
        <div class="home-status">
          <div class="hero-radar" :class="{ active: connected, error: failure }">
            <div class="radar-dot" :class="connected ? 'online' : failure ? 'error' : 'offline'"></div>
          </div>
          <div class="home-copy">
            <transition name="fade" mode="out-in">
              <h2 :key="`${statusTitle}-${connectedNode ?? ''}`">
                {{ statusTitle }}
                <span class="hero-status-badge" :class="statusBadge.class">{{ statusBadge.text }}</span>
                <span v-if="connectedNode" class="hero-node" :title="connectedNode">· {{ shortConnectedNode }}</span>
              </h2>
            </transition>
            <p class="home-subtitle">{{ statusSubtitle }}</p>
            <transition name="fade">
              <p v-if="failure" class="diagnostic-error" role="alert">
                {{ failure.text }}
                <button class="text-button" @click="failure.run">{{ failure.action }} →</button>
              </p>
            </transition>
          </div>
          <button
            v-if="!active"
            class="primary-button large"
            :disabled="state.busy || !!state.statusError || !registeredKernels.length"
            @click="connect"
          >
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round">
              <path d="M18.36 6.64a9 9 0 1 1-12.73 0"/><line x1="12" y1="2" x2="12" y2="12"/>
            </svg>
            {{ state.busy ? "正在连接…" : "一键连接" }}
          </button>
          <button v-else class="danger-button large" :disabled="state.busy" @click="disconnect">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5">
              <rect x="6" y="6" width="12" height="12" rx="2"/>
            </svg>
            {{ state.busy ? "正在断开…" : "断开连接" }}
          </button>
        </div>

        <!-- 模式三档滑块：现代分段控制器 -->
        <div class="home-modes" role="group" aria-label="路由模式">
          <div class="home-mode-pill" :style="{ '--i': modeIndex }" aria-hidden="true"></div>
          <button
            v-for="item in routingModes"
            :key="item.value"
            type="button"
            class="home-mode"
            :class="{ active: state.routingMode === item.value }"
            :disabled="state.busy"
            @click="changeRouting(item.value)"
          >
            <strong class="home-mode-title">
              <svg v-if="item.value === 'smart'" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><circle cx="12" cy="12" r="10"/><path d="M12 16v-4"/><path d="M12 8h.01"/></svg>
              <svg v-else-if="item.value === 'global'" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><circle cx="12" cy="12" r="10"/><path d="M2 12h20"/></svg>
              <svg v-else width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><line x1="5" y1="12" x2="19" y2="12"/><polyline points="12 5 19 12 12 19"/></svg>
              {{ item.label }}
            </strong>
            <small>{{ item.hint }}</small>
          </button>
        </div>
      </section>

      <!-- 核心并排网格：当前线路卡片 + 实时吞吐动效波形图 -->
      <div class="home-dashboard-grid">
        <!-- 当前线路卡片 -->
        <div class="dash-card">
          <div class="dash-card-head">
            <span class="dash-card-tag">
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg>
              当前主用线路
            </span>
            <div class="node-mode-toggle">
              <span class="node-mode-text">{{ state.selection.mode === "auto" ? "自动选路" : "手动指定" }}</span>
              <button
                class="switch"
                role="switch"
                aria-label="自动选择最快节点"
                :aria-checked="state.selection.mode === 'auto'"
                :class="{ checked: state.selection.mode === 'auto' }"
                :disabled="state.busy"
                @click="toggleAutoSelection()"
              >
                <span></span>
              </button>
            </div>
          </div>

          <div class="node-detail-body">
            <div class="node-main-info">
              <span class="node-flag">{{ getNodeFlag(selectedNodeLabel) }}</span>
              <div class="node-titles">
                <strong class="node-name" :title="selectedNodeLabel">{{ shortNodeLabel }}</strong>
                <div class="node-meta-pills">
                  <span v-if="currentNode?.protocol" class="badge-mini protocol">{{ currentNode.protocol }}</span>
                  <span v-if="selectedNodeLatency != null" class="badge-mini ping">
                    {{ formatLatency(selectedNodeLatency) }}
                  </span>
                  <span class="badge-mini nodes-count">{{ aliveNodeCount }} 台备用</span>
                </div>
              </div>
            </div>
          </div>

          <div class="node-card-footer">
            <div class="node-footer-meta">
              <span>出境 IP：</span>
              <code>{{ exitIp?.ip || (connected ? "获取中…" : "未连接") }}</code>
              <span v-if="exitGeo" class="node-footer-geo" :title="exitGeoHint">{{ exitGeo }}</span>
            </div>
            <button class="secondary-button switch-btn" :disabled="state.busy" @click="emit('open-drawer')">
              更换节点 →
            </button>
          </div>
        </div>

        <!-- 实时网络吞吐与波形图 -->
        <div class="dash-card">
          <div class="dash-card-head">
            <span class="dash-card-tag">
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><polyline points="22 12 18 12 15 21 9 3 6 12 2 12"/></svg>
              实时网络吞吐
            </span>
            <span class="dash-card-sub" title="本次连接累计已用流量">
              本次累计: ↓ {{ active ? formatBytes(state.trafficTotals.down_bytes) : "0 B" }} · ↑ {{ active ? formatBytes(state.trafficTotals.up_bytes) : "0 B" }}
            </span>
          </div>

          <div class="traffic-content">
            <div class="traffic-numbers">
              <div class="traffic-stat">
                <span class="traffic-stat-label">↓ 下载速率</span>
                <strong class="traffic-stat-val down">
                  {{ connected ? fmtRate(state.traffic.down_bps) : "0" }}<small>/s</small>
                </strong>
              </div>
              <div class="traffic-stat">
                <span class="traffic-stat-label">↑ 上传速率</span>
                <strong class="traffic-stat-val up">
                  {{ connected ? fmtRate(state.traffic.up_bps) : "0" }}<small>/s</small>
                </strong>
              </div>
            </div>

            <!-- 动态 SVG Sparkline 吞吐波形 -->
            <div class="sparkline-container" aria-hidden="true">
              <svg viewBox="0 0 320 44" preserveAspectRatio="none">
                <defs>
                  <linearGradient id="downGradient" x1="0" y1="0" x2="0" y2="1">
                    <stop offset="0%" stop-color="#38bdf8" stop-opacity="0.35" />
                    <stop offset="100%" stop-color="#38bdf8" stop-opacity="0.0" />
                  </linearGradient>
                </defs>
                <path :d="sparklinePoints.fillD" fill="url(#downGradient)" />
                <path :d="sparklinePoints.lineD" fill="none" stroke="#38bdf8" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" />
              </svg>
            </div>
          </div>
        </div>
      </div>

      <!-- 4 宫格模块化服务状态卡片 -->
      <div class="home-services-grid">
        <button
          type="button"
          class="service-card"
          :class="{ 'active-border': state.sysProxyOwned }"
          :disabled="state.busy"
          :title="state.sysProxyOwned ? '点击关闭系统代理' : '点击接管系统代理'"
          @click="toggleSysProxy()"
        >
          <div class="service-icon" :class="{ blue: state.sysProxyOwned }">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <circle cx="12" cy="12" r="10"/><path d="M2 12h20"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/>
            </svg>
          </div>
          <div class="service-info">
            <div class="service-title-row">
              <strong>系统代理</strong>
              <span class="service-dot" :class="state.sysProxyOwned ? 'online' : 'offline'"></span>
            </div>
            <span class="service-desc">{{ state.sysProxyOwned ? `已接管 :${state.port} 端口` : "未接管系统代理" }}</span>
          </div>
        </button>

        <button
          type="button"
          class="service-card"
          :class="{ 'active-border': tunBadge.online }"
          :disabled="state.busy || state.tunBusy"
          :title="state.preferences?.tun_enabled ? '点击关闭虚拟网卡' : '点击开启虚拟网卡（首次需管理员授权）'"
          @click="toggleTun()"
        >
          <div class="service-icon" :class="{ green: tunBadge.online }">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <rect x="2" y="6" width="20" height="12" rx="2"/><circle cx="12" cy="12" r="1.5"/><circle cx="17" cy="12" r="1.5"/><circle cx="7" cy="12" r="1.5"/>
            </svg>
          </div>
          <div class="service-info">
            <div class="service-title-row">
              <strong>虚拟网卡 TUN</strong>
              <span class="service-dot" :class="tunBadge.online ? 'online' : 'offline'"></span>
            </div>
            <span class="service-desc">{{ tunBadge.online ? tunBadge.text : "未开启 (点击授权开启)" }}</span>
          </div>
        </button>

        <div class="service-card static">
          <div class="service-icon" :class="{ green: !!state.status?.kernel }">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/>
            </svg>
          </div>
          <div class="service-info">
            <div class="service-title-row">
              <strong>代理核心</strong>
              <span class="service-dot" :class="state.status?.kernel ? 'online' : 'offline'"></span>
            </div>
            <span class="service-desc">{{ state.status?.kernel ? `${state.status.kernel} 正常` : "未运行" }}</span>
          </div>
        </div>

        <div
          class="service-card"
          :class="{ warn: connected && healthAlarm }"
          role="button"
          tabindex="0"
          title="点击前往诊断日志"
          @click="emit('goto', 'diagnostics')"
          @keydown.enter="emit('goto', 'diagnostics')"
        >
          <div class="service-icon" :class="{ green: healthLayers.process.ok && !healthAlarm }">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/><polyline points="22 4 12 14.01 9 11.01"/>
            </svg>
          </div>
          <div class="service-info">
            <div class="service-title-row">
              <strong>链路健康</strong>
              <span class="service-dot" :class="healthLayers.process.ok ? 'online' : 'offline'"></span>
            </div>
            <span class="service-desc">
              {{
                healthLayers.process.ok && healthLayers.entry.ok && healthLayers.request.ok
                  ? "三级检测全部畅通"
                  : `进程${healthLayers.process.ok ? "✓" : "✗"} · 入口${healthLayers.entry.ok ? "✓" : "✗"} · 探测${healthLayers.request.ok ? "✓" : "✗"}`
              }}
            </span>
          </div>
        </div>
      </div>
    </template>
  </section>
</template>
