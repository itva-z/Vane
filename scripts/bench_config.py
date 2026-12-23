#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
配置项 A/B 调优测试（真机，不改应用代码）。

固定同一节点，只改配置项，量出每个配置对 linux.do / Google / YouTube / X 的影响。
用 mihomo 热重载（PUT /configs?force=true）切换配置，避免进程重启噪声。

用法：
  python scripts/bench_config.py [--runs 4]
"""
import argparse
import copy
import json
import os
import statistics
import subprocess
import sys
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BASE_NODE_CFG = os.path.join(ROOT, "target", "ab-base-node.json")
MIHOMO = os.path.join(ROOT, "kernels", "mihomo.exe")
GEODIR = os.path.join(ROOT, "kernels")
CTRL = "127.0.0.1:18993"
SOCKS = "127.0.0.1:18992"
SECRET = "bench-secret"

UA = ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
      "(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")

TARGETS = [
    ("linux.do", "https://linux.do/", "论坛，需稳定"),
    ("Google-204", "https://www.google.com/generate_204", "纯延迟"),
    ("YouTube", "https://www.youtube.com/", "视频，需高吞吐"),
    ("X", "https://x.com/", "社媒，需稳定"),
]


# ─── 基线配置（对齐应用的 smart 模式当前值）────────────────────────────────
def baseline_cfg(base):
    """基线 = 应用 smart 模式当前的调优项。"""
    c = copy.deepcopy(base)
    # 网络调优（apply_smart_tuning 当前输出）
    c["unified-delay"] = True
    c["tcp-concurrent"] = True
    c["find-process-mode"] = "off"
    c["sniffer"] = {
        "enable": True,
        "force-dns-mapping": True,
        "parse-pure-ip": True,
        "override-destination": True,
        "sniff": {
            "HTTP": {"ports": [80, "8080-8880"], "override-destination": True},
            "TLS": {"ports": [443, 8443], "override-destination": True},
        },
    }
    # DNS（SM-4 当前输出）
    c["dns"] = {
        "enable": True,
        "ipv6": False,
        "enhanced-mode": "fake-ip",
        "fake-ip-range": "198.18.0.1/16",
        "respect-rules": True,
        "use-hosts": True,
        "default-nameserver": ["223.5.5.5", "119.29.29.29"],
        "proxy-server-nameserver": ["https://dns.alidns.com/dns-query", "tls://223.5.5.5:853"],
        "nameserver": ["https://1.1.1.1/dns-query", "tls://8.8.4.4:853"],
        "nameserver-policy": {"geosite:cn": ["https://dns.alidns.com/dns-query", "https://doh.pub/dns-query"]},
        "fallback": ["https://dns.alidns.com/dns-query", "https://doh.pub/dns-query"],
        "fallback-filter": {"ipcidr": ["240.0.0.0/4"], "geoip": True, "geoip-code": "CN"},
    }
    return c


# ─── 配置变体：每项只改一个维度 ─────────────────────────────────────────
def variants(base):
    V = {}

    def add(name, desc, fn):
        c = baseline_cfg(base)
        fn(c)
        V[name] = (desc, c)

    # --- DNS ---
    add("dns.redir-host", "DNS enhanced-mode=redir-host（真实IP，建连多一次解析）",
        lambda c: c["dns"].update({"enhanced-mode": "redir-host", "fake-ip-range": None}))
    add("dns.domestic-ns", "nameserver 改国内 DoH（解析快但泄漏风险）",
        lambda c: c["dns"].update({"nameserver": ["https://dns.alidns.com/dns-query", "https://doh.pub/dns-query"]}))
    add("dns.plain-ns", "nameserver 改纯 UDP DNS（无 DoH/TLS 握手开销）",
        lambda c: c["dns"].update({"nameserver": ["223.5.5.5", "119.29.29.29"]}))
    add("dns.no-fallback", "去掉 fallback（少一次回退解析）",
        lambda c: c["dns"].pop("fallback", None) or c["dns"].pop("fallback-filter", None))
    add("dns.respect-off", "respect-rules=false（DNS 不走规则，可能更快）",
        lambda c: c["dns"].update({"respect-rules": False}))
    add("dns.no-proxy-ns", "去掉 proxy-server-nameserver（节点域名走默认解析）",
        lambda c: c["dns"].pop("proxy-server-nameserver", None))

    # --- 网络 ---
    add("net.no-tcp-concurrent", "tcp-concurrent=false（串行建连）",
        lambda c: c.update({"tcp-concurrent": False}))
    add("net.no-unified-delay", "unified-delay=false",
        lambda c: c.update({"unified-delay": False}))
    add("net.find-process-fast", "find-process-mode=fast（进程扫描）",
        lambda c: c.update({"find-process-mode": "fast"}))
    add("net.keepalive-15", "keep-alive-interval=15s（默认30s，更积极保活）",
        lambda c: c.update({"keep-alive-interval": 15, "keep-alive-idle": 15}))
    add("net.tcp-fast-open", "tcp-fast-open=true（TFO 减少握手往返）",
        lambda c: c.update({"tcp-fast-open": True}))
    add("net.sniffer-off", "sniffer.enable=false（关掉流量嗅探）",
        lambda c: c["sniffer"].update({"enable": False, "override-destination": False}))

    # --- 规则 ---
    def no_quic(c):
        c["rules"] = ["MATCH,PROXY"]
    add("rule.quic-allow", "允许 QUIC（去掉 UDP443 REJECT，YouTube 可能走 HTTP/3）", no_quic)

    def quic_reject(c):
        c["rules"] = ["AND,((NETWORK,UDP),(DST-PORT,443)),REJECT", "MATCH,PROXY"]
    add("rule.quic-reject", "显式 QUIC REJECT（基线默认，YouTube 强制 TCP+TLS）", quic_reject)

    return V


# ─── 测量 ──────────────────────────────────────────────────────────────
def curl_once(url, socks, timeout=25):
    fmt = ("%{time_namelookup} %{time_connect} %{time_appconnect} "
           "%{time_starttransfer} %{time_total} %{http_code} %{size_download} %{speed_download}")
    try:
        p = subprocess.run(
            ["curl", "-s", "-o", "NUL", "-x", f"socks5h://{socks}",
             "-m", str(timeout), "-A", UA, "-L", "-w", fmt, url],
            capture_output=True, text=True, timeout=timeout + 5,
        )
        parts = p.stdout.split()
        if len(parts) < 8:
            return None
        code = int(parts[5])
        return {
            "ttfb": float(parts[3]), "total": float(parts[4]),
            "code": code, "size": int(float(parts[6])), "speed": float(parts[7]),
            "ok": 0 < code < 500, "clean": 200 <= code < 400,
        }
    except Exception:
        return None


def measure(runs):
    out = {}
    for tname, turl, _ in TARGETS:
        samples = []
        for _ in range(runs):
            m = curl_once(turl, SOCKS)
            if m:
                samples.append(m)
            time.sleep(0.15)
        if samples:
            ok = sum(1 for s in samples if s["ok"])
            clean = sum(1 for s in samples if s["clean"])
            speeds = [s["speed"] for s in samples if s["speed"] > 0]
            out[tname] = {
                "ok_rate": ok / len(samples),
                "clean_rate": clean / len(samples),
                "ttfb": statistics.median([s["ttfb"] for s in samples]),
                "total": statistics.median([s["total"] for s in samples]),
                "speed": statistics.median(speeds) if speeds else 0,
                "jitter": statistics.pstdev([s["total"] for s in samples]) if len(samples) > 1 else 0,
                "codes": [s["code"] for s in samples],
            }
        else:
            out[tname] = {"ok_rate": 0, "clean_rate": 0, "ttfb": 999, "total": 999,
                          "speed": 0, "jitter": 999, "codes": []}
    return out


def ctrl_req(path, method="GET", body=None):
    req = urllib.request.Request(
        f"http://{CTRL}{path}",
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {SECRET}"},
        method=method,
    )
    try:
        with urllib.request.urlopen(req, timeout=8) as r:
            raw = r.read().decode()
            return json.loads(raw) if raw else {}
    except Exception as e:
        return {"error": str(e)}


def hot_reload(cfg_dict):
    """热重载配置（PUT /configs?force=true）。payload 是配置 JSON 字符串。"""
    payload = json.dumps(cfg_dict, ensure_ascii=False)
    r = ctrl_req("/configs?force=true", "PUT", {"payload": payload, "path": "", "force": True})
    return "error" not in r


def start_mihomo(cfg_path):
    proc = subprocess.Popen([MIHOMO, "-d", GEODIR, "-f", cfg_path],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(30):
        time.sleep(0.5)
        r = ctrl_req("/version")
        if isinstance(r, dict) and "error" not in r and r.get("version"):
            return proc
    proc.kill()
    raise RuntimeError("mihomo 未能就绪")


def score(stats):
    if not stats:
        return 9999
    s = []
    for tname, _, _ in TARGETS:
        d = stats.get(tname)
        if not d or d["ttfb"] >= 900:
            s.append(999)
            continue
        v = d["ttfb"] + d["jitter"] * 1.5
        if tname == "YouTube" and d["speed"] > 0:
            v -= min(d["speed"] / 200000.0, 2.0)
        v -= d.get("clean_rate", 0) * 0.3
        s.append(v)
    return statistics.mean(s)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=4)
    args = ap.parse_args()

    if not os.path.exists(BASE_NODE_CFG):
        sys.exit(f"缺少 {BASE_NODE_CFG}")
    base = json.load(open(BASE_NODE_CFG, encoding="utf-8"))

    # 写基线配置到磁盘并起内核
    base_cfg = baseline_cfg(base)
    base_path = os.path.join(ROOT, "target", "ab-current.json")
    json.dump(base_cfg, open(base_path, "w", encoding="utf-8"), ensure_ascii=False)
    proc = start_mihomo(base_path)
    print(f"临时内核 PID {proc.pid}  SOCKS {SOCKS}  控制器 {CTRL}")
    print(f"测试节点: {base['proxies'][0]['name']}\n")

    try:
        # 基线
        print("=== 基线（应用 smart 模式当前调优）===")
        time.sleep(0.8)
        baseline = measure(args.runs)
        results = {"__baseline__": ("应用当前配置（smart）", baseline)}

        # 变体
        V = variants(base)
        for i, (name, (desc, cfg)) in enumerate(V.items(), 1):
            print(f"\n[{i}/{len(V)}] {name}: {desc}", flush=True)
            if not hot_reload(cfg):
                print("    热重载失败，跳过")
                continue
            time.sleep(0.6)  # 让配置生效
            # 预热一次（清 DNS 缓存/连接池影响）
            curl_once(TARGETS[1][1], SOCKS)
            st = measure(args.runs)
            results[name] = (desc, st)
            b = baseline
            deltas = []
            for tname, _, _ in TARGETS:
                d, bb = st.get(tname, {}), b.get(tname, {})
                if d and bb and d["ttfb"] < 900 and bb["ttfb"] < 900:
                    delta = (d["ttfb"] - bb["ttfb"]) * 1000
                    sp_delta = (d["speed"] - bb["speed"]) / 1024
                    deltas.append(f"{tname} TTFB{delta:+.0f}ms 速度{sp_delta:+.0f}KB/s")
            print("    " + " | ".join(deltas))

        # 报告
        print("\n" + "=" * 88)
        print("配置项 A/B 对比（基准节点固定；TTFB/速度为中位数；Δ 相对基线）")
        print("=" * 88)
        scored = sorted(((score(v[1]), k, v) for k, v in results.items()),
                        key=lambda x: x[0])
        for sc, name, (desc, st) in scored:
            tag = "基线" if name == "__baseline__" else "     "
            print(f"\n  {tag} {sc:7.3f}  {name}")
            print(f"          {desc}")
            for tname, _, _ in TARGETS:
                d = st.get(tname, {})
                b = baseline.get(tname, {})
                if not d:
                    continue
                ttfb = d["ttfb"] * 1000
                bttfb = b["ttfb"] * 1000
                delta = ttfb - bttfb
                sp = d["speed"] / 1024
                bsp = b["speed"] / 1024
                sign = "+" if delta >= 0 else ""
                print(f"          {tname:12s} TTFB {ttfb:5.0f}ms ({sign}{delta:.0f})  "
                      f"速度 {sp:6.0f}KB/s ({sign}{sp-bsp:.0f})  "
                      f"内容{d.get('clean_rate',0)*100:3.0f}%  抖动{d['jitter']*1000:4.0f}ms")

        out = os.path.join(ROOT, "target", "bench-config-report.json")
        json.dump({k: {"desc": v[0], "stats": v[1]} for k, v in results.items()},
                  open(out, "w", encoding="utf-8"), ensure_ascii=False, indent=2)
        print(f"\n详细数据 → {out}")
    finally:
        proc.kill()
        print("临时内核已停止")


if __name__ == "__main__":
    main()
