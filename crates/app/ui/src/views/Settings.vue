<script setup lang="ts">
// 设置页：分组卡片直接展示可调项。风险开关留在对应分组里，不再套一层「高级设置」。
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { api, type AppUpdateInfo, type AppUpdateProgress, type DohStatus, type KernelUpdateInfo, type RuleDto } from "../api";
import {
  applyTheme,
  currentTheme,
  errorText,
  loadKernels,
  loadNodes,
  loadPreferences,
  showNotice,
  state,
  type ThemeMode,
  toggleTun,
} from "../store";
import { confirmDialog } from "../ui/confirm";

// 初值取当前状态里的端口（不是硬编码 7890），下方 onMounted 再从后端拉一次兜底。
const portInput = ref<number | string>(state.port);
const portEditing = ref(false);
const portDirty = ref(false);
const busy = ref(false);
/** 自建分流规则编辑区。规则列表默认收起，分组本身始终可见。 */
const advancedOpen = ref(false);
/** DoH 面板详情（默认只显示一行状态）。 */
const dohDetailOpen = ref(false);
const dohStatus = ref<DohStatus | null>(null);
const updateReport = ref<KernelUpdateInfo[]>([]);
const updateBusy = ref(false);
/** 应用自更新：检查结果与安装状态。安装成功后进程会退出并重启，界面不再回写。 */
const appUpdate = ref<AppUpdateInfo | null>(null);
const appUpdateBusy = ref(false);
const appUpdateProgress = ref<AppUpdateProgress | null>(null);
let unlistenAppUpdate: UnlistenFn | null = null;
const appUpdateLine = computed(() => {
  if (appUpdateBusy.value && appUpdateProgress.value) {
    return appUpdateProgressText(appUpdateProgress.value);
  }
  if (appUpdate.value?.error) return `检查失败：${appUpdate.value.error}`;
  if (appUpdate.value?.available) {
    return `发现新版本 v${appUpdate.value.latest}（当前 v${appUpdate.value.current}）`;
  }
  if (appUpdate.value) return `已是最新版本（v${appUpdate.value.current}）`;
  return "从 GitHub Releases 检查并安装新版本";
});
const appUpdatePercent = computed(() => {
  const progress = appUpdateProgress.value;
  if (!progress) return 0;
  if (progress.stage === "verifying" || progress.stage === "ready") return 100;
  return progress.percent ?? 0;
});

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function appUpdateProgressText(progress: AppUpdateProgress): string {
  if (progress.stage === "verifying") return "正在校验更新包…";
  if (progress.stage === "ready") return "更新包已就绪，即将重启…";
  if (progress.total && progress.total > 0) {
    const percent = progress.percent ?? 0;
    return `正在下载 ${formatBytes(progress.downloaded)} / ${formatBytes(progress.total)}（${percent}%）`;
  }
  if (progress.downloaded > 0) return `正在下载 ${formatBytes(progress.downloaded)}`;
  return "正在连接下载…";
}

const rules = ref<RuleDto[]>([]);
const ruleKind = ref("domain_suffix");
const ruleValue = ref("");
const ruleTarget = ref("DIRECT");

/** 随包 geo 数据是否可用：缺失时 geosite/geoip 规则不会生效，必须禁用而不是让用户白写。 */
const geoReady = computed(() => state.summary.geo_available !== false);

/** 每种规则类型的输入示例（placeholder 只说"例如"，用户不知道 geo 分类该填什么）。 */
const rulePlaceholder = computed(() => {
  switch (ruleKind.value) {
    case "domain_suffix":
      return "例如：openai.com";
    case "domain_keyword":
      return "例如：google";
    case "ip_cidr":
      return "例如：10.0.0.0/8 或 203.0.113.5/32";
    case "geosite":
      return "例如：openai / cn / category-ads-all";
    case "geoip":
      return "例如：CN / LAN";
    case "process_name":
      return "例如：chrome.exe 或 WeChat";
    case "final":
      return "兜底规则不需要填值";
    default:
      return "";
  }
});

/** 规则值的格式校验：geo 分类名与进程名的字符集和域名/IP 都不一样。 */
function ruleValueError(kind: string, value: string): string | null {
  const text = value.trim();
  if (kind === "final") return null;
  if (!text) return "规则值不能为空";
  if (kind === "geosite" || kind === "geoip") {
    if (!/^[A-Za-z0-9_!@.-]+$/.test(text)) {
      return "geo 分类只能包含字母、数字和 _ ! @ . -（例如 openai、cn）";
    }
  }
  if (kind === "ip_cidr" && !/^\d{1,3}(\.\d{1,3}){3}(\/\d{1,2})?$/.test(text)) {
    return "IP 段格式应形如 10.0.0.0/8 或 203.0.113.5";
  }
  return null;
}

const portSaved = computed(() => state.port);

const kernelVersion = computed(
  () =>
    state.kernels.find((k) => k.id === "mihomo")?.version ||
    state.kernels[0]?.version ||
    "版本未知",
);

/** 构建时间展示（Unix 秒 → 本地时间）。 */
function fmtBuildTime(ts: number): string {
  if (!ts) return "构建时间未知";
  return `构建于 ${new Date(ts * 1000).toLocaleString("zh-CN", { hour12: false })}`;
}

const tunOn = computed(() => state.preferences?.tun_enabled ?? false);

/** TUN 提示：授权由提权助手完成，界面不重启，也不要求整个应用以管理员身份运行。 */
const tunHint = computed(() => {
  if (!tunOn.value) return "需管理员授权";
  return state.preferences?.tun_ready ? "提权助手已就绪" : "连接时需重新授权";
});

const strictRouteOn = computed(() => state.preferences?.tun_strict_route ?? false);

async function loadDohStatus() {
  try {
    dohStatus.value = await api.getDohStatus();
  } catch {
    // DoH 状态非关键，拉不到不打断设置页。
  }
}

/** DoH 延迟展示：null → 未测/失败。 */
function dohLatency(ms: number | null | undefined): string {
  return ms == null ? "—" : `${ms} ms`;
}

// 状态轮询更新端口时同步到输入框（用户没在编辑时）。
// immediate:true —— 进页面时若 state.port 已就绪也要同步一次，否则停在初值。
watch(
  () => state.port,
  (port) => {
    if (!portEditing.value && !portDirty.value) portInput.value = port;
  },
  { immediate: true },
);

// 挂载后从后端拉权威端口值，兜底 state.port 尚未刷新的情况。
onMounted(async () => {
  void loadDohStatus();
  try {
    unlistenAppUpdate = await listen<AppUpdateProgress>("app-update-progress", (event) => {
      appUpdateProgress.value = event.payload;
    });
  } catch {
    // 预览环境可能没有事件通道，不影响检查更新
  }
  try {
    const port = await api.getProxyPort();
    if (!portEditing.value && !portDirty.value) portInput.value = port;
    state.port = port;
  } catch {
    // 拉不到就用 state.port，不打断设置页
  }
});

onUnmounted(() => {
  unlistenAppUpdate?.();
  unlistenAppUpdate = null;
});

async function savePort() {
  const port = Number(portInput.value);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    showNotice("代理端口必须是 1 到 65535 之间的整数", "error");
    return;
  }
  busy.value = true;
  try {
    await api.setProxyPort(port);
    portInput.value = port;
    portDirty.value = false;
    showNotice(`代理端口已保存：${port}`, "success");
  } catch (error) {
    showNotice(`保存代理端口失败：${errorText(error)}`, "error");
  } finally {
    busy.value = false;
  }
}

async function setPreference(key: string, value: string) {
  busy.value = true;
  try {
    await api.setAppPreference(key, value);
    await loadPreferences();
    showNotice("设置已更新", "success");
  } catch (error) {
    showNotice(`保存设置失败：${errorText(error)}`, "error");
  } finally {
    busy.value = false;
  }
}

async function toggleStrictRoute() {
  busy.value = true;
  try {
    const message = await api.setTunStrictRoute(!strictRouteOn.value);
    await loadPreferences();
    showNotice(message, "success");
  } catch (error) {
    showNotice(`严格路由切换失败：${errorText(error)}`, "error");
  } finally {
    busy.value = false;
  }
}

// ===== 配置增强：IPv6 =====

async function toggleIpv6() {
  await setPreference("ipv6_enabled", state.preferences?.ipv6_enabled ? "0" : "1");
}

// ===== 配置增强：AI 网站走非香港节点 =====

async function toggleAiNonHk() {
  await setPreference("ai_non_hk", state.preferences?.ai_non_hk ? "0" : "1");
}

// ===== 配置增强：DNS 兼容模式 =====
// 属于「是否暴露真实查询」的风险开关，切换后需要重连才生效，提示要说清楚。
async function toggleDnsCompat() {
  const next = !state.preferences?.dns_compat;
  await setPreference("dns_compat", next ? "1" : "0");
  if (state.status?.active) {
    showNotice("DNS 兼容模式已保存，重连后生效", "info");
  }
}

async function toggleAutostart() {
  busy.value = true;
  try {
    const message = await api.setAutostart(!state.autostart.enabled);
    state.autostart = await api.getAutostart();
    showNotice(message, "success");
  } catch (error) {
    showNotice(`设置开机自启失败：${errorText(error)}`, "error");
  } finally {
    busy.value = false;
  }
}

/** 检查内核更新（只查不下载）。 */
async function checkUpdates() {
  updateBusy.value = true;
  updateReport.value = [];
  try {
    updateReport.value = await api.checkKernelUpdates();
    const updatable = updateReport.value.filter((item) => item.update_available);
    showNotice(
      updatable.length
        ? `${updatable.length} 个内核有新版本，详见下方列表`
        : "所有内核都是最新版本",
      updatable.length ? "info" : "success",
    );
  } catch (error) {
    showNotice(`检查更新失败：${errorText(error)}`, "error");
  } finally {
    updateBusy.value = false;
  }
}

/** 下载并安装内核更新；运行中的内核需要先停止代理。 */
async function installKernel(item: KernelUpdateInfo) {
  const ok = await confirmDialog({
    title: "更新内核",
    message: `将下载并安装 ${item.id} ${item.latest ?? ""}。更新前请先停止代理，运行中的程序无法替换。`,
    confirmLabel: "下载并安装",
  });
  if (!ok) return;
  updateBusy.value = true;
  try {
    const message = await api.installKernelUpdate(item.id);
    showNotice(message, "success");
    await loadKernels();
    updateReport.value = await api.checkKernelUpdates();
  } catch (error) {
    showNotice(`更新失败：${errorText(error)}`, "error");
  } finally {
    updateBusy.value = false;
  }
}

async function loadRules() {
  try {
    rules.value = await api.listRules();
  } catch (error) {
    showNotice(`读取规则失败：${errorText(error)}`, "error");
  }
}

/** 检查应用自身的 GitHub Releases 更新。 */
async function checkAppUpdate() {
  appUpdateBusy.value = true;
  appUpdate.value = null;
  try {
    const info = await api.checkAppUpdate();
    appUpdate.value = info;
    if (info.error) {
      showNotice(`检查更新失败：${info.error}`, "error");
    } else if (info.available) {
      showNotice(`发现新版本 v${info.latest}`, "info");
    } else {
      showNotice("当前已是最新版本", "success");
    }
  } catch (error) {
    showNotice(`检查更新失败：${errorText(error)}`, "error");
  } finally {
    appUpdateBusy.value = false;
  }
}

/** 下载并安装应用更新：安装完成后应用退出，由脚本替换文件并重启。 */
async function installAppUpdate() {
  const latest = appUpdate.value?.latest ?? "";
  const ok = await confirmDialog({
    title: "更新 Vane",
    message: `将下载并安装 v${latest}，应用会在此后自动重启。正在连接的代理会随重启中断。`,
    confirmLabel: "下载并安装",
  });
  if (!ok) return;
  appUpdateBusy.value = true;
  appUpdateProgress.value = {
    stage: "downloading",
    downloaded: 0,
    total: null,
    percent: null,
  };
  try {
    showNotice(await api.installAppUpdate(), "success");
  } catch (error) {
    showNotice(`更新失败：${errorText(error)}`, "error");
    appUpdateBusy.value = false;
    appUpdateProgress.value = null;
  }
}

async function toggleAdvanced() {
  advancedOpen.value = !advancedOpen.value;
  if (advancedOpen.value && !rules.value.length) await loadRules();
}

async function addRule() {
  // final 是兜底规则，不需要值；其余类型必须有值且格式合法。
  if (ruleKind.value !== "final" && !ruleValue.value.trim()) return;
  const invalid = ruleValueError(ruleKind.value, ruleValue.value);
  if (invalid) {
    showNotice(invalid, "error");
    return;
  }
  // geo 数据缺失时后端不会报错（规则照写），但内核不认——这里直接拦住。
  if ((ruleKind.value === "geosite" || ruleKind.value === "geoip") && !geoReady.value) {
    showNotice("缺少 geosite.dat / geoip.dat，这类规则不会生效；请先重新下载内核文件", "error");
    return;
  }
  try {
    await api.addRule(ruleKind.value, ruleValue.value.trim(), ruleTarget.value);
    ruleValue.value = "";
    showNotice("规则已添加", "success");
    await loadRules();
  } catch (error) {
    showNotice(`添加规则失败：${errorText(error)}`, "error");
  }
}

async function delRule(id: number) {
  const ok = await confirmDialog({
    title: "删除规则",
    message: "删除后这条自定义分流规则不再生效。",
    confirmLabel: "删除",
    danger: true,
  });
  if (!ok) return;
  try {
    await api.deleteRule(id);
    await loadRules();
  } catch (error) {
    showNotice(errorText(error), "error");
  }
}

async function toggleRule(rule: RuleDto) {
  try {
    await api.setRuleEnabled(rule.id, !rule.enabled);
    await loadRules();
  } catch (error) {
    showNotice(errorText(error), "error");
  }
}

async function openDataDir() {
  try {
    await api.openDataDir();
  } catch (error) {
    showNotice(errorText(error), "error");
  }
}

async function refreshNodes() {
  await loadNodes();
  showNotice("线路缓存已刷新", "success");
}

function selectTheme(mode: ThemeMode) {
  applyTheme(mode);
}
</script>

<template>
  <section class="page-view">
    <div class="page-heading">
      <div>
        <h1>偏好设置</h1>
        <p class="page-subtitle">个性化外观、系统网络接管行为与代理内核调优。</p>
      </div>
    </div>

    <div class="settings-sections">
      <!-- 1. 外观与常规 -->
      <section class="card set-group">
        <div class="group-header">
          <h3>外观与系统常规</h3>
          <p>控制界面深浅色彩与桌面环境集成体验。</p>
        </div>

        <!-- 主题切换器 -->
        <div class="set-row">
          <div class="set-icon blue">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <circle cx="12" cy="12" r="5"/><path d="M12 1v2M12 21v2M4.22 4.22l1.42 1.42M18.36 18.36l1.42 1.42M1 12h2M21 12h2M4.22 19.78l1.42-1.42M18.36 5.64l1.42-1.42"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>外观主题</b>
            <span>随操作系统浅色/深色主题动态适配，或固定指定模式</span>
          </div>
          <div class="option-group" role="group" aria-label="外观主题">
            <button
              class="option-button"
              :class="{ active: currentTheme === 'system' }"
              :aria-pressed="currentTheme === 'system'"
              @click="selectTheme('system')"
            >
              跟随系统
            </button>
            <button
              class="option-button"
              :class="{ active: currentTheme === 'light' }"
              :aria-pressed="currentTheme === 'light'"
              @click="selectTheme('light')"
            >
              浅色模式
            </button>
            <button
              class="option-button"
              :class="{ active: currentTheme === 'dark' }"
              :aria-pressed="currentTheme === 'dark'"
              @click="selectTheme('dark')"
            >
              深色模式
            </button>
          </div>
        </div>

        <div class="set-row">
          <div class="set-icon purple">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M18.36 6.64a9 9 0 1 1-12.73 0"/><line x1="12" y1="2" x2="12" y2="12"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>开机自动启动</b>
            <span>{{ state.autostart.enabled ? "开机后在后台静默准备好，托盘待命" : "登录系统时不自动拉起应用" }}</span>
          </div>
          <button
            class="switch"
            role="switch"
            aria-label="开机自动启动"
            :aria-checked="state.autostart.enabled"
            :class="{ checked: state.autostart.enabled }"
            :disabled="busy"
            @click="toggleAutostart"
          >
            <span></span>
          </button>
        </div>

        <div class="set-row">
          <div class="set-icon">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M12 2a3 3 0 0 0-3 3v12a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3z"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" y1="19" x2="12" y2="21"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>静默启动</b>
            <span>自启时不弹出主窗口，仅驻留系统托盘</span>
          </div>
          <button
            class="switch"
            role="switch"
            aria-label="静默启动"
            :aria-checked="state.preferences?.silent_start ?? true"
            :class="{ checked: state.preferences?.silent_start ?? true }"
            :disabled="busy"
            @click="setPreference('silent_start', state.preferences?.silent_start ? '0' : '1')"
          >
            <span></span>
          </button>
        </div>

        <div class="set-row">
          <div class="set-icon">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <rect x="3" y="3" width="18" height="18" rx="2"/><path d="M3 9h18"/><path d="M9 21V9"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>关闭主窗口时</b>
            <span>选择点击关闭按钮是隐藏到后台托盘还是完全退出应用</span>
          </div>
          <div class="option-group" role="group" aria-label="关闭窗口行为">
            <button
              class="option-button"
              :class="{ active: (state.preferences?.close_behavior ?? 'tray') === 'tray' }"
              :aria-pressed="(state.preferences?.close_behavior ?? 'tray') === 'tray'"
              @click="setPreference('close_behavior', 'tray')"
            >
              隐藏到托盘
            </button>
            <button
              class="option-button"
              :class="{ active: state.preferences?.close_behavior === 'exit' }"
              :aria-pressed="state.preferences?.close_behavior === 'exit'"
              @click="setPreference('close_behavior', 'exit')"
            >
              完全退出
            </button>
          </div>
        </div>
      </section>

      <!-- 2. 网络与接管 -->
      <section class="card set-group">
        <div class="group-header">
          <h3>网络接管与代理设置</h3>
          <p>本地端口监听、TUN 虚拟网卡驱动及流量重定向。</p>
        </div>

        <div class="set-row">
          <div class="set-icon blue">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <line x1="4" y1="9" x2="20" y2="9"/><line x1="4" y1="15" x2="20" y2="15"/><line x1="10" y1="3" x2="8" y2="21"/><line x1="16" y1="3" x2="14" y2="21"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>本地混合代理端口 (HTTP/SOCKS5)</b>
            <span>{{ state.status?.active ? "代理连接中暂不可修改，需先断开" : `当前端口：${portSaved}` }}</span>
          </div>
          <div class="port-input-wrap">
            <input
              v-model.number="portInput"
              type="number"
              min="1"
              max="65535"
              step="1"
              aria-label="代理端口"
              class="mono-input"
              :disabled="busy || state.status?.active"
              @focus="portEditing = true"
              @blur="portEditing = false"
              @input="portDirty = true"
            />
            <button
              class="secondary-button"
              :disabled="busy || state.status?.active || !portDirty"
              @click="savePort"
            >
              保存
            </button>
          </div>
        </div>

        <div class="set-row">
          <div class="set-icon green">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <circle cx="12" cy="12" r="10"/><line x1="2" y1="12" x2="22" y2="12"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>连接时自动接管系统代理</b>
            <span>开启后浏览器与常用桌面客户端将自动走本代理出口</span>
          </div>
          <button
            class="switch"
            role="switch"
            aria-label="连接时自动接管系统代理"
            :aria-checked="state.preferences?.auto_on_connect ?? true"
            :class="{ checked: state.preferences?.auto_on_connect ?? true }"
            :disabled="busy"
            @click="setPreference('auto_on_connect', state.preferences?.auto_on_connect ? '0' : '1')"
          >
            <span></span>
          </button>
        </div>

        <div class="set-row">
          <div class="set-icon blue">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polygon points="5 3 19 12 5 21 5 3"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>启动时自动连接</b>
            <span>开启后每次打开应用自动按上次的路由模式与节点选择连接</span>
          </div>
          <button
            class="switch"
            role="switch"
            aria-label="启动时自动连接"
            :aria-checked="state.preferences?.auto_connect ?? false"
            :class="{ checked: state.preferences?.auto_connect ?? false }"
            :disabled="busy"
            @click="setPreference('auto_connect', state.preferences?.auto_connect ? '0' : '1')"
          >
            <span></span>
          </button>
        </div>

        <div class="set-row">
          <div class="set-icon orange">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <rect x="2" y="6" width="20" height="12" rx="2"/><path d="M6 12h.01M10 12h.01M14 12h.01M18 12h.01"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>虚拟网卡驱动 (TUN Mode)</b>
            <span>{{ tunOn ? "已激活：系统底层所有进程流量全量接管（含游戏与命令行）" : "深度接管不遵循系统代理的进程（含游戏与终端 CLI），需 UAC 授权" }}</span>
          </div>
          <span class="muted font-mini">{{ tunHint }}</span>
          <button
            class="switch"
            :class="{ checked: tunOn }"
            :disabled="busy || state.tunBusy"
            role="switch"
            :aria-checked="tunOn"
            @click="toggleTun"
          >
            <span></span>
          </button>
        </div>

        <div class="set-row">
          <div class="set-icon purple">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>DNS 严格路由 (Strict Route)</b>
            <span>{{ tunOn ? "强制所有 DNS 走虚拟网卡，防止多宿主泄漏；可能影响虚拟机/其它 VPN 共存" : "需先开启虚拟网卡；开启后由内核强制阻止 DNS 泄漏" }}</span>
          </div>
          <button
            class="switch"
            :class="{ checked: strictRouteOn }"
            :disabled="busy || !tunOn"
            role="switch"
            :aria-checked="strictRouteOn"
            @click="toggleStrictRoute"
          >
            <span></span>
          </button>
        </div>

        <div class="set-row">
          <div class="set-icon">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <circle cx="12" cy="12" r="10"/><line x1="2" y1="12" x2="22" y2="12"/>
              <path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>IPv6（实验）</b>
            <span>允许内核使用 IPv6 出口。不改变 TUN 双栈接管；节点或网络不支持时浏览器会自动回退 IPv4。</span>
          </div>
          <button
            class="switch"
            role="switch"
            aria-label="IPv6 实验开关"
            :aria-checked="state.preferences?.ipv6_enabled === true"
            :class="{ checked: state.preferences?.ipv6_enabled === true }"
            :disabled="busy"
            @click="toggleIpv6"
          >
            <span></span>
          </button>
        </div>

        <div class="set-row">
          <div class="set-icon">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <rect x="3" y="8" width="18" height="12" rx="2" ry="2"/>
              <path d="M7 8V6a2 2 0 0 1 2-2h2"/>
              <path d="M12 8V6a2 2 0 0 1 2-2h2a2 2 0 0 1 2 2v2"/>
              <circle cx="12" cy="14" r="3"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>AI 网站走非香港节点</b>
            <span>ChatGPT、Claude、Gemini 等 AI 服务自动避开香港出口（很多 AI 站点不对香港地区开放）。智能与全局模式下生效；节点全部是香港时不启用。</span>
          </div>
          <button
            class="switch"
            role="switch"
            aria-label="AI 网站走非香港节点开关"
            :aria-checked="state.preferences?.ai_non_hk !== false"
            :class="{ checked: state.preferences?.ai_non_hk !== false }"
            :disabled="busy"
            @click="toggleAiNonHk"
          >
            <span></span>
          </button>
        </div>

        <div class="set-row">
          <div class="set-icon">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/>
              <line x1="12" y1="8" x2="12" y2="12"/>
              <line x1="12" y1="16" x2="12.01" y2="16"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>DNS 兼容模式</b>
            <span>
              连上代理却打不开网页时打开它：DoH 全部不可达时改用明文 DNS 兜底。
              代价是域名查询可能被内网或运营商看到，仅在校园网、企业网等屏蔽 DoH 的环境下开启。
            </span>
          </div>
          <button
            class="switch"
            role="switch"
            aria-label="DNS 兼容模式开关"
            :aria-checked="state.preferences?.dns_compat === true"
            :class="{ checked: state.preferences?.dns_compat === true }"
            :disabled="busy"
            @click="toggleDnsCompat"
          >
            <span></span>
          </button>
        </div>
      </section>

      <!-- 3. DNS 优选与核心引擎 -->
      <section class="card set-group">
        <div class="group-header">
          <h3>DNS 优选与核心引擎</h3>
          <p>DoH 动态主备探测与 mihomo 内核版本。</p>
        </div>
        <div class="set-row">
          <div class="set-icon blue">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <circle cx="12" cy="12" r="10"/><line x1="2" y1="12" x2="22" y2="12"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/>
            </svg>
          </div>
          <div class="set-copy">
            <template v-if="dohStatus && (dohStatus.foreign || dohStatus.cn)">
              <!-- 默认只有一行状态：解析器选择是应用内部决策，普通用户不需要读主备明细 -->
              <b>DoH DNS 优选</b>
              <span>
                当前已优选<template v-if="dohStatus.foreign">：境外 {{ dohStatus.foreign.primary }} ({{ dohLatency(dohStatus.foreign.primary_latency_ms) }})</template><template v-if="dohStatus.cn"> · 国内 {{ dohStatus.cn.primary }} ({{ dohLatency(dohStatus.cn.primary_latency_ms) }})</template>
              </span>
              <span v-if="dohStatus.foreign?.degraded || dohStatus.cn?.degraded" class="muted font-mini">
                部分解析器连续失败已降级，保留当前选择，不退回明文 DNS
              </span>
              <template v-if="dohDetailOpen">
                <span v-if="dohStatus.foreign" class="muted font-mini">
                  境外 主 {{ dohStatus.foreign.primary }} / 备 {{ dohStatus.foreign.backup }}
                  （{{ dohLatency(dohStatus.foreign.primary_latency_ms) }} / {{ dohLatency(dohStatus.foreign.backup_latency_ms) }}）
                </span>
                <span v-if="dohStatus.cn" class="muted font-mini">
                  国内 主 {{ dohStatus.cn.primary }} / 备 {{ dohStatus.cn.backup }}
                  （{{ dohLatency(dohStatus.cn.primary_latency_ms) }} / {{ dohLatency(dohStatus.cn.backup_latency_ms) }}）
                </span>
                <span v-if="dohStatus.foreign?.last_switch_reason" class="muted font-mini">
                  境外最近切换：{{ dohStatus.foreign.last_switch_reason }}
                </span>
                <span v-if="dohStatus.cn?.last_switch_reason" class="muted font-mini">
                  国内最近切换：{{ dohStatus.cn.last_switch_reason }}
                </span>
              </template>
            </template>
            <template v-else>
              <b>DoH DNS 优选</b>
              <span>连接代理后自动开始优选；当前使用内置默认 DoH。</span>
            </template>
          </div>
          <button
            v-if="dohStatus && (dohStatus.foreign || dohStatus.cn)"
            class="text-button"
            :aria-expanded="dohDetailOpen"
            @click="dohDetailOpen = !dohDetailOpen"
          >
            {{ dohDetailOpen ? "收起详情" : "详情" }}
          </button>
          <button class="secondary-button" :disabled="busy" @click="loadDohStatus">重新测速</button>
        </div>

        <div class="set-row">
          <div class="set-icon orange">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>核心内核 (mihomo engine)</b>
            <span>当前版本：{{ kernelVersion }} · 单活高性能模式</span>
          </div>
          <button class="secondary-button" :disabled="updateBusy" @click="checkUpdates">
            {{ updateBusy ? "正在检查…" : "检查更新" }}
          </button>
        </div>

        <div v-if="updateReport.length" class="set-row update-report-row">
          <div class="set-icon"></div>
          <div class="set-copy">
            <b>更新检测报告</b>
            <div v-for="item in updateReport" :key="item.id" class="update-report-item">
              <span>{{ item.id }}：{{ item.error ? `检测失败（${item.error}）` : item.update_available ? `发现新版本 ${item.latest}（本地 ${item.current ?? "未知"}）` : `已是最新版本（${item.latest ?? item.current ?? "未知"}）` }}</span>
              <button
                v-if="item.update_available && !item.error"
                class="primary-button mini"
                :disabled="updateBusy"
                @click="installKernel(item)"
              >
                下载并安装
              </button>
            </div>
          </div>
        </div>

        <div class="set-row">
          <div class="set-icon">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M21.5 2v6h-6M21.34 15.57a10 10 0 1 1-.57-8.38l5.67-5.67"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>刷新线路缓存</b>
            <span>重新加载本地存储的线路列表并校验</span>
          </div>
          <button class="secondary-button" :disabled="busy" @click="refreshNodes">刷新</button>
        </div>
      </section>

      <!-- 4. 自建分流规则 (高级) -->
      <section class="card set-group">
        <div class="group-header">
          <div class="group-header-split">
            <div>
              <h3>自定义分流规则</h3>
              <p>自定义特定域名或 IP 段直连、代理或拦截；保存后重新连接生效。</p>
            </div>
            <button class="secondary-button" @click="toggleAdvanced">
              {{ advancedOpen ? "收起规则" : "管理规则" }}
            </button>
          </div>
        </div>

        <div v-if="advancedOpen" class="advanced-panel">
          <div class="rule-form">
            <select v-model="ruleKind" aria-label="规则类型">
              <option value="domain_suffix">域名后缀</option>
              <option value="domain_keyword">域名关键词</option>
              <option value="ip_cidr">IP 段</option>
              <option value="geosite" :disabled="!geoReady">geosite 分类</option>
              <option value="geoip" :disabled="!geoReady">geoip 分类</option>
              <option value="process_name">进程名</option>
              <option value="final">兜底</option>
            </select>
            <input
              v-model="ruleValue"
              :placeholder="rulePlaceholder"
              :disabled="ruleKind === 'final'"
            />
            <select v-model="ruleTarget" aria-label="规则目标">
              <option value="DIRECT">直连 DIRECT</option>
              <option value="PROXY">代理 PROXY</option>
              <option value="REJECT">拦截 REJECT</option>
            </select>
            <button
              class="primary-button"
              :disabled="ruleKind !== 'final' && !ruleValue.trim()"
              @click="addRule"
            >
              添加规则
            </button>
          </div>
          <p v-if="!geoReady" class="muted font-mini">
            未检测到 geosite.dat / geoip.dat：geosite 与 geoip 规则暂不可用，其余类型正常。
          </p>
          <p v-if="ruleKind === 'process_name'" class="muted font-mini">
            进程规则会在每次连接时开启一次进程扫描（比默认多几十毫秒）；只匹配进程名，不含路径。
          </p>
          <ul class="rule-list">
            <li v-for="rule in rules" :key="rule.id">
              <span class="rule-kind">{{ rule.kind }}</span>
              <span class="rule-value mono">{{ rule.value }}</span>
              <span
                class="tag"
                :class="{
                  accent: rule.target === 'PROXY',
                  bad: rule.target === 'REJECT',
                }"
              >
                {{ rule.target }}
              </span>
              <button
                class="switch small"
                role="switch"
                :aria-checked="rule.enabled"
                :aria-label="`${rule.enabled ? '禁用' : '启用'}规则 ${rule.value}`"
                :class="{ checked: rule.enabled }"
                @click="toggleRule(rule)"
              >
                <span></span>
              </button>
              <button class="icon-button subtle" title="删除规则" aria-label="删除规则" @click="delRule(rule.id)">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                  <line x1="20" y1="4" x2="4" y2="20"/>
                  <line x1="4" y1="4" x2="20" y2="20"/>
                </svg>
              </button>
            </li>
            <li v-if="!rules.length" class="empty-rules">暂无自建规则，默认全部遵循内置智能分流策略。</li>
          </ul>
        </div>
      </section>

      <!-- 5. 数据与存储 -->
      <section class="card set-group">
        <div class="group-header">
          <h3>本地数据目录</h3>
          <p>查看应用写入数据库、日志与运行时配置的目录。</p>
        </div>

        <div class="set-row">
          <div class="set-icon">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>本地数据目录</b>
            <span class="mono">{{ state.preferences?.data_dir || "—" }}</span>
          </div>
          <button class="secondary-button" @click="openDataDir">在资源管理器中打开</button>
        </div>
      </section>

      <!-- 6. 关于 -->
      <section class="card set-group">
        <div class="set-row">
          <div class="set-icon blue">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>Vane 桌面客户端</b>
            <span>
              版本 v{{ state.appVersion || "0.2.0" }} · Git {{ state.appBuildRev || "dev" }} ·
              {{ fmtBuildTime(state.appBuildTs) }} · Windows · 内核 mihomo
            </span>
            <span v-if="state.appBuildStale" class="status-label bad">
              <i></i>运行实例已过期：磁盘上有新构建，请退出托盘后重新打开应用
            </span>
          </div>
          <span class="muted">MIT License</span>
        </div>

        <div class="set-row">
          <div class="set-icon">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/>
            </svg>
          </div>
          <div class="set-copy">
            <b>应用更新</b>
            <span>{{ appUpdateLine }}</span>
            <div
              v-if="appUpdateBusy && appUpdateProgress"
              class="update-progress"
              role="progressbar"
              :aria-valuenow="appUpdatePercent"
              aria-valuemin="0"
              aria-valuemax="100"
            >
              <div class="update-progress-track">
                <div class="update-progress-bar" :style="{ width: `${appUpdatePercent}%` }"></div>
              </div>
            </div>
          </div>
          <button
            v-if="!appUpdate?.available"
            class="secondary-button"
            :disabled="appUpdateBusy"
            @click="checkAppUpdate"
          >
            {{ appUpdateBusy ? "正在检查…" : "检查更新" }}
          </button>
          <button
            v-else
            class="primary-button mini"
            :disabled="appUpdateBusy"
            @click="installAppUpdate"
          >
            {{ appUpdateBusy ? "正在下载…" : `安装 v${appUpdate.latest}` }}
          </button>
        </div>
      </section>
    </div>
  </section>
</template>
