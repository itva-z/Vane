<script setup lang="ts">
// 页面内错误条（实施方案 §4.6 反馈第二层）：
// toast 只负责「刚刚发生了什么」，持续故障需要留在原地，并给出下一步。
import { computed } from "vue";
import type { CommandError } from "../api";
import { errorView } from "../ui/errors";

const props = defineProps<{
  error: CommandError;
  /** 重试动作进行中：按钮置灰并改文案。 */
  busy?: boolean;
  retryLabel?: string;
}>();

const emit = defineEmits<{
  (e: "retry"): void;
  (e: "dismiss"): void;
  (e: "diagnostics"): void;
}>();

const view = computed(() => errorView(props.error));
</script>

<template>
  <div class="error-panel" role="alert" aria-live="assertive">
    <div class="error-panel-main">
      <div class="error-panel-head">
        <span class="error-panel-title">{{ view.title }}</span>
        <code class="error-panel-code mono">{{ view.code }}</code>
      </div>
      <p class="error-panel-message">{{ view.message }}</p>
      <p v-if="view.hint" class="error-panel-hint">{{ view.hint }}</p>
    </div>
    <div class="error-panel-actions">
      <button
        v-if="view.retryable"
        class="primary-button mini"
        :disabled="busy"
        @click="emit('retry')"
      >
        {{ busy ? "处理中…" : retryLabel || "重试" }}
      </button>
      <button class="secondary-button mini" @click="emit('diagnostics')">去诊断</button>
      <button class="text-button" @click="emit('dismiss')">忽略</button>
    </div>
  </div>
</template>
