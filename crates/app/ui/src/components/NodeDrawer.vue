<script setup lang="ts">
// 换节点抽屉：任意页面可开，点行即切换，不跳页不滚动。
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import type { NodeDto } from "../api";
import { formatLatency, nodeStatus, state } from "../store";
import { trapTab } from "../ui/focus-trap";

const props = defineProps<{
  open: boolean;
  nodes: NodeDto[];
  mode: "auto" | "manual";
  selectedId: number | null;
  pendingId: number | null;
  error: string;
  busy: boolean;
}>();

const emit = defineEmits<{
  (e: "close"): void;
  (e: "select", node: NodeDto): void;
  (e: "toggle-auto"): void;
}>();

const search = ref("");
const PAGE_SIZE = 200;
const visibleLimit = ref(PAGE_SIZE);
const searchInput = ref<HTMLInputElement | null>(null);
const drawerRoot = ref<HTMLElement | null>(null);
let lastFocused: HTMLElement | null = null;

function onKeydown(event: KeyboardEvent) {
  if (!props.open) return;
  if (trapTab(drawerRoot.value, event)) return;
  if (event.key === "Escape") {
    event.preventDefault();
    emit("close");
  }
}

onMounted(() => document.addEventListener("keydown", onKeydown));
onBeforeUnmount(() => document.removeEventListener("keydown", onKeydown));

watch(
  () => props.open,
  async (open) => {
    if (open) {
      lastFocused = document.activeElement as HTMLElement | null;
      visibleLimit.value = PAGE_SIZE;
      await nextTick();
      searchInput.value?.focus();
    } else {
      search.value = "";
      lastFocused?.focus?.();
      lastFocused = null;
    }
  },
);

const filtered = computed(() => {
  const query = search.value.trim().toLowerCase();
  const list = query
    ? props.nodes.filter((node) =>
        `${node.name} ${node.protocol} ${node.server}`.toLowerCase().includes(query),
      )
    : props.nodes;
  return [...list].sort((a, b) => {
    if (a.alive !== b.alive) return a.alive ? -1 : 1;
    // 测速期间数字一直在变，按延迟排会让行不停跳动（容易点错），先按名字稳住。
    if (!state.latencyTest.running) {
      const la = a.latency_ms ?? Number.MAX_SAFE_INTEGER;
      const lb = b.latency_ms ?? Number.MAX_SAFE_INTEGER;
      if (la !== lb) return la - lb;
    }
    return a.name.localeCompare(b.name, "zh-CN");
  });
});

const visibleNodes = computed(() => filtered.value.slice(0, visibleLimit.value));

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

function pick(node: NodeDto) {
  if (props.busy || (node.availability !== "available" && node.availability !== "unmeasured")) return;
  emit("select", node);
}
</script>

<template>
  <transition name="drawer">
    <div v-if="open" class="drawer-layer">
      <div class="drawer-scrim" @click="emit('close')"></div>
      <aside
        ref="drawerRoot"
        class="drawer"
        role="dialog"
        aria-modal="true"
        aria-label="更换线路"
        tabindex="-1"
      >
        <header class="drawer-head">
          <h2>快速更换线路 ({{ nodes.filter((n) => n.alive).length || nodes.length }})</h2>
          <button
            class="switch"
            role="switch"
            aria-label="自动选择最快线路"
            :aria-checked="mode === 'auto'"
            :class="{ checked: mode === 'auto' }"
            :disabled="busy"
            title="自动选择最快线路"
            @click="emit('toggle-auto')"
          >
            <span></span>
          </button>
          <span class="drawer-mode">{{ mode === "auto" ? "自动" : "手动" }}</span>
          <button class="icon-button subtle" title="关闭" aria-label="关闭换线路面板" @click="emit('close')">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <line x1="20" y1="4" x2="4" y2="20"/>
              <line x1="4" y1="4" x2="20" y2="20"/>
            </svg>
          </button>
        </header>
        <div class="drawer-body">
          <div class="search-box">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="7"></circle><line x1="21" y1="21" x2="16.5" y2="16.5"></line></svg>
            <input ref="searchInput" v-model="search" placeholder="搜索线路、国家、协议…" aria-label="搜索线路" />
          </div>
          <p v-if="error" class="diagnostic-error" role="alert">{{ error }}</p>
          <ul class="drawer-list">
            <li
              v-for="node in visibleNodes"
              :key="node.id"
              class="drawer-node"
              :class="{
                selected: mode === 'manual' && selectedId === node.id,
                pending: pendingId === node.id,
              }"
              role="button"
              :tabindex="(node.availability === 'available' || node.availability === 'unmeasured') && !busy ? 0 : -1"
              :aria-selected="mode === 'manual' && selectedId === node.id"
              :aria-disabled="(node.availability !== 'available' && node.availability !== 'unmeasured') || busy"
              @click="pick(node)"
              @keydown.enter.prevent="pick(node)"
              @keydown.space.prevent="pick(node)"
            >
              <span class="drawer-node-flag">{{ getNodeFlag(node.name) }}</span>
              <div class="drawer-node-copy">
                <b>{{ node.name || `节点 ${node.id}` }}</b>
                <small class="mono">{{ node.protocol }} · {{ node.server }}:{{ node.port }}</small>
              </div>
              <span v-if="pendingId === node.id" class="drawer-state pending-text">切换中…</span>
              <span
                v-else
                class="ping-badge drawer-ping"
                :class="{
                  'ping-fast': node.latency_ms != null && node.latency_ms < 120,
                  'ping-medium': node.latency_ms != null && node.latency_ms >= 120 && node.latency_ms <= 220,
                  'ping-slow': node.latency_ms != null && node.latency_ms > 220,
                  'ping-unreachable': (node.probed && node.latency_ms == null) || !node.alive,
                }"
              >
                {{ node.availability !== "available" && node.availability !== "unmeasured" ? nodeStatus(node).label : node.probed && node.latency_ms == null ? "超时" : formatLatency(node.latency_ms) }}
              </span>
            </li>
          </ul>
          <button
            v-if="filtered.length > visibleNodes.length"
            class="secondary-button drawer-more"
            @click="visibleLimit += PAGE_SIZE"
          >
            显示更多（剩余 {{ filtered.length - visibleNodes.length }} 条）
          </button>
          <p v-if="!filtered.length" class="drawer-empty">没有匹配的线路</p>
        </div>
      </aside>
    </div>
  </transition>
</template>
