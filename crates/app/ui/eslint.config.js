// ESLint 扁平配置（实施方案 §5.3 迭代 1-1）：
// 只开 error 级的两组规则——Vue 官方 essential + typescript-eslint recommended，
// 不做风格类 lint（避免与既有代码风格产生大量无意义告警）。
//
// 顺序要求：typescript-eslint 的推荐配置会把 `parser` 设为 TS 解析器且不限定文件类型，
// 因此必须放在 Vue 配置**之前**，让 `.vue` 文件的解析器仍然是 vue-eslint-parser；
// 再用 `parserOptions.parser` 把 `<script lang="ts">` 交给 TS 解析器。
import pluginVue from "eslint-plugin-vue";
import tseslint from "typescript-eslint";

export default [
  { ignores: ["dist/**", "node_modules/**"] },
  ...tseslint.configs.recommended,
  ...pluginVue.configs["flat/essential"],
  {
    files: ["**/*.vue"],
    languageOptions: {
      parserOptions: {
        parser: tseslint.parser,
        ecmaVersion: "latest",
        sourceType: "module",
      },
    },
  },
  {
    // 页面级视图（路由目标）按页面命名，不是可复用组件：
    // 强制多词命名只会得到 HomeView / NodesView 这类无信息量的后缀。
    files: ["src/views/**/*.vue"],
    rules: { "vue/multi-word-component-names": "off" },
  },
];
