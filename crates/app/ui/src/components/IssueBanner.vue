<script setup lang="ts">
// 自检横幅：只在一句话能说清 + 一个动作能解决时才出现。
import { computed } from "vue";
import type { CheckItem } from "../api";

const props = defineProps<{
  items: CheckItem[];
  repairing: boolean;
}>();

const emit = defineEmits<{
  (e: "fix"): void;
  (e: "dismiss"): void;
}>();

const hasError = computed(() => props.items.some((item) => item.status === "error"));
const fixable = computed(() => props.items.some((item) => item.fix_label));
const fixLabel = computed(() => {
  const items = props.items.filter((item) => item.fix_label);
  return items.length === 1 ? items[0].fix_label : "处理";
});
</script>

<template>
  <div v-if="items.length" class="issue-banner" :class="{ error: hasError }" role="status">
    <div class="issue-icon">!</div>
    <div class="issue-body">
      <strong>{{ hasError ? "需要处理一下" : "有一项建议" }}</strong>
      <span>{{ items.map((item) => `${item.title}${item.detail}`).join("；") }}</span>
    </div>
    <button
      v-if="fixable"
      class="secondary-button"
      :disabled="repairing"
      @click="emit('fix')"
    >
      {{ repairing ? "正在处理…" : fixLabel }}
    </button>
    <button class="icon-button subtle" title="忽略" aria-label="忽略" @click="emit('dismiss')">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
        <line x1="20" y1="4" x2="4" y2="20"/>
        <line x1="4" y1="4" x2="20" y2="20"/>
      </svg>
    </button>
  </div>
</template>
