#!/usr/bin/env python3
"""E9 时间线：把每源的 [req, done] 窗口摊到相对时间轴上，回答三个问题：
1) 快源 A 在什么时刻之后再没被选中过（空转多久）
2) 慢源 B 的第一条 done 在什么时候（= 它第一次"如实汇报"自己慢的时刻）
3) B 的在飞数是在什么时候堆到 8 的
只读 .run 段日志，不碰 CSV。
"""
import re
import sys

MIB = 1024 * 1024


def load(path, tag):
    reqs = {}
    windows = []
    samples = []
    for line in open(path, encoding="utf-8", errors="replace"):
        kv = dict(p.split("=", 1) for p in line.split() if "=" in p)
        ev = kv.get("ev")
        t = float(line.split()[0])
        if ev == "req":
            reqs[kv["tid"]] = (t, int(kv["start"]), int(kv["end"]), int(kv["inflight"]))
        elif ev in ("done", "broken"):
            r = reqs.pop(kv["tid"], None)
            if r:
                windows.append({
                    "t0": r[0], "t1": t, "start": r[1],
                    "len": r[2] - r[1] + 1, "sent": int(kv.get("sent", 0)),
                    "inflight_at_start": r[3], "status": ev,
                })
        elif ev == "sample":
            samples.append((float(kv["t"]), int(kv["inflight"])))
    return tag, windows, samples


def main():
    d = sys.argv[1]
    data = [load(f"{d}/src{t}.log.run", t) for t in "ABC"]
    t0 = min(w["t0"] for _, ws, _ in data for w in ws)
    print(f"公共起点 t0（首个 body 请求）\n")
    print("== 每源窗口（相对秒）==")
    for tag, ws, _ in data:
        ws.sort(key=lambda w: w["t0"])
        print(f"\n[{tag}] {len(ws)} 片")
        for w in ws:
            print(f"  {w['t0'] - t0:7.2f} → {w['t1'] - t0:7.2f}  ({w['t1'] - w['t0']:6.2f}s) "
                  f"bytes={w['start']:>10}-{w['start'] + w['len'] - 1:<10} "
                  f"inflight@start={w['inflight_at_start']} status={w['status']}")

    print("\n== 关键判据 ==")
    for tag, ws, _ in data:
        if not ws:
            continue
        first_done = min(w["t1"] for w in ws)
        first_req = min(w["t0"] for w in ws)
        last_req = max(w["t0"] for w in ws)
        span = max(w["t1"] for w in ws)
        busy = sum(w["t1"] - w["t0"] for w in ws)
        print(f"{tag}: 首个 req @ {first_req - t0:.2f}s | 首个 done @ {first_done - t0:.2f}s"
              f" | 最后 req @ {last_req - t0:.2f}s | 末次 done @ {span - t0:.2f}s"
              f" | 累计在飞 {busy:.1f}s")
        # 每片平均单连接速率
        for w in sorted(ws, key=lambda w: w["t0"])[:1]:
            rate = w["sent"] / (w["t1"] - w["t0"]) / MIB
            print(f"    首片单连接速率 {rate:.2f} MiB/s（{w['sent'] / MIB:.1f} MiB / "
                  f"{w['t1'] - w['t0']:.1f}s）")

    print("\n== 在飞数时间序列（每 5s 抽样）==")
    series = {}
    for tag, _, samples in data:
        for t, n in samples:
            series.setdefault(round(t, 1), {})[tag] = n
    if series:
        ts = sorted(series)
        base = ts[0]
        print(f"{'t(s)':>7} " + " ".join(f"{t:>3}" for t in "ABC"))
        last = -99
        for t in ts:
            if t - base - last >= 5.0:
                last = t - base
                row = series[t]
                print(f"{t - base:7.1f} " + " ".join(f"{row.get(t, 0):>3}" for t in "ABC"))


if __name__ == "__main__":
    main()
