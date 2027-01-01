<script setup lang="ts">
// 应用外壳：导航、轮询、通知、换节点抽屉。页面内容都在 views/ 里，按需挂载。
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { listen } from "@tauri-apps/api/event";
import { api, type NodeDto } from "./api";
import ConfirmDialog from "./components/ConfirmDialog.vue";
import IssueBanner from "./components/IssueBanner.vue";
import NodeDrawer from "./components/NodeDrawer.vue";
import Diagnostics from "./views/Diagnostics.vue";
import Home from "./views/Home.vue";
import Nodes from "./views/Nodes.vue";
import Settings from "./views/Settings.vue";
import Subs from "./views/Subs.vue";
import {
  aliveNodeCount,
  applyLatencyResult,
  applyTheme,
  currentTheme,
  cycleTheme,
  errorText,
  loadKernels,
  loadNodeSelection,
  loadNodes,
  loadPreferences,
  loadSubs,
  notice,
  probeEntry,
  refreshIssues,
  refreshStatus,
  saveNodeSelection,
  showNotice,
  state,
  statusLabel,
  toggleAutoSelection,
} from "./store";

type Tab = "home" | "nodes" | "subs" | "diagnostics" | "settings";

const activeTab = ref<Tab>("home");
const navItems: { id: Tab; label: string }[] = [
  { id: "home", label: "概览首页" },
  { id: "nodes", label: "节点线路" },
  { id: "subs", label: "订阅管理" },
  { id: "diagnostics", label: "网络诊断" },
  { id: "settings", label: "偏好设置" },
];
const activeLabel = computed(
  () => navItems.find((item) => item.id === activeTab.value)?.label ?? "",
);
/** 首页「一键测速」请求序号：递增即触发节点页自动测速一次。 */
const speedTestRequest = ref(0);

const drawerOpen = ref(false);
const drawerPendingId = ref<number | null>(null);
const drawerError = ref("");
const bannerDismissed = ref(false);

let pollTimer: number | undefined;
let pollTick = 0;
let unlistenKernels: (() => void) | undefined;
let unlistenTray: (() => void) | undefined;
let unlistenLatency: (() => void) | undefined;
let unlistenTun: (() => void) | undefined;
let unlistenLatencyResult: (() => void) | undefined;
let unlistenGaveUp: (() => void) | undefined;
let unlistenNetwork: (() => void) | undefined;

function getNodeFlag(name: string | null | undefined): string {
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

function go(tab: Tab) {
  activeTab.value = tab;
}

/** 首页「一键测速」：切到节点页并让节点页立即跑一轮测速。 */
function startSpeedTest() {
  speedTestRequest.value += 1;
  go("nodes");
}

async function ensureTab(tab: Tab) {
  // 每次进入都重新拉取：订阅会被定时任务刷新、节点会被导入/测速改写，
  // 一次性缓存（mountedTabs）会让重进的页面停留在旧数据。
  // 列表读取都是轻量单查询 IPC，切换成本可忽略。
  if (tab === "nodes") await loadNodes();
  if (tab === "subs") await loadSubs();
  if (tab === "settings") await loadPreferences();
}

watch(activeTab, (tab) => { void ensureTab(tab); });

watch(
  () => state.issues.some((item) => item.id === "sysproxy_takeover"),
  (hijacked, wasHijacked) => {
    if (hijacked && !wasHijacked) bannerDismissed.value = false;
    if (!state.issues.length) bannerDismissed.value = false;
  },
);

async function bootstrap() {
  try {
    const data = await api.bootstrap();
    state.status = data.status;
    state.health = data.status.health;
    state.routingMode = data.status.routing_mode;
    state.port = data.status.port;
    state.portReady = true;
    state.kernels = data.kernels;
    state.summary = data.summary;
    state.issues = data.issues;
    state.autostart = data.autostart;
    state.appVersion = data.version;
    state.appBuildTs = data.build_ts;
    state.appBuildRev = data.build_rev;
    state.sysProxyOwned =
      data.system_proxy.enable &&
      data.system_proxy.host === "127.0.0.1" &&
      data.system_proxy.port === state.port;
  } catch (error) {
    showNotice(`初始化失败：${errorText(error)}`, "error");
  }
  await Promise.all([loadKernels(), loadNodes(), loadNodeSelection(), loadSubs(), loadPreferences()]);
}

async function openDrawer() {
  drawerError.value = "";
  drawerOpen.value = true;
  if (!state.nodesReady) await loadNodes();
}

async function pickNode(node: NodeDto) {
  drawerPendingId.value = node.id;
  drawerError.value = "";
  const ok = await saveNodeSelection("manual", node.id);
  drawerPendingId.value = null;
  if (ok) {
    showNotice(`已换成 ${node.name || `节点 ${node.id}`}`, "success");
    drawerOpen.value = false;
    return;
  }
  drawerError.value = "切换失败，原线路保持不变";
}

async function toggleAuto() {
  const toAuto = state.selection.mode !== "auto";
  // 与首页共用同一套回退逻辑：自动 → 手动时优先当前节点，
  // 没有可回落节点则提示用户先点选，而不是提交一个非法的 manual/null。
  const ok = await toggleAutoSelection();
  if (!ok) {
    drawerError.value = toAuto
      ? "切换失败，原线路保持不变"
      : "没有可回落的线路，请先在列表中点选一条";
    return;
  }
  if (toAuto) showNotice("已切换到自动选择最快线路", "success");
}

async function fixIssues() {
  const fixable = state.issues.filter((item) => item.fix_label);
  if (!fixable.length) return;
  state.repairing = true;
  try {
    const results = await api.repairIssues(fixable.map((item) => item.id));
    await refreshIssues();
    bannerDismissed.value = false;
    showNotice(results.join("；"), state.issues.length ? "info" : "success");
  } catch (error) {
    showNotice(`修复失败：${errorText(error)}`, "error");
  } finally {
    state.repairing = false;
  }
}

// 窗口重新可见/获得焦点时立刻拉一次状态：隐藏期间 WebView 定时器会被系统节流，
// 从托盘恢复窗口时如果不主动刷新，界面会停留在旧状态（看起来像"操作没生效"）。
function refreshOnFocus() {
  if (document.hidden) return;
  void refreshStatus();
}

onMounted(async () => {
  pollTimer = window.setInterval(() => {
    // 窗口隐藏（托盘态）时停掉轮询：后台每 2 秒打一轮后端没有意义，
    // 只是白白占用 CPU 与 IPC。恢复可见时 refreshOnFocus 会立刻补一次。
    // 聚合快照已含流量：这里只剩一次 IPC + 10s 一次的探活。
    if (document.hidden) return;
    void refreshStatus();
    // 入口层探活不必每秒做：每 10 秒一次，状态变化时另有点击触发。
    if (++pollTick % 5 === 0) void probeEntry();
  }, 2000);
  window.addEventListener("focus", refreshOnFocus);
  document.addEventListener("visibilitychange", refreshOnFocus);
  // 先注册事件监听，再等 bootstrap：bootstrap 里任一 IPC 挂起时，
  // 托盘与内核事件仍然能送达，而不是永久丢失。
  try {
    unlistenKernels = await listen<string[]>("kernels-ready", () => { void loadKernels(); });
    unlistenTray = await listen<{ message: string; level: "success" | "error" | "info" }>("tray-notice", (event) => {
      showNotice(event.payload.message, event.payload.level);
      void refreshStatus();
    });
    unlistenLatency = await listen<{ done: number; total: number }>("latency-progress", (event) => {
      state.latencyTest.done = event.payload.done;
      state.latencyTest.total = event.payload.total;
    });
    // 单台测完就回填，长列表不必等整轮结束才看到数字。
    unlistenLatencyResult = await listen<{ node_id: number; latency_ms: number | null }>(
      "latency-result",
      (event) => applyLatencyResult(event.payload.node_id, event.payload.latency_ms),
    );
    // 授权通过就先把开关状态同步过来：内核热切换还要一两秒，徽标不必等它。
    unlistenTun = await listen<{ enabled: boolean }>("tun-changed", (event) => {
      if (!state.preferences) return;
      state.preferences = { ...state.preferences, tun_enabled: event.payload.enabled };
    });
    // 内核放弃自动重启（S-02）：立刻提示并给一个直达诊断页的动作，
    // 而不是让用户等一个永远不会恢复的「连接异常」。
    unlistenGaveUp = await listen<{ count: number; last_exit_code: number | null }>(
      "kernel-gave-up",
      (event) => {
        showNotice(
          `内核连续 ${event.payload.count} 次异常退出，已停止自动重启`,
          "error",
          { label: "查看诊断", run: () => go("diagnostics") },
          "KERNEL_CRASH_LOOP",
        );
        void refreshStatus();
      },
    );
    // 网络切换/系统唤醒：后端已立刻复检线路，这里同步刷新状态与入口探活。
    unlistenNetwork = await listen<{ reason: string }>("network-changed", () => {
      void refreshStatus();
      void probeEntry();
    });
  } catch (error) {
    showNotice(`事件监听注册失败：${errorText(error)}`, "error");
  }
  applyTheme(currentTheme.value);
  await bootstrap();
  await ensureTab("home");
});

onUnmounted(() => {
  window.removeEventListener("focus", refreshOnFocus);
  document.removeEventListener("visibilitychange", refreshOnFocus);
  unlistenKernels?.();
  unlistenTray?.();
  unlistenLatency?.();
  unlistenTun?.();
  unlistenLatencyResult?.();
  unlistenGaveUp?.();
  unlistenNetwork?.();
  if (pollTimer) window.clearInterval(pollTimer);
});
</script>

<template>
  <div class="app-shell">
    <aside class="sidebar">
      <div class="brand-row">
        <div class="brand-mark">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
            <path d="M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5M2 12l10 5 10-5"/>
          </svg>
        </div>
        <div>
          <div class="brand-name">Vane</div>
          <div class="brand-caption">安全 · 快速 · 高效</div>
        </div>
      </div>

      <nav class="nav-list" aria-label="主导航">
        <button
          v-for="item in navItems"
          :key="item.id"
          class="nav-item"
          :class="{ active: activeTab === item.id }"
          :aria-current="activeTab === item.id ? 'page' : undefined"
          @click="go(item.id)"
        >
          <span class="nav-icon">
            <svg v-if="item.id === 'home'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/></svg>
            <svg v-else-if="item.id === 'nodes'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><path d="M2 12h20"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg>
            <svg v-else-if="item.id === 'subs'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 0 0-9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/><path d="M3 12a9 9 0 0 0 9 9 9.75 9.75 0 0 0 6.74-2.74L21 16"/><path d="M16 16h5v5"/></svg>
            <svg v-else-if="item.id === 'diagnostics'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>
            <svg v-else viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>
          </span>
          <span class="nav-copy"><strong>{{ item.label }}</strong></span>
          <span v-if="item.id === 'nodes' && aliveNodeCount" class="nav-count">{{ aliveNodeCount }}</span>
          <span v-else-if="item.id === 'subs' && state.subs.length" class="nav-count">{{ state.subs.length }}</span>
        </button>
      </nav>

      <div class="sidebar-spacer"></div>
      <div class="sidebar-status">
        <div class="status-line">
          <span class="status-dot" :class="state.status?.running ? 'online' : 'offline'"></span>
          <strong>{{ statusLabel }}</strong>
        </div>
        <div class="sidebar-meta">
          {{ state.status?.active && state.status.node_name ? `${getNodeFlag(state.status.node_name)} ${state.status.node_name}` : state.status?.active ? "自动选择最快线路" : "等待连接" }}
        </div>
      </div>
      <div class="sidebar-footer">
        <span>Vane {{ state.appVersion || "—" }}</span>
        <span class="footer-dot">•</span>
        <span>{{ state.appBuildRev || "unknown" }}</span>
        <span v-if="state.appBuildStale" class="footer-stale" title="磁盘上的 exe 已更新，退出托盘后重新打开才生效">● 重启生效</span>
      </div>
    </aside>

    <main class="main-area">
      <header class="topbar">
        <div class="topbar-title">
          <span class="topbar-brand">Vane</span>
          <span class="topbar-sep">/</span>
          <strong>{{ activeLabel }}</strong>
        </div>
        <div class="top-actions">
          <span v-if="state.statusError" class="sync-label">暂时读不到状态</span>
          <span
            v-else
            class="quick-status-chip"
            :class="state.status?.running ? 'online' : 'offline'"
            :title="state.status?.running ? '代理已连接' : '代理未连接'"
          >
            <i class="quick-status-dot"></i>
            {{ statusLabel }}
          </span>
          <span class="topbar-version">v{{ state.appVersion || "0.8.1" }}</span>
          <button
            class="icon-button theme-toggle-btn"
            :title="`当前主题：${currentTheme === 'dark' ? '深色模式' : currentTheme === 'light' ? '浅色模式' : '跟随系统'} (点击切换)`"
            :aria-label="`切换主题，当前为${currentTheme}`"
            @click="cycleTheme()"
          >
            <!-- 深色月亮 -->
            <svg v-if="currentTheme === 'dark'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/>
            </svg>
            <!-- 浅色太阳 -->
            <svg v-else-if="currentTheme === 'light'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <circle cx="12" cy="12" r="5"/><line x1="12" y1="1" x2="12" y2="3"/><line x1="12" y1="21" x2="12" y2="23"/><line x1="4.22" y1="4.22" x2="5.64" y2="5.64"/><line x1="18.36" y1="18.36" x2="19.78" y2="19.78"/><line x1="1" y1="12" x2="3" y2="12"/><line x1="21" y1="12" x2="23" y2="12"/><line x1="4.22" y1="19.78" x2="5.64" y2="18.36"/><line x1="18.36" y1="5.64" x2="19.78" y2="4.22"/>
            </svg>
            <!-- 跟随系统 -->
            <svg v-else viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <rect x="2" y="3" width="20" height="14" rx="2" ry="2"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/>
            </svg>
          </button>
        </div>
      </header>

      <div class="content-wrap">
        <transition name="fade">
          <IssueBanner
            v-if="!bannerDismissed"
            :items="state.issues"
            :repairing="state.repairing"
            @fix="fixIssues"
            @dismiss="bannerDismissed = true"
          />
        </transition>

        <div :key="activeTab" class="page-panel">
          <Home
            v-if="activeTab === 'home'"
            @open-drawer="openDrawer"
            @goto="go"
            @speed-test="startSpeedTest"
          />
          <Nodes v-else-if="activeTab === 'nodes'" :auto-test="speedTestRequest" />
          <Subs v-else-if="activeTab === 'subs'" @goto="go" />
          <Diagnostics v-else-if="activeTab === 'diagnostics'" />
          <Settings v-else-if="activeTab === 'settings'" />
        </div>
      </div>
    </main>

    <NodeDrawer
      :open="drawerOpen"
      :nodes="state.nodes"
      :mode="state.selection.mode"
      :selected-id="state.selection.node_id"
      :pending-id="drawerPendingId"
      :error="drawerError"
      :busy="state.busy"
      @close="drawerOpen = false"
      @select="pickNode"
      @toggle-auto="toggleAuto"
    />

    <ConfirmDialog />

    <transition name="toast">
      <div
        v-if="notice.current"
        class="toast"
        :class="notice.current.kind"
        :role="notice.current.kind === 'error' ? 'alert' : 'status'"
        :aria-live="notice.current.kind === 'error' ? 'assertive' : 'polite'"
        aria-atomic="true"
      >
        <span>{{ notice.current.kind === "success" ? "✓" : notice.current.kind === "error" ? "!" : "i" }}</span>
        {{ notice.current.message }}
        <button v-if="notice.current.action" class="toast-action" @click="notice.current.action?.run()">
          {{ notice.current.action.label }}
        </button>
      </div>
    </transition>
  </div>
</template>
