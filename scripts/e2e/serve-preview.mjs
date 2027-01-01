#!/usr/bin/env node
/** 把 ui/dist 与 Tauri mock 一起静态托管，供 Playwright / Bombadil 使用。 */
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "../..");
const distDir = path.join(repoRoot, "crates/app/ui/dist");
const mockPath = path.join(here, "tauri-mock.js");
const port = Number(process.env.VANE_E2E_PORT || 4173);
const host = process.env.VANE_E2E_HOST || "127.0.0.1";

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
  ".json": "application/json",
  ".woff2": "font/woff2",
  ".map": "application/json",
};

function send(res, status, body, headers = {}) {
  res.writeHead(status, headers);
  res.end(body);
}

function injectMock(html) {
  const tag = '<script src="/__e2e_tauri_mock.js"></script>';
  if (html.includes(tag)) return html;
  if (html.includes("<head>")) return html.replace("<head>", `<head>\n    ${tag}`);
  return `${tag}\n${html}`;
}

if (!fs.existsSync(path.join(distDir, "index.html"))) {
  console.error(`缺少前端产物 ${distDir}/index.html，请先 npm --prefix crates/app/ui run build`);
  process.exit(1);
}

const server = http.createServer((req, res) => {
  const url = new URL(req.url || "/", `http://${host}:${port}`);
  if (url.pathname === "/__e2e_tauri_mock.js") {
    send(res, 200, fs.readFileSync(mockPath), { "content-type": MIME[".js"] });
    return;
  }
  if (url.pathname === "/favicon.ico") {
    send(res, 204, "");
    return;
  }
  let relative = decodeURIComponent(url.pathname);
  if (relative === "/") relative = "/index.html";
  const filePath = path.normalize(path.join(distDir, relative));
  if (!filePath.startsWith(distDir)) {
    send(res, 403, "forbidden");
    return;
  }
  if (!fs.existsSync(filePath) || fs.statSync(filePath).isDirectory()) {
    const index = injectMock(fs.readFileSync(path.join(distDir, "index.html"), "utf8"));
    send(res, 200, index, { "content-type": MIME[".html"] });
    return;
  }
  if (filePath.endsWith("index.html")) {
    send(res, 200, injectMock(fs.readFileSync(filePath, "utf8")), { "content-type": MIME[".html"] });
    return;
  }
  const ext = path.extname(filePath);
  send(res, 200, fs.readFileSync(filePath), { "content-type": MIME[ext] || "application/octet-stream" });
});

server.listen(port, host, () => {
  console.log(`Vane UI preview http://${host}:${port}/`);
});
