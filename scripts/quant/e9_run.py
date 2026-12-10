#!/usr/bin/env python3
# ============================================================================
# scripts/quant/e9_run.py —— E9「多源是否最快者通吃」的实验驱动 + 归集
#
# 它做四件事，缺一步数就不可信：
#   1) 造 256 MiB 静态文件（NTFS 稀疏，读出来是 0；避免把磁盘带宽混进源端曲线）
#   2) 起三个 rangeserv_tb.py：同文件、同内容、**每源聚合**限速 3:1:1
#   3) **标定**：先确认限速真的是聚合的（同一源并发 2 条不会变成 2 倍速），
#      标定不过就直接失败退出 —— 限速口径错了，后面所有份额都没有意义
#   4) 跑 mc-downloader fetch（三源 = url + 2 个 --mirror），归集成 CSV
#
# 口径（先写下来，测完不改）：
#   - 份额 = 该源 `ev=done|broken` 的 sum(sent) / 三源总和；片数 = 该源 body 请求条数
#   - 在飞峰值 = 该源同时"正在发响应体"的请求数的最大值（不是 keep-alive 连接数）
#   - 总吞吐 = 文件字节 / 客户端墙钟（含建连、校验、落盘，即用户感知的吞吐）
#   - 标定与 HEAD 一律不计入份额（HEAD 无 body；标定落在 ev=calib_* 标记之外）
#
# 用法：
#   python3 e9_run.py --file <256MiB文件> --out-csv raw/e9b-source-share-20261211.csv
#                     [--exe PATH] [--source-share auto|off] [--calib-only]
#                     [--port-base 18901] [--logdir raw/e9b-logs-20261211]
# ============================================================================

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import threading
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
DEFAULT_EXE = os.path.join(ROOT, "target", "release", "mc-downloader.exe")
SERV = os.path.join(HERE, "rangeserv_tb.py")

MiB = 1024 * 1024
FILE_SIZE = 256 * MiB
# 3:1:1。**聚合**（每源一条时间轴），不是每连接
CAPS = [("A", 3 * MiB), ("B", 1 * MiB), ("C", 1 * MiB)]


def ensure_file(path):
    if os.path.exists(path) and os.path.getsize(path) == FILE_SIZE:
        return
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.truncate(FILE_SIZE)          # NTFS 稀疏文件：读出来全是 0，读盘几乎不花时间
    print(f"[*] 造文件 {path} = {FILE_SIZE} 字节（稀疏）")


def wait_port(port, timeout=15.0):
    t0 = time.time()
    while time.time() - t0 < timeout:
        with socket.socket() as s:
            s.settimeout(0.3)
            if s.connect_ex(("127.0.0.1", port)) == 0:
                return True
        time.sleep(0.1)
    return False


def get_bytes(url, nbytes):
    """取前 nbytes 字节，返回 (字节数, 秒)。"""
    req = urllib.request.Request(url, headers={"Range": f"bytes=0-{nbytes - 1}"})
    t0 = time.time()
    with urllib.request.urlopen(req, timeout=120) as r:
        got = 0
        while True:
            b = r.read(65536)
            if not b:
                break
            got += len(b)
            if got >= nbytes:
                break
    return got, time.time() - t0


def calibrate(ports):
    """关键一步：证明限速是**聚合**的，而且三源确实是 3:1:1。"""
    print("[*] 标定：单请求 4 MiB")
    results = {}
    for tag, port in ports.items():
        got, secs = get_bytes(f"http://127.0.0.1:{port}/e9.bin", 4 * MiB)
        bps = got / secs
        results[f"single_{tag}"] = {"bytes": got, "secs": round(secs, 3), "bps": int(bps)}
        print(f"    {tag}: {got} 字节 / {secs:.2f}s = {bps / MiB:.2f} MiB/s")

    print("[*] 标定：同一源 A 并发 2 × 4 MiB（若按连接限速 ⇒ 仍是 ~3 MiB/s 总；"
          "若按聚合 ⇒ 也 ~3 MiB/s 总；区分点在单条连接速率减半）")
    out = {}

    def worker(k):
        got, secs = get_bytes(f"http://127.0.0.1:{ports['A']}/e9.bin", 4 * MiB)
        out[k] = (got, secs, got / secs)

    t0 = time.time()
    ths = [threading.Thread(target=worker, args=(i,)) for i in range(2)]
    [t.start() for t in ths]
    [t.join() for t in ths]
    wall = time.time() - t0
    agg = sum(v[0] for v in out.values()) / wall
    results["conc_A"] = {
        "per_conn_bps": [int(v[2]) for v in out.values()],
        "aggregate_bps": int(agg),
        "wall_secs": round(wall, 3),
    }
    for k, v in out.items():
        print(f"    A#{k}: {v[0]} 字节 / {v[1]:.2f}s = {v[2] / MiB:.2f} MiB/s")
    print(f"    A 聚合 {agg / MiB:.2f} MiB/s，墙钟 {wall:.2f}s")

    # 判据：8 MiB 总量，聚合 3 MiB/s ⇒ 墙钟 ≈ 2.7s；按连接则 ≈ 1.3s
    ok = abs(agg - 3 * MiB) / (3 * MiB) < 0.20
    # 3:1:1 判据：A 单请求 ≥ 2.5 MiB/s，B/C ≤ 1.2 MiB/s（±20%）
    a_bps = results["single_A"]["bps"]
    ok = ok and a_bps > 2.4 * MiB and all(results[f"single_{t}"]["bps"] < 1.25 * MiB for t in "BC")
    print(f"[*] 标定{'通过' if ok else '**失败**'}：聚合速率 {agg / MiB:.2f} MiB/s"
          f"（期望 ~3），A 单请求 {a_bps / MiB:.2f}（期望 ~3）")
    return ok, results


def parse_log(path, tag):
    """把一份 server 日志归集成该源的量。"""
    pieces = 0
    sent = 0
    inflight_series = []
    req_secs = []
    peak = 0
    open_reqs = set()
    with open(path, "r", encoding="utf-8", errors="replace") as f:
        for line in f:
            if "ev=sample" in line:
                kv = dict(p.split("=", 1) for p in line.split() if "=" in p)
                try:
                    inflight_series.append((float(kv.get("t", "0")), int(kv.get("inflight", "0"))))
                except ValueError:
                    pass
                continue
            kv = dict(p.split("=", 1) for p in line.split() if "=" in p)
            ev = kv.get("ev")
            if ev == "req":
                pieces += 1
                open_reqs.add(kv.get("tid"))
                peak = max(peak, int(kv.get("inflight", "0")))
            elif ev in ("done", "broken"):
                sent += int(kv.get("sent", "0"))
                open_reqs.discard(kv.get("tid"))
                peak = max(peak, int(kv.get("inflight", "0")))
                try:
                    req_secs.append(float(kv.get("secs", "0")))
                except ValueError:
                    pass
            elif ev == "peak":
                peak = max(peak, int(kv.get("inflight", "0")))
    mean_inflight = 0.0
    if inflight_series:
        mean_inflight = sum(v for _, v in inflight_series) / len(inflight_series)
    return {
        "tag": tag,
        "pieces": pieces,
        "bytes": sent,
        "inflight_peak": max(peak, max((v for _, v in inflight_series), default=0)),
        "inflight_mean": round(mean_inflight, 3),
        "mean_req_secs": round(sum(req_secs) / len(req_secs), 3) if req_secs else 0.0,
        "open_at_end": len(open_reqs),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--file", default=os.path.join(os.environ.get("TEMP", "/tmp"), "e9", "e9.bin"))
    ap.add_argument("--out-csv", default=os.path.join(HERE, "raw", "e9b-source-share-20261211.csv"))
    ap.add_argument("--logdir", default=os.path.join(HERE, "raw", "e9b-logs-20261211"))
    ap.add_argument("--exe", default=os.environ.get("MC_DOWNLOADER_EXE", DEFAULT_EXE))
    ap.add_argument("--source-share", choices=("auto", "off"), default="auto")
    ap.add_argument("--port-base", type=int, default=18901)
    ap.add_argument("--calib-only", action="store_true")
    ap.add_argument("--skip-calib", action="store_true")
    ap.add_argument("--timeout", type=float, default=300.0)
    a = ap.parse_args()

    ensure_file(a.file)
    os.makedirs(a.logdir, exist_ok=True)
    os.makedirs(os.path.dirname(a.out_csv), exist_ok=True)

    ports = {tag: a.port_base + i for i, (tag, _) in enumerate(CAPS)}
    logs = {tag: os.path.join(a.logdir, f"src{tag}.log") for tag, _ in CAPS}
    for p in logs.values():
        if os.path.exists(p):
            os.remove(p)

    procs = {}
    try:
        for tag, cap in CAPS:
            cmd = [sys.executable, SERV, "--file", a.file, "--port", str(ports[tag]),
                   "--rate", str(int(cap)), "--log", logs[tag], "--tag", tag]
            procs[tag] = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                          text=True)
            print(f"[*] 起源 {tag}: port={ports[tag]} rate={cap // MiB} MiB/s")
        for tag, p in procs.items():
            line = p.stdout.readline().strip()
            print(f"    {tag}: {line}")
            if not line.startswith("READY"):
                raise SystemExit(f"源 {tag} 没起来：{line}")
            if not wait_port(ports[tag]):
                raise SystemExit(f"源 {tag} 端口 {ports[tag]} 不通")

        print("[*] 标定阶段：日志打标记（标定请求不计入份额）")
        for p in logs.values():
            with open(p, "a", encoding="utf-8") as f:
                f.write(f"{time.time():.6f} ev=calib_begin tag=x\n")
        ok, calib = calibrate(ports)
        for p in logs.values():
            with open(p, "a", encoding="utf-8") as f:
                f.write(f"{time.time():.6f} ev=calib_end tag=x\n")
        if not ok and not a.skip_calib:
            print("[!] 标定失败 ⇒ 限速口径不对，停下来（后面份额无意义）")
            raise SystemExit(3)
        if a.calib_only:
            print("[*] --calib-only：到此为止")
            return

        # ---- 正式运行 ----
        outdir = os.path.join(os.path.dirname(a.file), "out")
        shutil.rmtree(outdir, ignore_errors=True)
        os.makedirs(outdir, exist_ok=True)
        cmd = [a.exe, "fetch", f"http://127.0.0.1:{ports['A']}/e9.bin",
               "--mirror", f"http://127.0.0.1:{ports['B']}/e9.bin",
               "--mirror", f"http://127.0.0.1:{ports['C']}/e9.bin",
               "--piece-conns", "8",
               "--source-share", a.source_share,
               "--size", str(FILE_SIZE),
               "-d", outdir]
        print(f"[*] 跑：{' '.join(cmd)}")
        t0 = time.time()
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=a.timeout)
        wall = time.time() - t0
        # 完整保存客户端输出：归集只看 CSV，但排障需要逐次 pick 的 trace。
        with open(os.path.join(a.logdir, "client.out"), "w", encoding="utf-8") as f:
            f.write(r.stdout)
        with open(os.path.join(a.logdir, "client.err"), "w", encoding="utf-8") as f:
            f.write(r.stderr)
        print(f"[*] 退出码 {r.returncode}，墙钟 {wall:.2f}s")
        print("---- stdout ----")
        print(r.stdout[-4000:])
        print("---- stderr ----")
        print(r.stderr[-2000:])
        dst = os.path.join(outdir, "e9.bin")
        got = os.path.getsize(dst) if os.path.exists(dst) else -1
        print(f"[*] 落地 {dst} = {got} 字节")

        for p in procs.values():
            p.terminate()
        for p in procs.values():
            try:
                p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                p.kill()

        # ---- 归集 ----
        def segment(path):
            """只取 calib_end 之后的部分（正式运行）。"""
            rows, inside = [], False
            with open(path, "r", encoding="utf-8", errors="replace") as f:
                for line in f:
                    if "ev=calib_begin" in line:
                        inside = True
                    elif "ev=calib_end" in line:
                        inside = False
                    elif not inside:
                        rows.append(line)
            return rows

        totals = {"pieces": 0, "bytes": 0}
        per = []
        for tag, cap in CAPS:
            rows = segment(logs[tag])
            tmp = logs[tag] + ".run"
            with open(tmp, "w", encoding="utf-8") as f:
                f.writelines(rows)
            st = parse_log(tmp, tag)
            st["cap_bps"] = cap
            st["port"] = ports[tag]
            per.append(st)
            totals["pieces"] += st["pieces"]
            totals["bytes"] += st["bytes"]

        total = totals["bytes"] or 1
        agg_bps = total / wall if wall > 0 else 0
        lines = ["run_id,source,port,cap_bps,cap_mib_s,pieces,bytes,share_pct,"
                 "inflight_peak,inflight_mean,mean_req_secs,throughput_bps,wall_secs,client_exit,dst_bytes"]
        run_id = time.strftime("%Y%m%d-%H%M%S")
        for st in per:
            lines.append(",".join(str(x) for x in [
                run_id, st["tag"], st["port"], st["cap_bps"], round(st["cap_bps"] / MiB, 2),
                st["pieces"], st["bytes"], round(100.0 * st["bytes"] / total, 2),
                st["inflight_peak"], st["inflight_mean"], st["mean_req_secs"],
                int(agg_bps), round(wall, 2), r.returncode, got,
            ]))
        lines.append(",".join(str(x) for x in [
            run_id, "TOTAL", "-", sum(c for _, c in CAPS), "-", totals["pieces"],
            totals["bytes"], 100.0, "-", "-", "-", int(agg_bps), round(wall, 2),
            r.returncode, got,
        ]))
        with open(a.out_csv, "w", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")
        print(f"[*] CSV → {a.out_csv}")
        print("\n".join(lines))
        with open(os.path.join(a.logdir, "calib.json"), "w", encoding="utf-8") as f:
            json.dump(calib, f, ensure_ascii=False, indent=2)
    finally:
        for p in procs.values():
            if p.poll() is None:
                p.terminate()


if __name__ == "__main__":
    main()
