#!/usr/bin/env node
/** Vue 预览页冒烟：导航五个主视图、保存 PNG，并断言无 pageerror / console.error。 */
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "../..");
const artifactDir = process.env.VANE_E2E_ARTIFACT_DIR || path.join(repoRoot, "artifacts/e2e-windows");
const screenshotDir = path.join(artifactDir, "screenshots");
const port = Number(process.env.VANE_E2E_PORT || 4173);
const baseUrl = process.env.VANE_E2E_BASE_URL || `http://127.0.0.1:${port}/`;
const logPath = path.join(artifactDir, "playwright-ui.log");

fs.mkdirSync(screenshotDir, { recursive: true });
fs.mkdirSync(artifactDir, { recursive: true });

function log(line) {
  const text = `[playwright] ${line}`;
  console.log(text);
  fs.appendFileSync(logPath, `${text}\n`);
}

async function waitForServer(url, timeoutMs = 20000) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const res = await fetch(url);
      if (res.ok) return;
    } catch {
      // 预览服务尚未就绪
    }
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  throw new Error(`预览服务未在 ${timeoutMs}ms 内就绪: ${url}`);
}

const server = spawn(process.execPath, [path.join(here, "serve-preview.mjs")], {
  cwd: repoRoot,
  stdio: ["ignore", "pipe", "pipe"],
  env: { ...process.env, VANE_E2E_PORT: String(port) },
});
server.stdout.on("data", (chunk) => fs.appendFileSync(logPath, chunk));
server.stderr.on("data", (chunk) => fs.appendFileSync(logPath, chunk));

const consoleErrors = [];
const pageErrors = [];

try {
  await waitForServer(baseUrl);
  const browser = await chromium.launch({ headless: true });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  page.on("pageerror", (error) => {
    pageErrors.push(String(error));
  });
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(msg.text());
  });

  await page.goto(baseUrl, { waitUntil: "networkidle" });
  await page.getByRole("heading", { name: "连接总览" }).waitFor({ timeout: 15000 });
  await page.screenshot({ path: path.join(screenshotDir, "01-home.png"), fullPage: true });
  log("首页已渲染");

  const tabs = [
    ["节点线路", "02-nodes.png"],
    ["订阅管理", "03-subs.png"],
    ["网络诊断", "04-diagnostics.png"],
    ["偏好设置", "05-settings.png"],
    ["概览首页", "06-home-return.png"],
  ];
  for (const [label, file] of tabs) {
    await page.getByRole("button", { name: label }).click();
    await page.locator(".topbar-title strong", { hasText: label }).waitFor({ timeout: 10000 });
    await page.screenshot({ path: path.join(screenshotDir, file), fullPage: true });
    log(`已打开 ${label}`);
  }

  await page.getByRole("button", { name: /切换主题/ }).click();
  await page.screenshot({ path: path.join(screenshotDir, "07-theme-toggle.png"), fullPage: true });
  log("主题切换完成");

  await browser.close();

  const unexpectedConsole = consoleErrors.filter(
    (text) => !/favicon\.ico/i.test(text) && !/Download the React DevTools/i.test(text),
  );
  if (pageErrors.length || unexpectedConsole.length) {
    const report = [
      "pageerror:",
      ...pageErrors,
      "console.error:",
      ...unexpectedConsole,
    ].join("\n");
    fs.writeFileSync(path.join(artifactDir, "playwright-errors.txt"), report);
    throw new Error(`前端出现未捕获错误:\n${report}`);
  }
  log("无未捕获 pageerror / console.error");
} finally {
  server.kill("SIGTERM");
}
