<script lang="ts">
/**
 * 模块级标记：记录已经响应过的「一键测速」请求序号。
 * 放在模块作用域而不是 setup 内部，避免离开节点页再回来时重复触发一整轮测速。
 */
let handledAutoTestRequest = 0;
</script>

<script setup lang="ts">
// 节点页：线路管理（搜索/筛选/排序/测速/删除/选择）+ 导入。与抽屉的分工：这里是管理，不是快速切换。
import { computed, ref, watch } from "vue";
import { open } from "@tauri-apps/plugin-dialog";
import { api, type NodeDto } from "../api";
import {
  aliveNodeCount,
  errorText,
  formatLatency,
  loadNodeSelection,
  loadNodes,
  nodeStatus,
  refreshStatus,
  saveNodeSelection,
  showNotice,
  state,
  usableNodeCount,
} from "../store";
import { confirmDialog } from "../ui/confirm";

/** 外壳传入的测速请求序号：首页「一键测速」切页后自增，用于触发一轮自动测速。 */
const props = defineProps<{ autoTest?: number }>();
type NodeSort = "id" | "name" | "latency" | "protocol" | "server";

const onlyAlive = ref(true);
const search = ref("");
const linkText = ref("");
// 待添加计数：按 scheme 出现次数估（一行多条 / base64 都比按行数准）
const pendingLinkCount = computed(() => {
  if (!linkText.value.trim()) return 0;
  const schemes = linkText.value.match(/[a-z0-9]+:\/\//gi);
  if (schemes && schemes.length > 0) return schemes.length;
  return linkText.value.split("\n").filter(Boolean).length;
});
const nodeBusy = ref(false);
const pendingId = ref<number | null>(null);
const sort = ref<NodeSort>("id");
const sortDescending = ref(false);
const protocolFilter = ref("");
const sourceFilter = ref<number | "all">("all");
const latencyFilter = ref("all");
const cancelRequested = ref(false);
const importOpen = ref(false);
const viewMode = ref<"table" | "cards">("cards");

const PAGE_SIZE = 200;
const visibleLimit = ref(PAGE_SIZE);

watch(
  [search, protocolFilter, sourceFilter, latencyFilter, onlyAlive, sort, sortDescending],
  () => {
    visibleLimit.value = PAGE_SIZE;
  },
);

const columns: { value: NodeSort; label: string }[] = [
  { value: "name", label: "节点" },
  { value: "protocol", label: "协议" },
  { value: "server", label: "服务器" },
  { value: "latency", label: "延迟" },
];

const protocols = computed(() => [...new Set(state.nodes.map((node) => node.protocol))].sort());

const sourceOptions = computed(() =>
  state.subs.filter((sub) => state.nodes.some((node) => node.subscription_id === sub.id)),
);

watch(sourceOptions, (options) => {
  if (
    sourceFilter.value !== "all" &&
    sourceFilter.value !== 0 &&
    !options.some((sub) => sub.id === sourceFilter.value)
  ) {
    sourceFilter.value = "all";
  }
});

const filtersActive = computed(
  () =>
    !!search.value.trim() ||
    !!protocolFilter.value ||
    sourceFilter.value !== "all" ||
    latencyFilter.value !== "all" ||
    !onlyAlive.value,
);

function isInvalidNode(node: NodeDto): boolean {
  return (
    node.availability !== "available" &&
    node.availability !== "unmeasured"
  );
}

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

function getSubName(subId: number | null): string {
  if (subId == null || subId === 0) return "手动导入";
  const sub = state.subs.find((s) => s.id === subId);
  return sub ? sub.name : "订阅线路";
}

const filteredNodes = computed(() => {
  const query = search.value.trim().toLowerCase();
  const hideInvalid = onlyAlive.value && latencyFilter.value !== "failed";
  const result = state.nodes.filter((node) => {
    if (hideInvalid && isInvalidNode(node)) return false;
    if (query && !`${node.name} ${node.protocol} ${node.server}`.toLowerCase().includes(query)) return false;
    if (protocolFilter.value && node.protocol !== protocolFilter.value) return false;
    if (sourceFilter.value !== "all" && (node.subscription_id ?? 0) !== sourceFilter.value) return false;
    if (latencyFilter.value === "measured" && node.latency_ms == null) return false;
    if (latencyFilter.value === "unprobed" && node.probed) return false;
    if (latencyFilter.value === "failed" && !(node.probed && node.latency_ms == null)) return false;
    if (latencyFilter.value === "fast" && (node.latency_ms == null || node.latency_ms >= 120)) return false;
    if (
      latencyFilter.value === "medium" &&
      (node.latency_ms == null || node.latency_ms < 120 || node.latency_ms > 220)
    )
      return false;
    return true;
  });
  return result.sort((a, b) => {
    let order = 0;
    if (sort.value === "latency") {
      if (a.latency_ms == null || b.latency_ms == null) {
        if (a.latency_ms == null && b.latency_ms != null) return 1;
        if (a.latency_ms != null && b.latency_ms == null) return -1;
      }
      order = (a.latency_ms ?? 0) - (b.latency_ms ?? 0);
    } else if (sort.value === "id") order = a.id - b.id;
    else order = a[sort.value].localeCompare(b[sort.value], "zh-CN", { numeric: true });
    return (sortDescending.value ? -order : order) || a.id - b.id;
  });
});

const visibleNodes = computed(() => filteredNodes.value.slice(0, visibleLimit.value));
const invalidCount = computed(() => state.nodes.filter(isInvalidNode).length);

/**
 * 按服务端可用性状态汇总订阅失效、探测失败和配置/凭据问题。
 */
const invalidBreakdown = computed(() => {
  let dead = 0;
  let failed = 0;
  let other = 0;
  for (const node of state.nodes) {
    if (node.availability === "subscription_invalid") dead += 1;
    else if (node.availability === "probe_failed") failed += 1;
    else if (isInvalidNode(node)) other += 1;
  }
  return { dead, failed, other };
});

const aliveToggleLabel = computed(() => {
  const base = onlyAlive.value ? "显示不可用线路" : "隐藏不可用线路";
  return invalidCount.value ? `${base} (${invalidCount.value})` : base;
});

async function toggleAlive() {
  const showInvalid = onlyAlive.value;
  if (showInvalid) await loadNodes();
  onlyAlive.value = !showInvalid;
  visibleLimit.value = PAGE_SIZE;
  if (showInvalid) {
    showNotice(
      invalidCount.value
        ? `已显示 ${invalidCount.value} 条不可用线路`
        : "当前没有不可用线路",
      "info",
    );
  } else {
    showNotice("已隐藏不可用线路", "info");
  }
}

function sortBy(field: NodeSort) {
  if (sort.value === field) sortDescending.value = !sortDescending.value;
  else {
    sort.value = field;
    sortDescending.value = false;
  }
}

function resetFilters() {
  search.value = "";
  protocolFilter.value = "";
  sourceFilter.value = "all";
  latencyFilter.value = "all";
  onlyAlive.value = true;
  sort.value = "id";
  sortDescending.value = false;
}

async function select(node: NodeDto) {
  if (isInvalidNode(node) || nodeBusy.value) return;
  pendingId.value = node.id;
  const ok = await saveNodeSelection("manual", node.id);
  pendingId.value = null;
  if (ok) showNotice(`已换成 ${node.name || `节点 ${node.id}`}`, "success");
}

async function removeNode(node: NodeDto) {
  const label = node.name || `节点 ${node.id}`;
  const inUse = state.selection.mode === "manual" && state.selection.node_id === node.id;
  const ok = await confirmDialog({
    title: "删除线路",
    message:
      (node.subscription_id != null
        ? `删除「${label}」？该线路来自订阅，下次更新订阅后可能会重新出现。`
        : `删除「${label}」？删除后需要重新导入。`) +
      (inUse ? " 当前正在使用该线路，删除后将自动换线或停止代理。" : ""),
    confirmLabel: "删除",
    danger: true,
  });
  if (!ok) return;
  try {
    const message = await api.deleteNode(node.id);
    showNotice(message, message.includes("已停止") ? "info" : "success");
  } catch (error) {
    showNotice(`删除失败：${errorText(error)}`, "error");
  } finally {
    await Promise.all([loadNodes(), loadNodeSelection(), refreshStatus()]);
  }
}

async function importLinks() {
  if (!linkText.value.trim()) return;
  nodeBusy.value = true;
  try {
    const result = await api.importLinks(linkText.value);
    linkText.value = "";
    showNotice(
      `导入完成：新增 ${result.added}，更新 ${result.updated}${result.errors.length ? `，失败 ${result.errors.length}` : ""}`,
      result.errors.length ? "info" : "success",
    );
    importOpen.value = false;
    await loadNodes();
  } catch (error) {
    showNotice(`导入失败：${errorText(error)}`, "error");
  } finally {
    nodeBusy.value = false;
  }
}

/** 从本地 Clash/mihomo YAML 或分享链接文本文件导入。 */
async function importFromFile() {
  let path: string | null = null;
  try {
    path = await open({
      title: "选择 Clash/mihomo YAML 或分享链接文本",
      multiple: false,
      directory: false,
      filters: [{ name: "节点配置", extensions: ["yaml", "yml", "txt"] }],
    });
  } catch (error) {
    showNotice(`打开文件选择器失败：${errorText(error)}`, "error");
    return;
  }
  if (!path) return;
  nodeBusy.value = true;
  try {
    const result = await api.importNodeFile(path);
    showNotice(
      `导入完成：新增 ${result.added}，更新 ${result.updated}${result.errors.length ? `，失败 ${result.errors.length}` : ""}`,
      result.errors.length ? "info" : "success",
    );
    importOpen.value = false;
    await loadNodes();
  } catch (error) {
    showNotice(`导入失败：${errorText(error)}`, "error");
  } finally {
    nodeBusy.value = false;
  }
}

async function testLatencies() {
  nodeBusy.value = true;
  cancelRequested.value = false;
  state.latencyTest = {
    running: true,
    done: 0,
    total: state.nodes.filter((node) => node.alive).length,
  };
  try {
    const result = await api.testLatencies();
    const reachable = result.filter((item) => item.latency_ms != null).length;
    if (cancelRequested.value) {
      showNotice(`已取消测速:已完成 ${result.length} 条`, "info");
    } else {
      const tunNote = state.status?.tun ? "（TUN 开启时数值仅供参考）" : "";
      showNotice(`测速完成:${reachable}/${result.length} 个节点 TCP 可达${tunNote}`, "success");
    }
    await loadNodes();
  } catch (error) {
    showNotice(`测速失败:${errorText(error)}`, "error");
  } finally {
    nodeBusy.value = false;
    state.latencyTest = { running: false, done: 0, total: 0 };
  }
}

async function cancelLatencies() {
  cancelRequested.value = true;
  try {
    await api.cancelLatencyTest();
  } catch (error) {
    showNotice(`取消失败:${errorText(error)}`, "error");
  }
}

/** 响应外壳的自动测速请求；模块级标记保证同一请求只跑一轮。 */
watch(
  () => [props.autoTest ?? 0, state.nodesReady] as const,
  ([request, ready]) => {
    if (!request || !ready || request <= handledAutoTestRequest) return;
    handledAutoTestRequest = request;
    void testLatencies();
  },
  { immediate: true },
);
</script>

<template>
  <section class="page-view">
    <div class="page-heading">
      <div>
        <h1>节点线路</h1>
        <p class="page-subtitle">点击任一节点即可设为主用出口，支持实时测速、卡片/表格视图切换。</p>
      </div>
      <div class="heading-actions">
        <span class="muted">{{ usableNodeCount }} 条可用 / 共 {{ state.nodes.length }} 条</span>
        <button
          class="btn-ghost"
          :class="{ active: importOpen }"
          @click="importOpen = !importOpen"
        >
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
            <line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/>
          </svg>
          {{ importOpen ? "收起导入" : "导入线路" }}
        </button>
        <span v-if="state.latencyTest.running" class="test-progress" role="status">
          测速中 {{ state.latencyTest.done }}/{{ state.latencyTest.total }}
        </span>
        <button
          v-if="state.latencyTest.running"
          class="secondary-button"
          @click="cancelLatencies"
        >
          取消测速
        </button>
        <button
          v-else
          class="primary-button"
          :disabled="nodeBusy || !aliveNodeCount"
          @click="testLatencies"
        >
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
            <polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2"/>
          </svg>
          {{ nodeBusy ? "正在测速..." : "一键测速" }}
        </button>
      </div>
    </div>

    <!-- 可折叠导入卡片：不霸占黄金屏幕区域 -->
    <transition name="fade">
      <section v-if="importOpen" class="import-card card">
        <div class="section-head inline">
          <div>
            <h2>批量导入线路</h2>
            <p>粘贴分享链接（vless://, ss://, trojan://, vmess:// 等，一行一条/多条、序号/引号、整段 base64 均可），或直接导入本地 Clash/mihomo YAML；也可从文件选择。订阅地址请在「订阅」页添加。</p>
          </div>
        </div>
        <textarea v-model="linkText" placeholder="vless://…&#10;trojan://…&#10;ss://…&#10;或粘贴 proxies: 开头的 Clash/mihomo YAML" spellcheck="false"></textarea>
        <div class="form-footer">
          <span class="muted">{{ linkText ? `${pendingLinkCount} 条待添加` : "" }}</span>
          <div class="footer-actions">
            <button class="secondary-button" :disabled="nodeBusy" @click="importFromFile">从文件导入…</button>
            <button class="secondary-button" @click="importOpen = false">取消</button>
            <button class="primary-button" :disabled="nodeBusy || !linkText.trim()" @click="importLinks">
              确认添加
            </button>
          </div>
        </div>
      </section>
    </transition>

    <!-- 现代胶囊工具栏与筛选器 -->
    <section class="card filter-pills-card">
      <div class="filter-top-row">
        <div class="search-box">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
            <circle cx="11" cy="11" r="7"></circle><line x1="21" y1="21" x2="16.5" y2="16.5"></line>
          </svg>
          <input v-model="search" placeholder="搜索名称、国家/地区、协议或服务器地址…" />
        </div>
        <div class="filter-quick-tools">
          <div class="nodes-view-toggle" role="group" aria-label="节点视图">
            <button
              class="icon-button subtle"
              :class="{ active: viewMode === 'cards' }"
              :aria-pressed="viewMode === 'cards'"
              aria-label="卡片视图"
              title="卡片视图"
              @click="viewMode = 'cards'"
            >
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <rect x="3" y="3" width="7" height="7" rx="1"/><rect x="14" y="3" width="7" height="7" rx="1"/><rect x="14" y="14" width="7" height="7" rx="1"/><rect x="3" y="14" width="7" height="7" rx="1"/>
              </svg>
            </button>
            <button
              class="icon-button subtle"
              :class="{ active: viewMode === 'table' }"
              :aria-pressed="viewMode === 'table'"
              aria-label="表格视图"
              title="表格视图"
              @click="viewMode = 'table'"
            >
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <line x1="8" y1="6" x2="21" y2="6"/><line x1="8" y1="12" x2="21" y2="12"/><line x1="8" y1="18" x2="21" y2="18"/><line x1="3" y1="6" x2="3.01" y2="6"/><line x1="3" y1="12" x2="3.01" y2="12"/><line x1="3" y1="18" x2="3.01" y2="18"/>
              </svg>
            </button>
          </div>
          <button class="text-button" @click="loadNodes">↻ 刷新</button>
          <button
            class="text-button"
            :title="invalidCount ? (onlyAlive ? `显示 ${invalidBreakdown.dead ? `${invalidBreakdown.dead} 条已失效、` : ''}${invalidBreakdown.failed ? `${invalidBreakdown.failed} 条测速失败、` : ''}${invalidBreakdown.other} 条其它不可用线路` : '重新隐藏不可用线路') : '当前没有不可用线路'"
            @click="toggleAlive"
          >
            {{ aliveToggleLabel }}
          </button>
          <button class="text-button" :disabled="!filtersActive" @click="resetFilters">重置筛选</button>
        </div>
      </div>

      <div class="filter-pills-group">
        <div class="pills-row">
          <span class="pill-label">协议</span>
          <div class="pills-strip" role="group" aria-label="协议筛选">
            <button class="pill-btn" :class="{ active: !protocolFilter }" @click="protocolFilter = ''">全部</button>
            <button
              v-for="protocol in protocols"
              :key="protocol"
              class="pill-btn"
              :class="{ active: protocolFilter === protocol }"
              @click="protocolFilter = protocol"
            >
              {{ protocol }}
            </button>
          </div>
        </div>

        <div class="pills-row">
          <span class="pill-label">测速</span>
          <div class="pills-strip" role="group" aria-label="测速筛选">
            <button
              v-for="item in [
                { value: 'all', label: '全部' },
                { value: 'fast', label: '极佳 (<120ms)' },
                { value: 'medium', label: '良好 (120–220ms)' },
                { value: 'measured', label: '已测速' },
                { value: 'unprobed', label: '未测速' },
                { value: 'failed', label: '测速失败' },
              ]"
              :key="item.value"
              class="pill-btn"
              :class="{ active: latencyFilter === item.value }"
              @click="latencyFilter = item.value"
            >
              {{ item.label }}
            </button>
          </div>
        </div>

        <div v-if="sourceOptions.length > 1" class="pills-row">
          <span class="pill-label">来源</span>
          <div class="pills-strip" role="group" aria-label="来源筛选">
            <button class="pill-btn" :class="{ active: sourceFilter === 'all' }" @click="sourceFilter = 'all'">全部</button>
            <button class="pill-btn" :class="{ active: sourceFilter === 0 }" @click="sourceFilter = 0">手动导入</button>
            <button
              v-for="sub in sourceOptions"
              :key="sub.id"
              class="pill-btn"
              :class="{ active: sourceFilter === sub.id }"
              @click="sourceFilter = sub.id"
            >
              {{ sub.name }}
            </button>
          </div>
        </div>
      </div>
    </section>

    <p v-if="filtersActive" class="muted nodes-filter-count">共 {{ filteredNodes.length }} 条符合条件</p>

    <!-- 卡片视图与原型一样直接铺在页面上，表格视图才收进容器 -->
    <div v-if="viewMode === 'cards'" class="node-cards-grid">
      <article
        v-for="node in visibleNodes"
        :key="node.id"
        class="node-card-item"
        :class="{
          'node-selected': state.selection.mode === 'manual' && state.selection.node_id === node.id,
          'node-pending': pendingId === node.id,
          'node-unavailable': isInvalidNode(node),
        }"
        :tabindex="isInvalidNode(node) ? -1 : 0"
        :aria-disabled="isInvalidNode(node)"
        :aria-label="`选择节点 ${node.name || node.id}`"
        @click="select(node)"
        @keydown.enter.prevent="select(node)"
        @keydown.space.prevent="select(node)"
      >
        <div class="node-card-item-head">
          <span class="node-flag-icon">{{ getNodeFlag(node.name) }}</span>
          <strong class="node-card-name" :title="node.name || '未命名节点'">
            {{ node.name || "未命名节点" }}
          </strong>
          <button
            class="icon-button subtle node-card-del"
            title="删除线路"
            :aria-label="`删除线路 ${node.name || node.id}`"
            @click.stop="removeNode(node)"
          >
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <line x1="20" y1="4" x2="4" y2="20"/>
              <line x1="4" y1="4" x2="20" y2="20"/>
            </svg>
          </button>
        </div>
        <div class="node-card-item-meta">
          <span class="protocol-badge">{{ node.protocol }}</span>
          <span
            class="ping-badge"
            :class="{
              'ping-fast': node.latency_ms != null && node.latency_ms < 120,
              'ping-medium': node.latency_ms != null && node.latency_ms >= 120 && node.latency_ms <= 220,
              'ping-slow': node.latency_ms != null && node.latency_ms > 220,
              'ping-unreachable': node.probed && node.latency_ms == null,
            }"
          >
            {{ node.availability !== "available" && node.availability !== "unmeasured" ? nodeStatus(node).label : node.probed && node.latency_ms == null ? "超时 (Timeout)" : formatLatency(node.latency_ms) }}
          </span>
        </div>
        <div class="node-card-item-server mono" :title="`${node.server}:${node.port} · ${getSubName(node.subscription_id)}`">
          {{ node.server }}:{{ node.port }} · {{ getSubName(node.subscription_id) }}
        </div>
      </article>
      <div v-if="!filteredNodes.length" class="empty-state node-cards-empty">
        <span>◌</span>
        <strong>{{ filtersActive ? "没有符合的线路" : "还没有线路" }}</strong>
        <small>{{ filtersActive ? "放宽筛选条件，或点击「重置筛选」" : "点击右上角「导入线路」或前往「订阅」页" }}</small>
      </div>
      <button
        v-if="filteredNodes.length > visibleNodes.length"
        class="secondary-button nodes-more"
        @click="visibleLimit += PAGE_SIZE"
      >
        显示更多（剩余 {{ filteredNodes.length - visibleNodes.length }} 条）
      </button>
    </div>

    <section v-else class="table-card card node-table-card">
      <div class="table-scroll">
          <table class="data-table">
          <thead>
            <tr>
              <th
                v-for="column in columns"
                :key="column.value"
                :aria-sort="sort === column.value ? (sortDescending ? 'descending' : 'ascending') : 'none'"
              >
                <button class="table-sort-button" @click="sortBy(column.value)">
                  {{ column.label }}
                  <span>{{ sort === column.value ? (sortDescending ? "↓" : "↑") : "↕" }}</span>
                </button>
              </th>
              <th>状态</th>
              <th class="node-actions-head"><span class="sr-only">操作</span></th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="node in visibleNodes"
              :key="node.id"
              class="node-choice"
              :class="{
                'node-selected': state.selection.mode === 'manual' && state.selection.node_id === node.id,
                'node-pending': pendingId === node.id,
              }"
              :tabindex="isInvalidNode(node) ? -1 : 0"
              :aria-disabled="isInvalidNode(node)"
              :aria-label="`选择节点 ${node.name || node.id}`"
              @click="select(node)"
              @keydown.enter.prevent="select(node)"
              @keydown.space.prevent="select(node)"
            >
              <td>
                <div class="node-cell-lead">
                  <span class="node-flag-icon">{{ getNodeFlag(node.name) }}</span>
                  <div class="node-name-group">
                    <strong :title="node.name || '未命名节点'">
                      <span
                        v-if="state.selection.mode === 'manual' && state.selection.node_id === node.id"
                        class="tag accent"
                      >
                        ✓ 已选
                      </span>
                      {{ node.name || "未命名节点" }}
                    </strong>
                    <small class="node-source-sub">{{ getSubName(node.subscription_id) }} · #{{ node.id }}</small>
                  </div>
                </div>
              </td>
              <td><span class="protocol-badge">{{ node.protocol }}</span></td>
              <td class="mono" :title="`${node.server}:${node.port}`">{{ node.server }}:{{ node.port }}</td>
              <td>
                <span
                  class="ping-badge"
                  :class="{
                    'ping-fast': node.latency_ms != null && node.latency_ms < 120,
                    'ping-medium': node.latency_ms != null && node.latency_ms >= 120 && node.latency_ms <= 220,
                    'ping-slow': node.latency_ms != null && node.latency_ms > 220,
                    'ping-unreachable': node.probed && node.latency_ms == null,
                  }"
                >
                  {{ node.availability !== "available" && node.availability !== "unmeasured" ? nodeStatus(node).label : formatLatency(node.latency_ms) }}
                </span>
              </td>
              <td>
                <span class="status-label" :class="nodeStatus(node).cls">
                  <i></i>{{ nodeStatus(node).label }}
                </span>
              </td>
              <td class="node-actions">
                <button
                  class="icon-button subtle"
                  title="删除线路"
                  :aria-label="`删除线路 ${node.name || node.id}`"
                  @click.stop="removeNode(node)"
                >
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                    <line x1="20" y1="4" x2="4" y2="20"/>
                    <line x1="4" y1="4" x2="20" y2="20"/>
                  </svg>
                </button>
              </td>
            </tr>
            <tr v-if="!filteredNodes.length">
              <td colspan="6" class="empty-state">
                <span>◌</span>
                <strong>{{ filtersActive ? "没有符合的线路" : "还没有线路" }}</strong>
                <small>{{ filtersActive ? "放宽筛选条件，或点击「重置筛选」" : "点击右上角「导入线路」或前往「订阅」页" }}</small>
              </td>
            </tr>
          </tbody>
          </table>

        <!-- 超过 PAGE_SIZE 条时必须能继续翻：否则第 201 条起的线路在节点页
             既看不到也选不到（抽屉里有这个按钮，列表页原先漏了）。 -->
        <button
          v-if="filteredNodes.length > visibleNodes.length"
          class="secondary-button nodes-more"
          @click="visibleLimit += PAGE_SIZE"
        >
          显示更多（剩余 {{ filteredNodes.length - visibleNodes.length }} 条）
        </button>
      </div>
    </section>
  </section>
</template>
