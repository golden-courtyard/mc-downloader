#!/usr/bin/env python3
# ============================================================================
# scripts/quant/rangeserv_tb.py —— 带**聚合令牌桶**的静态文件 + Range 源（E9 用）
#
# 与 rangeserv.py 的分工：
#   rangeserv.py     不限速（E2/E6/E7/E8 的源端 CPU 必须便宜且恒定）
#   rangeserv_tb.py  **按源限速**，并把「在飞连接数」按时间采样落盘（E9 问的是选源）
#
# 为什么限速口径是**每源聚合**而不是每连接：
#   E9 的问题是「一个 3 MB/s 的源会不会被 N 个 worker 抢光」。如果限速按连接算，
#   开 8 条连接就有 8 × 3 MB/s，源的速度就成了客户端决定的量，问题本身失去意义。
#   聚合令牌桶让「源的速度」是源的属性，与客户端并发数无关 —— 这才对得上
#   issue #19 里「3:1:1 的三个源」这句话。
#   代价（必须写明）：客户端多占连接只会让**每条连接**变慢，不会让源变快。
#
# 限速实现：锁保护的**虚拟时间轴**。每个响应体 chunk 在写之前先向 Pacer 申请
#   `n` 字节的发送槽位，得到绝对时刻 `start`；`start` 在当前时刻之后则 sleep。
#   ⇒ 全部连接共享一条时间轴，总速率恰好 = --rate（无突发、无饥饿，先到先排）。
#
# 日志（每行：unix 时刻 + k=v）：
#   ev=req    tid start end len status has_range inflight  —— 开始发响应体
#   ev=head   tid len status                              —— HEAD 探测，不计入份额
#   ev=done   tid status sent secs inflight               —— 正常收尾
#   ev=broken tid status sent secs inflight               —— 客户端中途断开（半截已写出）
#   ev=416    tid range why
#   ev=sample t=rel inflight sent_total                   —— 每 100 ms 一条时间序列
#   ev=peak   inflight peak_bytes                         —— 收到 SIGINT/SIGTERM 时或退出前
#
# 口径：`sent` 是**实际写进 socket 的字节数**；`done`+`broken` 的 sum(sent) = 本源承担的字节。
#   一个 ev=req 对应一个分片（例外：--ignore-range 或客户端不顺从时的整份 200）。
#
# 只用 python3 标准库。CLI：
#   python3 rangeserv_tb.py --file PATH --port P --rate BYTES_PER_SEC --log PATH
#                           [--chunk N] [--tag NAME] [--ignore-range] [--no-length]
# ============================================================================

import argparse
import os
import re
import signal
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG_LOCK = threading.Lock()
LOG_FILE = None
SRC_PATH = ""
SRC_SIZE = 0
CHUNK = 65536
IGNORE_RANGE = False
NO_LENGTH = False
TAG = "src"
RATE = 1.0
T_START = time.monotonic()

# 在飞计数：**只统计"正在发响应体"的请求**。
# 不能数"打开的连接数" —— HTTP/1.1 keep-alive 下空闲连接会一直在，那样峰值恒等于连接数，
# 量不到"此刻有几个 worker 在这个源上"。
STATE_LOCK = threading.Lock()
INFLIGHT = 0
PEAK = 0
SENT_TOTAL = 0

RANGE_RE = re.compile(r"^bytes=(\d*)-(\d*)$")


class Pacer:
    """聚合令牌桶：所有连接共享一条虚拟时间轴，总速率严格 = rate 字节/秒。"""

    def __init__(self, rate):
        self.rate = float(rate)
        self.lock = threading.Lock()
        self.next_t = time.monotonic()

    def slot(self, n):
        """申请 n 字节的发送槽，返回需要等到什么时刻（绝对单调时刻）。"""
        with self.lock:
            now = time.monotonic()
            start = self.next_t if self.next_t > now else now
            self.next_t = start + n / self.rate
        return start


PACER = None


def log(fields):
    if LOG_FILE is None:
        return
    line = f"{time.time():.6f} " + " ".join(f"{k}={v}" for k, v in fields)
    with LOG_LOCK:
        LOG_FILE.write(line + "\n")
        LOG_FILE.flush()


def inflight_enter():
    global INFLIGHT, PEAK
    with STATE_LOCK:
        INFLIGHT += 1
        if INFLIGHT > PEAK:
            PEAK = INFLIGHT
        return INFLIGHT


def inflight_leave():
    global INFLIGHT
    with STATE_LOCK:
        INFLIGHT -= 1
        return INFLIGHT


def add_sent(n):
    global SENT_TOTAL
    with STATE_LOCK:
        SENT_TOTAL += n


def sampler():
    """每 100 ms 一条，用来画「在飞连接数 / 累计字节」的时间序列。"""
    while True:
        time.sleep(0.1)
        with STATE_LOCK:
            f, s, t = INFLIGHT, SENT_TOTAL, PEAK
        log([("ev", "sample"), ("t", f"{time.monotonic() - T_START:.3f}"),
             ("inflight", f), ("sent_total", s), ("peak", t)])


def parse_range(header, size):
    if not header:
        return None
    m = RANGE_RE.match(header.strip())
    if not m:
        raise ValueError("multi-range-unsupported")
    a, b = m.group(1), m.group(2)
    if a == "" and b == "":
        raise ValueError("empty-range")
    if a == "":
        n = int(b)
        if n == 0:
            raise ValueError("zero-suffix")
        start = max(0, size - n)
        end = size - 1
    else:
        start = int(a)
        end = size - 1 if b == "" else int(b)
    if start >= size or end < start:
        raise ValueError("unsatisfiable")
    return (start, min(end, size - 1))


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _pace_write(self, buf):
        """写一个 chunk 前先向聚合桶申请槽位；返回是否写完。"""
        start_at = PACER.slot(len(buf))
        delay = start_at - time.monotonic()
        if delay > 0:
            time.sleep(delay)
        self.wfile.write(buf)

    def _send(self, with_body):
        tid = threading.get_ident() % 10000
        t0 = time.time()
        has_range = 1 if self.headers.get("Range") else 0
        rng_hdr = self.headers.get("Range") or "-"
        try:
            rng = parse_range(self.headers.get("Range"), SRC_SIZE)
        except ValueError as e:
            self.send_response(416)
            self.send_header("Content-Range", f"bytes */{SRC_SIZE}")
            self.send_header("Content-Length", "0")
            self.end_headers()
            log([("ev", "416"), ("tag", TAG), ("tid", tid), ("range", rng_hdr), ("why", e)])
            return

        forced_full = IGNORE_RANGE and rng is not None
        if forced_full:
            rng = None

        if not with_body:
            # HEAD：只回 header，不占带宽、不计入份额
            if rng is None:
                self.send_response(200)
                length = SRC_SIZE
            else:
                self.send_response(206)
                self.send_header("Content-Range", f"bytes {rng[0]}-{rng[1]}/{SRC_SIZE}")
                length = rng[1] - rng[0] + 1
            self.send_header("Content-Length", str(length))
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()
            log([("ev", "head"), ("tag", TAG), ("tid", tid), ("len", length),
                 ("has_range", has_range)])
            return

        if NO_LENGTH:
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            start, end, status = 0, SRC_SIZE - 1, 200
            chunked = True
        else:
            if rng is None:
                start, end, status = 0, SRC_SIZE - 1, 200
                self.send_response(200)
            else:
                start, end = rng
                status = 206
                self.send_response(206)
                self.send_header("Content-Range", f"bytes {start}-{end}/{SRC_SIZE}")
            length = end - start + 1
            self.send_header("Content-Length", str(length))
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()
            chunked = False

        now_inflight = inflight_enter()
        log([("ev", "req"), ("tag", TAG), ("tid", tid), ("start", start), ("end", end),
             ("len", end - start + 1), ("status", status), ("has_range", has_range),
             ("forced_full", 1 if forced_full else 0), ("inflight", now_inflight)])
        sent = 0
        try:
            with open(SRC_PATH, "rb", buffering=0) as f:
                f.seek(start)
                left = end - start + 1
                while left > 0:
                    n = CHUNK if left >= CHUNK else left
                    buf = f.read(n)
                    if not buf:
                        break
                    if chunked:
                        hdr = f"{len(buf):X}\r\n".encode()
                        self._pace_write(hdr)
                        self._pace_write(buf)
                        self._pace_write(b"\r\n")
                    else:
                        self._pace_write(buf)
                    sent += len(buf)
                    add_sent(len(buf))
                    left -= len(buf)
            if chunked:
                self.wfile.write(b"0\r\n\r\n")
        except (BrokenPipeError, ConnectionResetError):
            left_now = inflight_leave()
            log([("ev", "broken"), ("tag", TAG), ("tid", tid), ("status", status),
                 ("sent", sent), ("has_range", has_range), ("len", end - start + 1),
                 ("secs", f"{time.time() - t0:.6f}"), ("inflight", left_now)])
            return
        left_now = inflight_leave()
        log([("ev", "done"), ("tag", TAG), ("tid", tid), ("status", status), ("sent", sent),
             ("has_range", has_range), ("len", end - start + 1),
             ("secs", f"{time.time() - t0:.6f}"), ("inflight", left_now)])

    def do_GET(self):
        self._send(True)

    def do_HEAD(self):
        self._send(False)


def main():
    global LOG_FILE, SRC_PATH, SRC_SIZE, CHUNK, IGNORE_RANGE, NO_LENGTH, PACER, TAG, RATE
    ap = argparse.ArgumentParser()
    ap.add_argument("--file", required=True)
    ap.add_argument("--port", type=int, default=8899)
    ap.add_argument("--rate", type=float, required=True,
                    help="本源**聚合**速率上限，字节/秒（不是每连接）")
    ap.add_argument("--log", default="")
    ap.add_argument("--chunk", type=int, default=65536)
    ap.add_argument("--tag", default="src", help="日志里区分是哪个源，如 A/B/C")
    ap.add_argument("--ignore-range", action="store_true")
    ap.add_argument("--no-length", action="store_true")
    a = ap.parse_args()

    SRC_PATH = os.path.abspath(a.file)
    SRC_SIZE = os.path.getsize(SRC_PATH)
    CHUNK = a.chunk
    IGNORE_RANGE = a.ignore_range
    NO_LENGTH = a.no_length
    TAG = a.tag
    RATE = a.rate
    PACER = Pacer(a.rate)
    if a.log:
        LOG_FILE = open(a.log, "a", buffering=1)

    def _bye(signum, frame):
        with STATE_LOCK:
            p, s = PEAK, SENT_TOTAL
        log([("ev", "peak"), ("tag", TAG), ("inflight", p), ("peak_bytes", s)])
        os._exit(0)

    signal.signal(signal.SIGINT, _bye)
    signal.signal(signal.SIGTERM, _bye)

    ThreadingHTTPServer.allow_reuse_address = True
    ThreadingHTTPServer.daemon_threads = True
    srv = ThreadingHTTPServer(("127.0.0.1", a.port), Handler)
    threading.Thread(target=sampler, daemon=True).start()
    sys.stdout.write(
        f"READY tag={TAG} size={SRC_SIZE} file={SRC_PATH} port={a.port} "
        f"rate={int(a.rate)}B/s ignore_range={int(IGNORE_RANGE)} "
        f"no_length={int(NO_LENGTH)} chunk={CHUNK}\n"
    )
    sys.stdout.flush()
    srv.serve_forever()


if __name__ == "__main__":
    main()
