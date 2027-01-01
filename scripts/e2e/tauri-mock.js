/* 浏览器 E2E 用的 Tauri IPC 桩：让 Vue 预览页在没有桌面壳时也能完成导航。 */
(function installTauriMock() {
  if (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.__vaneE2eMock) return;

  const health = {
    status: "off",
    latency_ms: null,
    duration_ms: null,
    checked_at: null,
    consecutive_failures: 0,
    error: null,
    degraded_targets: [],
  };
  const status = {
    kernel: null,
    running: false,
    port: 7890,
    mode: "off",
    active: false,
    tun: false,
    routing_mode: "smart",
    kernels: [{ id: "mihomo", running: false }],
    health,
    node_name: null,
    stale_build: false,
    crash: { count: 0, last_exit_code: null, last_exit_at: null, gave_up: false },
    active_node: null,
    desired_node: null,
    last_switch: null,
  };
  const prefs = {
    auto_on_connect: true,
    auto_connect: false,
    close_behavior: "tray",
    silent_start: false,
    kernel_default: "mihomo",
    tun_enabled: false,
    tun_ready: false,
    tun_strict_route: false,
    ipv6_enabled: false,
    sysproxy_bypass: "localhost;127.*;10.*;192.168.*;<local>",
    ai_non_hk: true,
    dns_compat: false,
    data_dir: "C:\\\\Users\\\\e2e\\\\AppData\\\\Roaming\\\\Vane",
  };
  const nodes = [
    {
      id: 1,
      subscription_id: 1,
      name: "E2E-HK-01",
      protocol: "vless",
      server: "hk.example.test",
      port: 443,
      latency_ms: 42,
      probed: true,
      alive: true,
      availability: "available",
    },
  ];
  const subs = [
    {
      id: 1,
      name: "E2E 订阅",
      url: "https://example.test/sub",
      user_agent: null,
      update_interval_min: 360,
      enabled: true,
      via_proxy: false,
      last_updated_at: 1767225600,
      consecutive_failures: 0,
      last_failure_at: null,
      last_error: null,
      next_attempt_at: null,
      upload_bytes: 0,
      download_bytes: 0,
      total_bytes: 0,
      expire_at: null,
      clash_mode: "rewrite",
      clash_groups: 0,
      clash_rules: 0,
      clash_providers: 0,
      clash_ruleset_rules: 0,
    },
  ];

  const handlers = {
    bootstrap: () => ({
      status,
      system_proxy: { enable: false, host: "127.0.0.1", port: 7890, bypass: "" },
      kernels: [{ id: "mihomo", registered: true, version: "e2e", bin_path: "kernels/mihomo.exe" }],
      summary: {
        total_nodes: nodes.length,
        alive_nodes: nodes.length,
        avg_latency_ms: 42,
        subscriptions: subs.length,
        enabled_rules: 0,
        geo_available: true,
      },
      issues: [],
      autostart: { enabled: false, command: null },
      version: "0.9.3",
      build_ts: 1767225600,
      build_rev: "e2e",
    }),
    runtime_snapshot: () => ({
      status,
      system_proxy: { enable: false, host: "127.0.0.1", port: 7890, bypass: "" },
      traffic: { down_bps: 0, up_bps: 0 },
      traffic_totals: { down_bytes: 0, up_bytes: 0 },
      sysproxy_alert: null,
    }),
    proxy_status: () => status,
    list_kernels: () => [{ id: "mihomo", registered: true, version: "e2e", bin_path: "kernels/mihomo.exe" }],
    list_nodes: () => nodes,
    list_subscriptions: () => subs,
    get_node_selection: () => ({ mode: "auto", node_id: null }),
    get_app_preferences: () => prefs,
    get_proxy_port: () => 7890,
    get_routing_mode: () => "smart",
    get_autostart: () => ({ enabled: false, command: null }),
    checkup: () => [],
    list_rules: () => [],
    get_doh_status: () => ({ foreign: null, cn: null }),
    get_runtime_config: () => null,
    get_candidate_pool: () => ({
      members: [],
      active: null,
      desired: null,
      last_switch: null,
      history: [],
      routing_mode: "smart",
    }),
    error_code_summary: () => [],
    get_diagnostic_logs: () => [],
    list_log_targets: () => [],
    list_site_log: () => [],
    probe_entry: () => ({ ok: false, latency_ms: null, error: "e2e mock" }),
    traffic: () => ({ down_bps: 0, up_bps: 0 }),
    traffic_totals: () => ({ down_bytes: 0, up_bytes: 0 }),
    get_system_proxy: () => ({ enable: false, host: "127.0.0.1", port: 7890, bypass: "" }),
    check_app_update: () => ({
      current: "0.9.3",
      latest: "0.9.3",
      available: false,
      page: null,
      error: null,
    }),
    install_app_update: () => "正在安装 v0.9.3，应用将在替换完成后自动重启",
    check_kernel_updates: () => [],
    "plugin:event|listen": (args) => {
      const event = args?.event;
      const handler = args?.handler;
      if (!event || handler == null) return 1;
      if (!listeners.has(event)) listeners.set(event, []);
      listeners.get(event).push(handler);
      return handler;
    },
    "plugin:event|unlisten": (args) => {
      const eventListeners = listeners.get(args?.event);
      if (!eventListeners) return null;
      listeners.set(
        args.event,
        eventListeners.filter((handler) => handler !== args?.eventId),
      );
      return null;
    },
    "plugin:event|emit": (args) => {
      emitEvent(args?.event, args?.payload);
      return null;
    },
  };

  let nextCallback = 1;
  const callbacks = new Map();
  const listeners = new Map();

  function emitEvent(event, payload) {
    const eventListeners = listeners.get(event) || [];
    for (const handler of eventListeners) {
      const callback = callbacks.get(handler);
      if (callback) callback({ event, payload });
    }
  }

  window.isTauri = true;
  window.__vaneE2eEmit = emitEvent;
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener: (event, eventId) => {
      const eventListeners = listeners.get(event);
      if (!eventListeners) return;
      listeners.set(
        event,
        eventListeners.filter((handler) => handler !== eventId),
      );
    },
  };
  window.__TAURI_INTERNALS__ = {
    __vaneE2eMock: true,
    metadata: {
      currentWindow: { label: "main" },
      currentWebview: { label: "main" },
    },
    invoke: async (cmd, args) => {
      if (Object.prototype.hasOwnProperty.call(handlers, cmd)) {
        return handlers[cmd](args);
      }
      if (typeof cmd === "string" && (cmd.startsWith("list_") || cmd.startsWith("get_diagnostic"))) {
        return [];
      }
      return null;
    },
    transformCallback: (callback) => {
      const id = nextCallback++;
      callbacks.set(id, callback);
      return id;
    },
    unregisterCallback: (id) => {
      callbacks.delete(id);
    },
    convertFileSrc: (filePath) => filePath,
  };
})();
