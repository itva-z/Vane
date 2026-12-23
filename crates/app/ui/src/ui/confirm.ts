// 应用内确认框：替代 window.confirm / window.prompt（WebView 里体验差且样式不可控）。
import { reactive } from "vue";

export interface ConfirmOptions {
  title: string;
  message: string;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
}

export interface PromptOptions extends ConfirmOptions {
  placeholder?: string;
  defaultValue?: string;
}

interface DialogState {
  open: boolean;
  kind: "confirm" | "prompt";
  title: string;
  message: string;
  confirmLabel: string;
  cancelLabel: string;
  danger: boolean;
  placeholder: string;
  value: string;
}

export const dialogState = reactive<DialogState>({
  open: false,
  kind: "confirm",
  title: "",
  message: "",
  confirmLabel: "确定",
  cancelLabel: "取消",
  danger: false,
  placeholder: "",
  value: "",
});

let resolver: ((value: boolean | string | null) => void) | null = null;

function open(kind: "confirm" | "prompt", options: ConfirmOptions | PromptOptions) {
  if (resolver) resolver(null);
  dialogState.open = true;
  dialogState.kind = kind;
  dialogState.title = options.title;
  dialogState.message = options.message;
  dialogState.confirmLabel = options.confirmLabel ?? "确定";
  dialogState.cancelLabel = options.cancelLabel ?? "取消";
  dialogState.danger = options.danger ?? false;
  dialogState.placeholder = (options as PromptOptions).placeholder ?? "";
  dialogState.value = (options as PromptOptions).defaultValue ?? "";
  return new Promise<boolean | string | null>((resolve) => { resolver = resolve; });
}

export function confirmDialog(options: ConfirmOptions): Promise<boolean> {
  return open("confirm", options).then((value) => value === true);
}

export function promptDialog(options: PromptOptions): Promise<string | null> {
  return open("prompt", options).then((value) => (typeof value === "string" ? value : null));
}

export function settleDialog(value: boolean | string | null) {
  dialogState.open = false;
  const resolve = resolver;
  resolver = null;
  resolve?.(value);
}
