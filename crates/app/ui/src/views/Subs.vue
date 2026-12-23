<script setup lang="ts">
// 订阅页：添加/更新/流量/到期。删除走应用内确认框，WebView 里 window.confirm 体验差。
import { computed, nextTick, ref } from "vue";
import { api, type RefreshReport, type SubscriptionDto } from "../api";
import {
  errorText,
  loadNodeSelection,
  loadNodes,
  loadSubs,
  refreshStatus,
  reportError,
  showNotice,
  startProxy,
  state,
} from "../store";
import { confirmDialog } from "../ui/confirm";

const emit = defineEmits<{
  (e: "goto", tab: "home" | "nodes"): void;
}>();

const name = ref("");
const url = ref("");
const userAgent = ref("");
const interval = ref(360);
/** 添加时是否经代理下载（订阅地址被墙时用）。 */
const viaProxy = ref(false);
const busy = ref(false);
const addOpen = ref(false);
/** 正在编辑的订阅 id；null = 新增模式（面板复用同一套表单）。 */
const editingId = ref<number | null>(null);
/** 面板 DOM：编辑时滚到面板，用户不用自己找。 */
const panelRef = ref<HTMLElement | null>(null);
/** 每个订阅的地址是否已显式展示（默认打码，截图/共享时不泄露 token）。 */
const revealed = ref<Record<number, boolean>>({});
/** 每个订阅的「配置」区域是否展开（低频项默认收起，卡片保持紧凑）。 */
const expanded = ref<Record<number, boolean>>({});

/** 被禁用的订阅数：顶部用一句话讲清楚"有几个不再自动更新"。 */
const disabledCount = computed(() => state.subs.filter((sub) => !sub.enabled).length);

/** 隐私打码：只保留协议与域名，路径/查询（含 token）遮蔽。 */
function maskUrl(raw: string): string {
  try {
    const parsed = new URL(raw);
    return `${parsed.origin}/••••••`;
  } catch {
    return raw.length > 12 ? `${raw.slice(0, 12)}••••••` : "••••••";
  }
}

function toggleReveal(id: number) {
  revealed.value = { ...revealed.value, [id]: !revealed.value[id] };
}

/** 展开/收起单张卡片的配置区域。 */
function toggleDetails(id: number) {
  expanded.value = { ...expanded.value, [id]: !expanded.value[id] };
}

/** 复制完整订阅地址（不是打码值）。 */
async function copyUrl(sub: SubscriptionDto) {
  try {
    await navigator.clipboard.writeText(sub.url);
    showNotice("订阅地址已复制", "success");
  } catch {
    const ta = document.createElement("textarea");
    ta.value = sub.url;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch {
      ok = false;
    }
    ta.remove();
    showNotice(ok ? "订阅地址已复制" : "复制失败，请手动选择地址", ok ? "success" : "error");
  }
}

/** 切换下载路线：只影响后续下载，已有节点不动。 */
async function toggleViaProxy(sub: SubscriptionDto) {
  if (busy.value) return;
  const next = !sub.via_proxy;
  busy.value = true;
  try {
    await api.setSubscriptionViaProxy(sub.id, next);
    await loadSubs();
    showNotice(
      next ? "已改为经代理下载，下次更新生效（需要先连接）" : "已改为直连下载",
      "success",
    );
  } catch (error) {
    showNotice(`切换下载路线失败：${errorText(error)}`, "error");
  } finally {
    busy.value = false;
  }
}

/** 是否正处于失败退避期：退避窗口没过，自动更新不会触发。 */
function inBackoff(sub: SubscriptionDto): boolean {
  const next = sub.next_attempt_at;
  return next !== null && next * 1000 > Date.now();
}

/**
 * 刷新结果的一行说明：过期线路会被直接删掉，所以「移除」必须报出来，
 * 否则用户只会看到线路莫名少了几条。
 */
function refreshSummary(result: RefreshReport): string {
  const parts: string[] = [];
  if (result.added) parts.push(`新增 ${result.added} 条`);
  if (result.updated) parts.push(`更新 ${result.updated} 条`);
  if (result.removed) parts.push(`移除 ${result.removed} 条`);
  return parts.length ? parts.join(" · ") : "线路无变化";
}

/** 订阅状态推断：已停用 / 更新失败 / 已过期 / 长期未更新 / 正常。 */
function subStatus(sub: SubscriptionDto): {
  label: string;
  cls: "good" | "warn" | "bad" | "muted";
} {
  if (!sub.enabled) return { label: "已停用", cls: "muted" };
  // 连续失败：进入退避后自动更新已暂停（后端按失败次数逐级拉长重试间隔）。
  if (sub.consecutive_failures > 0) {
    return inBackoff(sub)
      ? { label: "更新失败·已暂停", cls: "bad" }
      : { label: "更新失败", cls: "warn" };
  }
  if (sub.expire_at && sub.expire_at * 1000 < Date.now()) return { label: "已过期", cls: "bad" };
  if (!sub.last_updated_at) return { label: "待更新", cls: "warn" };
  const staleMs = Math.max(sub.update_interval_min, 60) * 60 * 1000 * 2;
  if (Date.now() - sub.last_updated_at * 1000 > staleMs) return { label: "待更新", cls: "warn" };
  return { label: "正常", cls: "good" };
}

/** 失败提示：连续失败次数 + 下次自动更新时间（后端已算好退避窗口）。 */
function failureHint(sub: SubscriptionDto): string | null {
  if (!sub.consecutive_failures) return null;
  if (inBackoff(sub)) {
    return `连续失败 ${sub.consecutive_failures} 次 · 下次自动更新 ${fmtDateTime(sub.next_attempt_at)}`;
  }
  return `连续失败 ${sub.consecutive_failures} 次`;
}

function fmtBytes(n: number): string {
  if (!n) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = n;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index++;
  }
  return `${value.toFixed(1)} ${units[index]}`;
}

function fmtDate(timestamp: number | null): string {
  return timestamp ? new Date(timestamp * 1000).toLocaleDateString("zh-CN") : "—";
}

/**
 * 相对时间：1 分钟内「刚刚」，一小时内「N 分钟前」，一天内「N 小时前」，
 * 超过一天给具体日期与时分（当天/往年都带上时分，方便判断内容是不是很久没更新）。
 */
function fmtRelative(timestamp: number | null): string {
  if (!timestamp) return "—";
  const diffMs = Date.now() - timestamp * 1000;
  // 时钟回拨导致差值为负时，按「刚刚」处理，不显示负数。
  const minutes = Math.floor(diffMs / 60_000);
  if (minutes < 1) return "刚刚";
  if (minutes < 60) return `${minutes} 分钟前`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} 小时前`;
  const date = new Date(timestamp * 1000);
  return date.toLocaleString("zh-CN", {
    year: date.getFullYear() === new Date().getFullYear() ? undefined : "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function fmtDateTime(timestamp: number | null): string {
  if (!timestamp) return "—";
  return new Date(timestamp * 1000).toLocaleString("zh-CN", {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function calcTrafficPct(sub: SubscriptionDto): number {
  if (!sub.total_bytes || sub.total_bytes <= 0) return 0;
  const used = sub.upload_bytes + sub.download_bytes;
  return Math.min(100, Math.max(0, (used / sub.total_bytes) * 100));
}

function trafficLevel(sub: SubscriptionDto): "good" | "warn" | "danger" {
  const pct = calcTrafficPct(sub);
  if (pct >= 90) return "danger";
  if (pct >= 75) return "warn";
  return "good";
}

function nodeCountForSub(subId: number): number {
  return state.nodes.filter((n) => n.subscription_id === subId).length;
}

/** 校验表单里的更新间隔；非法时提示并返回 null。 */
function validatedInterval(): number | null {
  const minutes = Math.trunc(interval.value);
  if (!Number.isFinite(minutes) || minutes < 0 || minutes > 1440) {
    showNotice("更新间隔需在 0–1440 分钟之间（0 表示不自动更新）", "error");
    return null;
  }
  return minutes;
}

/** 关闭面板并清空表单（新增与编辑共用同一套字段）。 */
function resetForm() {
  editingId.value = null;
  name.value = "";
  url.value = "";
  userAgent.value = "";
  interval.value = 360;
  viaProxy.value = false;
  addOpen.value = false;
}

/** 顶部「添加订阅 / 收起」：正在编辑时先退出编辑。 */
function togglePanel() {
  if (editingId.value !== null) {
    resetForm();
    return;
  }
  addOpen.value = !addOpen.value;
}

/** 打开编辑面板：把订阅当前的值填进表单。 */
function openEdit(sub: SubscriptionDto) {
  if (busy.value) return;
  editingId.value = sub.id;
  name.value = sub.name;
  url.value = sub.url;
  userAgent.value = sub.user_agent ?? "";
  interval.value = sub.update_interval_min;
  viaProxy.value = sub.via_proxy;
  addOpen.value = true;
  nextTick(() => panelRef.value?.scrollIntoView({ behavior: "smooth", block: "nearest" }));
}

async function addSub(connect: boolean) {
  if (!url.value.trim() || busy.value) return;
  const minutes = validatedInterval();
  if (minutes === null) return;
  busy.value = true;
  try {
    const text = url.value.trim();
    // 批量形态判定：多行 / 多条 URL / 无 :// 的 base64 块 → 一次加多条
    // （单条时保留名称 / UA 等表单能力）
    const urlCount = (text.match(/https?:\/\//gi) || []).length;
    const isBatch = text.includes("\n") || urlCount > 1 || !text.includes("://");
    if (isBatch) {
      const report = await api.addSubscriptionsFromText(text, minutes, viaProxy.value);
      resetForm();
      addOpen.value = false;
      await Promise.all([loadSubs(), loadNodes()]);
      const failNote = report.failed.length ? `，${report.failed.length} 条失败` : "";
      showNotice(
        `识别 ${report.total} 个订阅地址，导入 ${report.added} 条，拉到线路 ${report.refreshed} 条${failNote}`,
        report.failed.length ? "info" : "success",
      );
      if (connect && report.refreshed > 0) {
        const ok = await startProxy();
        showNotice(ok ? "线路已就绪，已连接" : state.connectError || "没能连上", ok ? "success" : "error");
        if (ok) emit("goto", "home");
      }
      return;
    }
    const id = await api.addSubscription(
      name.value.trim(),
      url.value.trim(),
      userAgent.value.trim() || null,
      minutes,
      viaProxy.value,
    );
    name.value = "";
    url.value = "";
    userAgent.value = "";
    addOpen.value = false;
    const result = await api.refreshSubscription(id);
    if (result.note) showNotice(result.note, "info");
    await Promise.all([loadSubs(), loadNodes()]);
    if (!result.added && !result.updated) {
      showNotice("没有获取到可用线路", "error");
      return;
    }
    if (!connect) {
      showNotice("线路已就绪", "success");
      return;
    }
    const ok = await startProxy();
    showNotice(ok ? "线路已就绪，已连接" : state.connectError || "没能连上", ok ? "success" : "error");
    if (ok) emit("goto", "home");
  } catch (error) {
    showNotice(errorText(error), "error");
  } finally {
    busy.value = false;
  }
}

/** 保存编辑：先落库，再按新地址重新拉一次线路。 */
async function saveEdit() {
  const id = editingId.value;
  if (id === null || busy.value) return;
  if (!url.value.trim()) {
    showNotice("订阅 URL 不能为空", "error");
    return;
  }
  const minutes = validatedInterval();
  if (minutes === null) return;
  busy.value = true;
  try {
    await api.updateSubscription(id, {
      name: name.value.trim(),
      url: url.value.trim(),
      user_agent: userAgent.value.trim() || null,
      update_interval_min: minutes,
      via_proxy: viaProxy.value,
    });
    resetForm();
    // 地址可能改了：重新拉一次线路，旧线路由刷新流程统一清理。
    const result = await api.refreshSubscription(id);
    await Promise.all([loadSubs(), loadNodes()]);
    const summary =
      result.added || result.updated || result.removed
        ? `已保存，${refreshSummary(result)}`
        : "已保存，但没有获取到可用线路";
    showNotice(
      result.note ? `${summary}（${result.note}）` : summary,
      result.parse_errors.length || !(result.added || result.updated) ? "info" : "success",
    );
  } catch (error) {
    // 用结构化错误上报：地址冲突这类错误带可执行建议（改地址 / 删重复订阅）。
    reportError("保存订阅失败", error);
  } finally {
    busy.value = false;
  }
}

async function refreshSub(id: number) {
  busy.value = true;
  showNotice("正在更新线路…");
  try {
    const result = await api.refreshSubscription(id);
    const summary =
      result.added || result.updated || result.removed
        ? `已更新，${refreshSummary(result)}`
        : "没有获取到可用线路";
    showNotice(
      result.note ? `${summary}（${result.note}）` : summary,
      result.parse_errors.length || !(result.added || result.updated) ? "info" : "success",
    );
    await Promise.all([loadSubs(), loadNodes()]);
  } catch (error) {
    showNotice(errorText(error), "error");
  } finally {
    busy.value = false;
  }
}

async function toggleSub(sub: SubscriptionDto) {
  if (busy.value) return;
  const next = !sub.enabled;
  busy.value = true;
  try {
    const message = await api.setSubscriptionEnabled(sub.id, next);
    await Promise.all([loadSubs(), loadNodes(), loadNodeSelection()]);
    if (state.status?.active) await refreshStatus();
    showNotice(message, "success");
  } catch (error) {
    showNotice(`切换订阅状态失败：${errorText(error)}`, "error");
  } finally {
    busy.value = false;
  }
}

/** 切换「应用重写 / 订阅原样」：订阅自带策略组与规则是否写进内核配置。 */
async function toggleClashMode(sub: SubscriptionDto) {
  if (busy.value) return;
  const next = sub.clash_mode === "passthrough" ? "rewrite" : "passthrough";
  // 规则集规则会在原样模式下被剔除：这是一次性、用户可能不知情的功能损失，
  // 必须在切换前明确确认，而不是切换后让用户自己发现分流变少了。
  if (next === "passthrough" && sub.clash_ruleset_rules > 0) {
    const ok = await confirmDialog({
      title: "改用订阅原样",
      message:
        `该订阅有 ${sub.clash_ruleset_rules} 条规则依赖规则集（RULE-SET / SUB-RULE）。` +
        "Vane 不透传规则集定义，切换后这些规则会被剔除，分流可能不如订阅预期。确定继续吗？",
      confirmLabel: "仍然切换",
    });
    if (!ok) return;
  }
  busy.value = true;
  try {
    const message = await api.setSubscriptionClashMode(sub.id, next);
    await loadSubs();
    showNotice(message, "success");
  } catch (error) {
    showNotice(`切换配置模式失败：${errorText(error)}`, "error");
  } finally {
    busy.value = false;
  }
}

async function delSub(id: number) {
  const ok = await confirmDialog({
    title: "删除订阅",
    message: "删除后，这个订阅里的线路也会一起去掉。",
    confirmLabel: "删除",
    danger: true,
  });
  if (!ok) return;
  try {
    await api.deleteSubscription(id);
    showNotice("订阅已删除", "success");
    await Promise.all([loadSubs(), loadNodes(), loadNodeSelection(), refreshStatus()]);
  } catch (error) {
    showNotice(errorText(error), "error");
  }
}
</script>

<template>
  <section class="page-view">
    <div class="page-heading">
      <div>
        <h1>订阅管理</h1>
        <p class="page-subtitle">支持 Clash、V2Ray、Sing-box 等订阅源，定时自动刷新并监控流量到期。</p>
      </div>
      <div class="heading-actions">
        <span v-if="disabledCount" class="muted">{{ disabledCount }} 个已停用</span>
        <span class="muted">{{ state.subs.length }} 个订阅源</span>
        <button
          class="primary-button"
          @click="togglePanel"
        >
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
            <line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/>
          </svg>
          {{ addOpen || editingId !== null ? "收起" : "添加新订阅" }}
        </button>
      </div>
    </div>

    <!-- 添加 / 编辑订阅面板（可折叠；编辑时复用同一套表单） -->
    <transition name="fade">
      <section
        v-if="editingId !== null || addOpen || !state.subs.length"
        ref="panelRef"
        class="add-sub-card card"
      >
        <div class="section-head">
          <div>
            <h2>{{ editingId !== null ? "编辑订阅" : "添加新订阅" }}</h2>
            <p>
              {{
                editingId !== null
                  ? "改完会立即按新设置重新拉取线路；旧的线路会在刷新时被替换。"
                  : "输入服务商提供的订阅链接，添加后将立即拉取线路。"
              }}
            </p>
          </div>
        </div>
        <div class="form-grid">
          <label class="wide">
            <span>订阅地址</span>
            <input v-model="url" placeholder="https://domain.com/api/v1/client/subscribe?token=…（可粘贴多条或 base64 形式，自动识别）" />
          </label>
          <label>
            <span>名称 <em>可选</em></span>
            <input v-model="name" placeholder="例如：主力专线、备用机场" />
          </label>
        </div>
        <details class="sub-extra" :open="editingId !== null">
          <summary>更多选项（更新间隔 / 伪装 UA / 代理下载）</summary>
          <div class="form-grid">
            <label>
              <span>更新间隔（分钟，0 为不自动更新）</span>
              <input v-model.number="interval" type="number" min="0" max="1440" step="30" />
            </label>
            <label class="wide">
              <span>User-Agent 标识 <em>可选</em></span>
              <input v-model="userAgent" placeholder="留空使用默认 client" />
            </label>
          </div>
          <label class="check-row">
            <input v-model="viaProxy" type="checkbox" />
            <span>经代理下载 <em>订阅地址在境外被屏蔽时勾选（需要当前已开启代理连接）</em></span>
          </label>
        </details>
        <div class="form-footer">
          <span class="muted"></span>
          <div class="footer-actions">
            <button
              v-if="state.subs.length"
              class="secondary-button"
              @click="resetForm"
            >
              取消
            </button>
            <template v-if="editingId !== null">
              <button
                class="primary-button"
                :disabled="busy || !url.trim()"
                @click="saveEdit"
              >
                {{ busy ? "正在保存…" : "保存并更新线路" }}
              </button>
            </template>
            <template v-else>
              <button class="secondary-button" :disabled="busy || !url.trim()" @click="addSub(false)">
                {{ busy ? "正在获取…" : "添加" }}
              </button>
              <button class="primary-button" :disabled="busy || !url.trim()" @click="addSub(true)">
                添加并连接
              </button>
            </template>
          </div>
        </div>
      </section>
    </transition>

    <!-- 订阅卡片列表：1 行 2 列（窄窗口自动降为单列） -->
    <section class="subs-grid-list">
      <article
        v-for="sub in state.subs"
        :key="sub.id"
        class="sub-card card"
        :class="{
          'is-off': !sub.enabled,
          'is-error': sub.enabled && subStatus(sub).cls === 'bad',
        }"
      >
        <!-- 首行：身份 + 启停 -->
        <header class="sub-card-head">
          <div class="sub-identity">
            <div class="sub-logo" :class="{ 'is-off': !sub.enabled }">
              {{ (sub.name || "订").slice(0, 1).toUpperCase() }}
            </div>
            <div class="sub-identity-copy">
              <div class="sub-title-row">
                <strong :title="sub.name || `订阅 #${sub.id}`">{{ sub.name || `订阅 #${sub.id}` }}</strong>
                <span class="status-label" :class="subStatus(sub).cls">
                  <i></i>{{ subStatus(sub).label }}
                </span>
              </div>
              <div class="sub-url-line" :title="sub.url">{{ maskUrl(sub.url) }}</div>
            </div>
          </div>
          <button
            class="switch"
            role="switch"
            :aria-checked="sub.enabled"
            :aria-label="sub.enabled ? `禁用订阅 ${sub.name}` : `启用订阅 ${sub.name}`"
            :class="{ checked: sub.enabled }"
            :disabled="busy"
            :title="
              sub.enabled
                ? '已启用：参与定时更新，线路显示在节点列表。点击禁用'
                : '已停用：线路已隐藏且不再自动更新。点击启用'
            "
            @click="toggleSub(sub)"
          >
            <span></span>
          </button>
        </header>

        <!-- 失败提示：一句话说清 + 就地重试 -->
        <div v-if="failureHint(sub)" class="sub-alert" :class="inBackoff(sub) ? 'is-bad' : 'is-warn'">
          <span :title="sub.last_error || '自动更新连续失败'">{{ failureHint(sub) }}</span>
          <button class="text-button" :disabled="busy" @click="refreshSub(sub.id)">立即重试</button>
        </div>

        <!-- 流量：有配额给进度条，只给用量给一行，都没有就说明未提供 -->
        <div v-if="sub.total_bytes > 0" class="sub-traffic">
          <div class="sub-traffic-meta">
            <span>
              已用 <strong>{{ fmtBytes(sub.upload_bytes + sub.download_bytes) }}</strong>
              / {{ fmtBytes(sub.total_bytes) }}
            </span>
            <span class="sub-traffic-left" :class="trafficLevel(sub)">
              剩 {{ (100 - calcTrafficPct(sub)).toFixed(1) }}%
            </span>
          </div>
          <div class="sub-traffic-track">
            <div
              class="sub-traffic-fill"
              :class="trafficLevel(sub)"
              :style="{ width: `${calcTrafficPct(sub)}%` }"
            ></div>
          </div>
        </div>
        <div v-else class="sub-traffic">
          <div class="sub-traffic-meta">
            <span v-if="sub.upload_bytes || sub.download_bytes">
              已用 <strong>{{ fmtBytes(sub.upload_bytes + sub.download_bytes) }}</strong>
              <em> · 未提供配额上限</em>
            </span>
            <span v-else class="is-muted">服务商未提供流量信息</span>
          </div>
        </div>

        <!-- 关键指标 2×2 -->
        <div class="sub-stats">
          <div class="sub-stat">
            <span class="sub-stat-label">包含线路</span>
            <span class="sub-stat-value">{{ nodeCountForSub(sub.id) }} 条</span>
          </div>
          <div class="sub-stat">
            <span class="sub-stat-label">更新周期</span>
            <span class="sub-stat-value">
              {{ sub.update_interval_min ? `${sub.update_interval_min} 分钟` : "不自动" }}
            </span>
          </div>
          <div class="sub-stat">
            <span class="sub-stat-label">上次同步</span>
            <span class="sub-stat-value" :title="fmtDateTime(sub.last_updated_at)">
              {{ fmtRelative(sub.last_updated_at) }}
            </span>
          </div>
          <div class="sub-stat">
            <span class="sub-stat-label">{{ sub.expire_at ? "到期时间" : "分流策略" }}</span>
            <span class="sub-stat-value">
              {{
                sub.expire_at
                  ? fmtDate(sub.expire_at)
                  : sub.clash_mode === "passthrough"
                    ? "订阅原样"
                    : "应用重写"
              }}
            </span>
          </div>
        </div>

        <!-- 底部动作 -->
        <footer class="sub-card-foot">
          <button
            class="secondary-button sub-sync-btn"
            :disabled="busy"
            title="立即拉取最新线路节点"
            @click="refreshSub(sub.id)"
          >
            ↻ 同步线路
          </button>
          <button
            class="secondary-button sub-sync-btn sub-config-toggle"
            :aria-expanded="!!expanded[sub.id]"
            :aria-label="expanded[sub.id] ? '收起配置' : '展开配置'"
            @click="toggleDetails(sub.id)"
          >
            {{ expanded[sub.id] ? "收起明细 ▴" : "配置明细 ▾" }}
          </button>
        </footer>

        <!-- 展开区：地址、下载路线、分流模式、编辑删除 -->
        <transition name="fade">
          <div v-if="expanded[sub.id]" class="sub-config">
            <div class="sub-config-row">
              <span class="sub-config-label">地址</span>
              <span class="sub-config-url" :title="sub.url">
                {{ revealed[sub.id] ? sub.url : maskUrl(sub.url) }}
              </span>
              <button
                class="icon-button subtle"
                :title="revealed[sub.id] ? '隐藏地址' : '显示完整地址'"
                :aria-label="revealed[sub.id] ? '隐藏地址' : '显示完整地址'"
                @click="toggleReveal(sub.id)"
              >
                <svg v-if="revealed[sub.id]" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                  <path d="M17.94 17.94A10.07 10.07 0 0 1 12 20c-7 0-11-8-11-8a18.45 18.45 0 0 1 5.06-5.94"/>
                  <path d="M9.9 4.24A9.12 9.12 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19"/>
                  <line x1="1" y1="1" x2="23" y2="23"/>
                </svg>
                <svg v-else viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                  <path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"/><circle cx="12" cy="12" r="3"/>
                </svg>
              </button>
              <button
                class="icon-button subtle"
                title="复制完整订阅地址"
                aria-label="复制完整订阅地址"
                @click="copyUrl(sub)"
              >
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                  <rect x="9" y="9" width="13" height="13" rx="2"/>
                  <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>
                </svg>
              </button>
            </div>

            <div class="sub-config-row">
              <span class="sub-config-label">下载</span>
              <button
                type="button"
                class="meta-chip"
                :class="{ on: sub.via_proxy }"
                :disabled="busy"
                :title="
                  sub.via_proxy
                    ? '当前经代理下载；点击改为直连'
                    : '当前直连下载；点击改为经代理（需要先连接）'
                "
                @click="toggleViaProxy(sub)"
              >
                {{ sub.via_proxy ? "经代理下载" : "直连下载" }}
              </button>
              <span class="sub-config-hint">
                {{ sub.via_proxy ? "需要代理已连接" : "不受代理状态影响" }}
              </span>
            </div>

            <div class="sub-config-row">
              <span class="sub-config-label">分流</span>
              <span class="sub-clash-badge" :class="{ 'is-on': sub.clash_mode === 'passthrough' }">
                {{ sub.clash_mode === "passthrough" ? "订阅原样" : "应用重写" }}
              </span>
              <span class="sub-config-hint">
                {{
                  sub.clash_groups || sub.clash_rules
                    ? `含 ${sub.clash_groups} 个策略组 · ${sub.clash_rules} 条规则` +
                      (sub.clash_ruleset_rules ? ` · 其中 ${sub.clash_ruleset_rules} 条依赖规则集` : "")
                    : "该订阅只有节点"
                }}
              </span>
              <button
                v-if="sub.clash_groups || sub.clash_rules"
                class="text-button"
                :disabled="busy"
                :title="
                  sub.clash_mode === 'passthrough'
                    ? '改回由 Vane 生成策略组与分流规则'
                    : '使用订阅自带的策略组与规则（当前会被忽略）'
                "
                @click="toggleClashMode(sub)"
              >
                {{ sub.clash_mode === "passthrough" ? "改回应用重写" : "改用订阅原样" }}
              </button>
            </div>

            <p
              v-if="(sub.clash_groups || sub.clash_rules) && sub.clash_mode === 'rewrite'"
              class="sub-config-note"
            >
              应用重写：分流规则由 Vane 生成，订阅自带的策略组与规则<strong>不会生效</strong>。
            </p>

            <p
              v-if="sub.clash_mode === 'passthrough' && sub.clash_ruleset_rules"
              class="sub-config-note"
            >
              订阅原样：该订阅有 {{ sub.clash_ruleset_rules }} 条规则依赖规则集
              （RULE-SET / SUB-RULE）。Vane 不透传规则集定义，这些规则<strong>已被剔除</strong>，
              以免内核拒绝启动。
            </p>

            <div class="sub-config-foot">
              <span class="sub-config-meta" :title="sub.last_error || sub.user_agent || ''">
                {{
                  sub.last_error
                    ? `最近错误：${sub.last_error}`
                    : sub.user_agent
                      ? `UA：${sub.user_agent}`
                      : "默认 User-Agent"
                }}
              </span>
              <div class="sub-config-actions">
                <button class="secondary-button" :disabled="busy" @click="openEdit(sub)">编辑</button>
                <button class="text-button danger-text" @click="delSub(sub.id)">删除</button>
              </div>
            </div>
          </div>
        </transition>
      </article>

      <div v-if="!state.subs.length" class="card empty-state large">
        <span>↻</span>
        <strong>还没有订阅</strong>
        <small>在上方填入订阅地址，系统将自动拉取全部节点</small>
        <button class="secondary-button" @click="emit('goto', 'nodes')">查看手动导入线路</button>
      </div>
    </section>
  </section>
</template>
