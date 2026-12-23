<script setup lang="ts">
import { nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import { dialogState, settleDialog } from "../ui/confirm";
import { trapTab } from "../ui/focus-trap";

const input = ref<HTMLInputElement | null>(null);
const confirmButton = ref<HTMLButtonElement | null>(null);
const dialogRoot = ref<HTMLElement | null>(null);
/** 打开前的焦点位置：关闭后还回去，键盘用户不会「丢失当前位置」。 */
let lastFocused: HTMLElement | null = null;

watch(
  () => dialogState.open,
  async (open) => {
    if (!open) {
      lastFocused?.focus?.();
      lastFocused = null;
      return;
    }
    lastFocused = document.activeElement as HTMLElement | null;
    await nextTick();
    if (dialogState.kind === "prompt") {
      input.value?.focus();
      input.value?.select();
    } else {
      confirmButton.value?.focus();
    }
  },
);

function cancel() {
  settleDialog(null);
}

function accept() {
  if (dialogState.kind === "prompt") {
    settleDialog(dialogState.value.trim() || null);
    return;
  }
  settleDialog(true);
}

// 非 prompt 对话框没有输入框，Esc/Enter 需要在文档级监听；Tab 也要限制在弹层内。
function onKeydown(event: KeyboardEvent) {
  if (!dialogState.open) return;
  if (trapTab(dialogRoot.value, event)) return;
  if (event.key === "Escape") {
    event.preventDefault();
    cancel();
  } else if (event.key === "Enter" && dialogState.kind !== "prompt") {
    event.preventDefault();
    accept();
  }
}

onMounted(() => document.addEventListener("keydown", onKeydown));
onUnmounted(() => document.removeEventListener("keydown", onKeydown));
</script>

<template>
  <transition name="dialog">
    <div v-if="dialogState.open" class="dialog-overlay" @click.self="cancel">
      <div
        ref="dialogRoot"
        class="dialog card"
        role="dialog"
        aria-modal="true"
        tabindex="-1"
        :aria-label="dialogState.title"
      >
        <h2>{{ dialogState.title }}</h2>
        <p class="dialog-message">{{ dialogState.message }}</p>
        <input
          v-if="dialogState.kind === 'prompt'"
          ref="input"
          v-model="dialogState.value"
          class="dialog-input"
          :placeholder="dialogState.placeholder"
          @keydown.enter.prevent="accept"
          @keydown.esc.prevent="cancel"
        />
        <div class="dialog-actions">
          <button class="secondary-button" @click="cancel">{{ dialogState.cancelLabel }}</button>
          <button
            ref="confirmButton"
            :class="dialogState.danger ? 'danger-button' : 'primary-button'"
            @click="accept"
          >
            {{ dialogState.confirmLabel }}
          </button>
        </div>
      </div>
    </div>
  </transition>
</template>
