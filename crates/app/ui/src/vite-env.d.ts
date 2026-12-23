/// <reference types="vite/client" />

// `.vue` 单文件组件的模块声明。vue-tsc 自身按 SFC 解析，这里只给纯 tsc / 编辑器
// 一个可解析的兜底类型；props 与实例类型统一用 Record/unknown 表达，
// 避免 `{}`（允许任意非空值）和 `any` 把类型检查关掉。
declare module "*.vue" {
  import type { DefineComponent } from "vue";

  const component: DefineComponent<Record<string, unknown>, Record<string, unknown>, unknown>;
  export default component;
}
