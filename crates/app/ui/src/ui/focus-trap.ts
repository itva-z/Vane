// 弹层的键盘可达性工具（实施方案 §5.3 迭代 1-6）：
// 打开时把 Tab 限制在弹层内，关闭后把焦点还给触发它的元素。
// 不引入第三方依赖：只需要「可聚焦元素」和「循环 Tab」两件小事。

const FOCUSABLE_SELECTOR = [
  "a[href]",
  "button:not([disabled])",
  "input:not([disabled])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  '[tabindex]:not([tabindex="-1"])',
].join(",");

/** 容器内当前可聚焦的元素（过滤掉隐藏的）。 */
export function focusables(root: HTMLElement): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
    (el) => el.offsetWidth > 0 || el.offsetHeight > 0 || el === document.activeElement,
  );
}

/**
 * 在容器内循环 Tab。返回 true 表示事件已被处理，调用方不必再处理。
 * `root` 为空（弹层未挂载）时什么都不做。
 */
export function trapTab(root: HTMLElement | null | undefined, event: KeyboardEvent): boolean {
  if (!root || event.key !== "Tab") return false;
  const items = focusables(root);
  if (items.length === 0) {
    event.preventDefault();
    root.focus();
    return true;
  }
  const first = items[0];
  const last = items[items.length - 1];
  const active = document.activeElement as HTMLElement | null;
  const inside = active != null && root.contains(active);
  if (event.shiftKey) {
    if (!inside || active === first) {
      event.preventDefault();
      last.focus();
      return true;
    }
    return false;
  }
  if (!inside || active === last) {
    event.preventDefault();
    first.focus();
    return true;
  }
  return false;
}
