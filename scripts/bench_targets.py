#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
代理节点性能基准测试（真机，不改应用代码）。
针对 linux.do / Google / YouTube / X 找最稳最快的节点与配置。

两阶段：
  阶段1：用控制器 delay 接口对全部节点测 TCP/出口延迟 → 筛出 Top N
  阶段2：对 Top N 逐节点 curl 四目标，测 TTFB/总耗时/吞吐/成功率/抖动

依赖：target/bench-nodes.json（由 cargo test -p vane-storage --test bench_dump 生成）
      kernels/mihomo.exe（真内核）

用法：
  python scripts/bench_targets.py [--top 25] [--runs 3] [--restore]
"""
import argparse
import json
import os
import re
import statistics
import subprocess
import sys
import time
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CFG = os.path.join(ROOT, "target", "bench-nodes.json")
MIHOMO = os.path.join(ROOT, "kernels", "mihomo.exe")
GEODIR = os.path.join(ROOT, "kernels")
BENCH_SECRET = "bench-secret"
BENCH_CTRL = "127.0.0.1:18991"
BENCH_SOCKS = "127.0.0.1:18990"

# 四个目标站点：(名字, URL, 权重说明)
TARGETS = [
    ("linux.do", "https://linux.do/", "论坛，需稳定"),
    ("Google-204", "https://www.google.com/generate_204", "纯延迟"),
    ("YouTube", "https://www.youtube.com/", "视频，需高吞吐"),
    ("X", "https://x.com/", "社媒，需稳定"),
]

# 完整浏览器 UA：简版 UA 会被 YouTube 等回小页面，测不出真实吞吐
UA = ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
      "(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")


def ctrl(path, method="GET", body=None):
    url = f"http://{BENCH_CTRL}{path}"
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode() if body else None,
        headers={"Authorization": f"Bearer {BENCH_SECRET}"},
        method=method,
    )
    try:
        with urllib.request.urlopen(req, timeout=8) as r:
            raw = r.read().decode()
            return json.loads(raw) if raw else {}
    except Exception as e:
        return {"error": str(e)}


def start_mihomo():
    """起临时内核，返回 Popen。"""
    proc = subprocess.Popen(
        [MIHOMO, "-d", GEODIR, "-f", CFG],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    # 等就绪（注意：成功时 ctrl 返回 {}，不能用 truthy 判断）
    for _ in range(30):
        time.sleep(0.5)
        r = ctrl("/version")
        if isinstance(r, dict) and "error" not in r and r.get("version"):
            return proc
    proc.kill()
    raise RuntimeError("临时 mihomo 未能就绪")


def curl_once(url, socks, timeout=20):
    """一次 curl 测量，返回指标字典。
    ok 判据：连接可达即算成功（含 403 —— Cloudflare 反爬挑战页证明连接是通的），
    真正的不可达是 5xx/000/超时。code 单独记录，用于统计哪些节点 IP 不被拦。
    """
    fmt = "%{time_namelookup} %{time_connect} %{time_appconnect} %{time_starttransfer} %{time_total} %{http_code} %{size_download} %{speed_download}"
    try:
        p = subprocess.run(
            [
                "curl", "-s", "-o", "NUL", "-x", f"socks5h://{socks}",
                "-m", str(timeout), "-A", UA, "-L",
                "-w", fmt, url,
            ],
            capture_output=True, text=True, timeout=timeout + 5,
        )
        parts = p.stdout.split()
        if len(parts) < 8:
            return None
        code = int(parts[5])
        return {
            "dns": float(parts[0]),
            "tcp": float(parts[1]),
            "tls": float(parts[2]),
            "ttfb": float(parts[3]),
            "total": float(parts[4]),
            "code": code,
            "size": int(float(parts[6])),
            "speed": float(parts[7]),
            # 连接可达（含 403 反爬）；5xx/000 视为不可达
            "ok": 0 < code < 500,
            # 内容真正加载成功（2xx/3xx）
            "clean": 200 <= code < 400,
        }
    except Exception:
        return None


def phase1_quick_latency(nodes, ctrl_port):
    """阶段1：用控制器 delay 测每个节点延迟，返回 [(latency, name)]。"""
    print(f"\n=== 阶段1：全量延迟筛选（{len(nodes)} 个节点）===")
    results = []
    for i, name in enumerate(nodes, 1):
        path = f"/proxies/{urllib.parse.quote(name)}/delay?url=http%3A%2F%2Fwww.gstatic.com%2Fgenerate_204&timeout=5000"
        r = ctrl(path)
        lat = r.get("delay") if isinstance(r, dict) else None
        if lat and lat > 0:
            results.append((lat, name))
        if i % 20 == 0 or i == len(nodes):
            print(f"  已测 {i}/{len(nodes)}，成功 {len(results)}")
    results.sort()
    return results


def phase2_detailed(names, runs):
    """阶段2：对指定节点逐目标详细测量。"""
    print(f"\n=== 阶段2：详细测量（{len(names)} 节点 × {len(TARGETS)} 目标 × {runs} 次）===")
    report = {}
    for idx, name in enumerate(names, 1):
        # 切换到该节点
        r = ctrl(f"/proxies/PROXY", "PUT", {"name": name})
        if isinstance(r, dict) and r.get("error"):
            print(f"  [{idx}/{len(names)}] {name} 切换失败: {r['error']}")
            continue
        time.sleep(0.4)  # 让组切换生效
        node_stats = {}
        for tname, turl, _ in TARGETS:
            samples = []
            for _ in range(runs):
                m = curl_once(turl, BENCH_SOCKS)
                if m:
                    samples.append(m)
                time.sleep(0.15)
            if samples:
                ok = sum(1 for s in samples if s["ok"])
                clean = sum(1 for s in samples if s["clean"])
                totals = [s["total"] for s in samples]
                ttfbs = [s["ttfb"] for s in samples]
                speeds = [s["speed"] for s in samples if s["speed"] > 0]
                codes = [s["code"] for s in samples]
                node_stats[tname] = {
                    "ok_rate": ok / len(samples),
                    "clean_rate": clean / len(samples),
                    "codes": codes,
                    "total_med": statistics.median(totals),
                    "ttfb_med": statistics.median(ttfbs),
                    "speed_med": statistics.median(speeds) if speeds else 0,
                    "jitter": statistics.pstdev(totals) if len(totals) > 1 else 0,
                    "n": len(samples),
                }
            else:
                node_stats[tname] = {"ok_rate": 0, "clean_rate": 0, "codes": [],
                                     "total_med": 999, "ttfb_med": 999,
                                     "speed_med": 0, "jitter": 999, "n": 0}
        report[name] = node_stats
        avg_ok = statistics.mean([s["ok_rate"] for s in node_stats.values()]) if node_stats else 0
        avg_ttfb = statistics.mean([s["ttfb_med"] for s in node_stats.values()]) if node_stats else 999
        print(f"  [{idx}/{len(names)}] {name}: 成功率 {avg_ok*100:.0f}%  中位TTFB {avg_ttfb*1000:.0f}ms")
    return report


def score_node(stats):
    """综合评分：越低越好。
    TTFB 主导 + 抖动惩罚 + 成功率奖励 + 吞吐奖励（YouTube 权重高）。
    403 不重罚（全节点同样被 Cloudflare 拦时不区分优劣），但 clean 率高的节点加分。
    """
    if not stats:
        return 9999
    scores = []
    for tname, _, _ in TARGETS:
        s = stats.get(tname)
        if not s or s["n"] == 0:
            scores.append(999)
            continue
        # 真不可达（5xx/超时）才重罚
        if s["ok_rate"] < 0.6:
            scores.append(500)
            continue
        base = s["ttfb_med"] + s["jitter"] * 1.5
        base *= (1.0 + (1.0 - s["ok_rate"]) * 2.0)
        # 吞吐奖励：速度越快分越低（YouTube 重点）
        if tname == "YouTube" and s["speed_med"] > 0:
            base -= min(s["speed_med"] / 200000.0, 2.0)  # 最多减 2s
        # clean 率奖励：绕过 Cloudflare 的节点更优
        base -= s.get("clean_rate", 0) * 0.3
        scores.append(base)
    return statistics.mean(scores)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--top", type=int, default=25, help="阶段2测多少个节点")
    ap.add_argument("--runs", type=int, default=3, help="每目标测量次数")
    ap.add_argument("--restore", action="store_true", help="测完恢复原节点")
    ap.add_argument("--all-detailed", action="store_true", help="跳过阶段1，全量详细测")
    args = ap.parse_args()

    if not os.path.exists(CFG):
        sys.exit(f"缺少 {CFG}，先运行: cargo test -p vane-storage --test bench_dump -- --nocapture")
    if not os.path.exists(MIHOMO):
        sys.exit(f"缺少 {MIHOMO}")

    with open(CFG, encoding="utf-8") as f:
        cfg = json.load(f)
    nodes = [p["name"] for p in cfg["proxies"]]
    print(f"节点总数: {len(nodes)}  目标: {[t[0] for t in TARGETS]}")

    proc = start_mihomo()
    print(f"临时内核已启动 (PID {proc.pid})，控制器 {BENCH_CTRL}，SOCKS {BENCH_SOCKS}")

    try:
        # 记录原始节点
        orig = ctrl("/proxies/PROXY")
        orig_node = orig.get("now") if isinstance(orig, dict) else None

        if args.all_detailed:
            top = nodes
        else:
            ranked = phase1_quick_latency(nodes, BENCH_CTRL)
            print(f"\n延迟 Top {min(args.top, len(ranked))}:")
            for lat, n in ranked[: args.top]:
                print(f"  {lat:5d}ms  {n}")
            top = [n for _, n in ranked[: args.top]]

        report = phase2_detailed(top, args.runs)

        # 评分排序
        scored = sorted(
            ((score_node(v), k, v) for k, v in report.items()),
            key=lambda x: x[0],
        )
        print("\n" + "=" * 78)
        print("综合评分 Top 15（越低越好；TTFB 主导 + 成功率 + 抖动）")
        print("=" * 78)
        for sc, name, st in scored[:15]:
            print(f"\n  {sc:6.3f}  {name}")
            for tname, _, _ in TARGETS:
                s = st.get(tname, {})
                if s:
                    codes = s.get("codes", [])
                    code_str = ",".join(str(c) for c in codes) if codes else "-"
                    print(f"        {tname:12s} 可达{s['ok_rate']*100:3.0f}%  内容{s.get('clean_rate',0)*100:3.0f}%  "
                          f"TTFB {s['ttfb_med']*1000:5.0f}ms  总 {s['total_med']*1000:5.0f}ms  "
                          f"速度 {s['speed_med']/1024:6.0f}KB/s  抖动 {s['jitter']*1000:4.0f}ms  [{code_str}]")

        # 每个目标单独 Top5
        for tname, _, note in TARGETS:
            rows = []
            for name, st in report.items():
                s = st.get(tname)
                if s and s["n"] > 0 and s["ok_rate"] >= 0.6:
                    rows.append((s["ttfb_med"], name, s))
            rows.sort()
            print(f"\n--- {tname}（{note}）Top 5 ---")
            for ttfb, name, s in rows[:5]:
                codes = s.get("codes", [])
                code_str = ",".join(str(c) for c in codes) if codes else "-"
                print(f"  TTFB {ttfb*1000:5.0f}ms  速度 {s['speed_med']/1024:6.0f}KB/s  "
                      f"内容{s.get('clean_rate',0)*100:3.0f}%  [{code_str}]  {name}")

        # 保存 JSON
        out = os.path.join(ROOT, "target", "bench-report.json")
        with open(out, "w", encoding="utf-8") as f:
            json.dump(report, f, ensure_ascii=False, indent=2)
        print(f"\n详细数据 → {out}")

        if args.restore and orig_node:
            ctrl(f"/proxies/PROXY", "PUT", {"name": orig_node})
            print(f"已恢复原节点: {orig_node}")
    finally:
        proc.kill()
        print("临时内核已停止")


if __name__ == "__main__":
    main()
