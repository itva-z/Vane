import { createApp } from "vue";
import App from "./App.vue";
import { showNotice } from "./store";
import "./style.css";

// 全局兜底：漏网的 Promise 拒绝必须有地方接。
// 否则用户只会看到「点了没反应」，既没有提示也没有日志。
window.addEventListener("unhandledrejection", (event) => {
  const reason = event.reason;
  const text = reason instanceof Error ? reason.message : String(reason);
  console.error("[Vane] 未处理的 Promise 拒绝：", reason);
  showNotice(`操作失败：${text}`, "error");
});

createApp(App).mount("#app");
