#!/usr/bin/env python3
"""Trace-mode (protocol 2) integration test against a real php-fpm.

The YERD_TRACE_* values are FastCGI params, so this drives php-fpm directly over
FastCGI (no web server) with a tiny built-in client. It checks:

* trace mode, untagged request: no frames, no connection (state.json is
  "enabled" and points at the sink, so a state.json read would show up);
* tagged requests: request_id/site from params, feature filtering, summary
  always last, seq 1..frames, t_us bounds, route capture, worker_requests,
  Laravel lifecycle milestones;
* summary delivery after the connection dies (one fresh connect);
* legacy mode (no protocol directive) under FPM ignores the params.

Usage:
  EXT_SO=/path/yerd_dump.so PHP_FPM=/path/php-fpm python3 tests/integration/trace_smoke.py
Env: PORT (base loopback port, default 23500).
"""
import json
import os
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURE = os.path.join(HERE, "fixtures", "trace.php")
EXT_SO = os.environ["EXT_SO"]
PHP_FPM = os.environ["PHP_FPM"]
BASE = int(os.environ.get("PORT", "23500"))
SINK_PORT, FPM_PORT, LEGACY_SINK_PORT, LEGACY_FPM_PORT = BASE, BASE + 1, BASE + 2, BASE + 3


def fail(msg):
    print(f"TRACE SMOKE FAIL: {msg}", file=sys.stderr)
    sys.exit(1)


def check(cond, msg):
    if not cond:
        fail(msg)


# ---------------------------------------------------------------- FastCGI ----

def _record(rtype, content, req_id=1):
    pad = (8 - len(content) % 8) % 8
    return struct.pack("!BBHHBx", 1, rtype, req_id, len(content), pad) + content + b"\0" * pad


def _nv(name, value):
    n, v = name.encode(), value.encode()
    out = b""
    for length in (len(n), len(v)):
        out += bytes([length]) if length < 128 else struct.pack("!I", length | 0x80000000)
    return out + n + v


def fcgi_get(port, query, extra=None):
    """Send one GET to php-fpm; return the response body (stdout) as text."""
    params = {
        "SCRIPT_FILENAME": FIXTURE,
        "SCRIPT_NAME": "/trace.php",
        "REQUEST_METHOD": "GET",
        "REQUEST_URI": "/orders/42?" + query,
        "QUERY_STRING": query,
        "SERVER_PROTOCOL": "HTTP/1.1",
        "GATEWAY_INTERFACE": "CGI/1.1",
        "REMOTE_ADDR": "127.0.0.1",
        "SERVER_NAME": "blog.test",
        "HTTP_HOST": "blog.test",
    }
    params.update(extra or {})
    body = b"".join(_nv(k, v) for k, v in params.items())
    msg = _record(1, struct.pack("!HB5x", 1, 0))  # BEGIN_REQUEST, responder
    msg += _record(4, body) + _record(4, b"") + _record(5, b"")
    with socket.create_connection(("127.0.0.1", port), timeout=10) as s:
        s.sendall(msg)
        out, buf = b"", b""
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
            while len(buf) >= 8:
                _, rtype, _, clen, plen = struct.unpack("!BBHHBx", buf[:8])
                if len(buf) < 8 + clen + plen:
                    break
                content, buf = buf[8:8 + clen], buf[8 + clen + plen:]
                if rtype == 6:
                    out += content
                elif rtype == 3:
                    return out.decode("utf-8", "replace")
    return out.decode("utf-8", "replace")


# ------------------------------------------------------------------- sink ----

class Sink:
    """Loopback NDJSON sink recording (connection_no, frame). With
    `hangup_first`, the first connection is closed after one line."""

    def __init__(self, port):
        self.frames, self.connections = [], 0
        self.hangup_first = False
        self.lock = threading.Lock()
        self.srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.srv.bind(("127.0.0.1", port))
        self.srv.listen(16)
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                conn, _ = self.srv.accept()
            except OSError:
                return
            with self.lock:
                self.connections += 1
                n = self.connections
                hangup = self.hangup_first
                self.hangup_first = False
            threading.Thread(target=self._read, args=(conn, n, hangup), daemon=True).start()

    def _read(self, conn, n, hangup):
        f = conn.makefile("rb")
        for raw in f:
            line = raw.decode("utf-8", "replace").strip()
            if line:
                frame = json.loads(line)
                with self.lock:
                    self.frames.append((n, frame))
            if hangup:
                break
        conn.close()

    def reset(self):
        with self.lock:
            self.frames, self.connections = [], 0

    def for_request(self, rid):
        with self.lock:
            return [f for _, f in self.frames if f.get("request_id") == rid]

    def wait_summary(self, rid, timeout=5.0):
        end = time.time() + timeout
        while time.time() < end:
            frames = self.for_request(rid)
            if any(f["category"] == "request" for f in frames):
                return frames
            time.sleep(0.02)
        fail(f"no summary for {rid}; got {self.for_request(rid)}")


# ------------------------------------------------------------------- fpm -----

def start_fpm(work, port, ini):
    conf = os.path.join(work, f"fpm-{port}.conf")
    with open(conf, "w") as f:
        f.write(f"""[global]
error_log = {work}/fpm-{port}.log
daemonize = no
[www]
listen = 127.0.0.1:{port}
pm = static
pm.max_children = 1
catch_workers_output = yes
""")
    # No `-n`: distro builds load pdo_sqlite etc. from the SAPI's conf.d.
    args = [PHP_FPM, "-F", "-y", conf, "-d", f"extension={EXT_SO}"]
    for kv in ini:
        args += ["-d", kv]
    proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
    for _ in range(100):
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
            return proc
        except OSError:
            time.sleep(0.05)
    proc.kill()
    fail(f"php-fpm did not start; log: {open(os.path.join(work, f'fpm-{port}.log')).read()}")


def tag(n, features, site="blog", port=SINK_PORT):
    rid = f"{n:032x}"
    return rid, {
        "YERD_TRACE_ID": rid,
        "YERD_TRACE_PORT": str(port),
        "YERD_TRACE_SITE": site,
        "YERD_TRACE_FEATURES": features,
    }


def summary_of(frames):
    s = [f for f in frames if f["category"] == "request"]
    check(len(s) == 1, f"expected one summary, got {len(s)}")
    return s[0]


# ------------------------------------------------------------------ tests ----

def main():
    work = tempfile.mkdtemp()
    state = os.path.join(work, "state.json")
    # "Enabled" and pointing at the sink: if trace mode ever read it, untagged
    # requests would produce frames.
    with open(state, "w") as f:
        json.dump({"enabled": True, "port": SINK_PORT,
                   "features": {k: True for k in
                                ["dumps", "queries", "jobs", "views", "requests", "logs", "cache", "http"]}}, f)

    sink = Sink(SINK_PORT)
    # opcache.preload runs a request startup (our RINIT) in the FPM master
    # before forking; the worker's first request must still be a cold start.
    preload = os.path.join(work, "preload.php")
    with open(preload, "w") as f:
        f.write("<?php\n")
    fpm = start_fpm(work, FPM_PORT, ["yerd_dump.protocol=2", f"yerd_dump.state_path={state}",
                                     "opcache.enable=1", f"opcache.preload={preload}"])
    try:
        run_trace_tests(sink)
    finally:
        fpm.terminate()
        fpm.wait(timeout=10)

    legacy_sink = Sink(LEGACY_SINK_PORT)
    with open(state, "w") as f:
        json.dump({"enabled": True, "port": LEGACY_SINK_PORT,
                   "features": {"dumps": True, "requests": True}}, f)
    fpm = start_fpm(work, LEGACY_FPM_PORT, [f"yerd_dump.state_path={state}"])
    try:
        run_legacy_tests(legacy_sink)
    finally:
        fpm.terminate()
        fpm.wait(timeout=10)
    print("TRACE SMOKE PASS")


def run_trace_tests(sink):
    # 1. First request of the worker, tagged: cold start, full scenario.
    print("==> tagged request: ids, features, seq, t_us, route, cold start")
    rid, params = tag(1, "dumps,queries,bogus")
    check(fcgi_get(FPM_PORT, "case=full", params).strip().endswith("ok"), "fixture failed")
    frames = sink.wait_summary(rid)
    summ = summary_of(frames)
    p = summ["payload"]
    for f in frames:
        check(f["request_id"] == rid, f"request_id not verbatim: {f}")
        check(f["site"] == "blog", f"site not from YERD_TRACE_SITE: {f}")
        check(f["v"] == 2, f"missing v=2: {f}")
    cats = {f["category"] for f in frames}
    check(cats == {"dump", "query", "request"}, f"feature filter wrong: {cats}")
    seqs = sorted(f["seq"] for f in frames)
    check(seqs == list(range(1, len(frames) + 1)), f"seq not 1..n: {seqs}")
    check(summ["seq"] == max(seqs) and p["frames"] == summ["seq"], f"frames != summary.seq: {summ}")
    check(p["frames_unsent"] == 0, f"unexpected unsent: {p}")
    check(p["worker_requests"] == 1, f"cold start should be 1 (even with preload): {p}")
    check(p["worker_pid"] > 0 and p["start_us"] > 1_600_000_000_000_000, f"bad pid/start_us: {p}")
    check(p["start_us"] <= time.time() * 1e6, "start_us is not wall-clock epoch µs")
    check(p["duration_us"] >= 0 and all(k in p for k in ("method", "uri", "status", "duration_ms", "ip")),
          f"summary keys: {p}")
    check(p["route"] == {"uri": "orders/{order}", "name": "orders.show",
                         "action": "App\\Http\\Controllers\\OrderController@show"}, f"route: {p['route']}")
    check("lifecycle" not in p, f"RouteMatched alone must not send lifecycle: {p}")
    by_seq = sorted(frames, key=lambda f: f["seq"])
    check(all(0 <= f["t_us"] <= summ["t_us"] for f in frames), "t_us out of bounds")
    events = [f["t_us"] for f in by_seq if f["category"] != "query"]
    check(events == sorted(events), f"t_us not monotonic: {events}")
    # The deferred SELECT is built after the 'after select' dump, but started before it.
    sel = next(f for f in frames if f["category"] == "query" and f["payload"]["sql"].startswith("SELECT"))
    after = next(f for f in frames if f["category"] == "dump" and "after select" in f["payload"]["value_text"])
    check(sel["seq"] > after["seq"] and sel["t_us"] < after["t_us"], "deferred query t_us is not execute start")
    for k in ("sql", "sql_full", "bindings", "row_count", "time_ms", "file", "line"):
        check(k in sel["payload"], f"query payload missing {k}")
    check(sel["payload"]["row_count"] == 2, f"row_count: {sel['payload']}")

    # 2. Untagged request: nothing at all (no connection => no state.json read).
    print("==> untagged request: no frames, no connection")
    sink.reset()
    check(fcgi_get(FPM_PORT, "case=full").strip().endswith("ok"), "fixture failed")
    time.sleep(0.5)
    check(sink.connections == 0 and not sink.frames, f"untagged request emitted: {sink.frames}")

    # 3. Empty features: only the summary. Untagged requests still counted.
    print("==> empty features: summary only; worker_requests counts every request")
    rid, params = tag(3, "")
    fcgi_get(FPM_PORT, "case=noroute", params)
    frames = sink.wait_summary(rid)
    check([f["category"] for f in frames] == ["request"], f"expected summary only: {frames}")
    p = frames[0]["payload"]
    check(frames[0]["seq"] == 1 and p["frames"] == 1, f"summary seq: {frames[0]}")
    check(p["worker_requests"] == 3, f"worker_requests should be 3: {p}")
    check(p["route"] is None, f"no RouteMatched => route null: {p}")
    check("lifecycle" not in p, f"non-Laravel request must not send lifecycle: {p}")

    # 4. Closure route.
    print("==> closure route")
    rid, params = tag(4, "unknown")
    fcgi_get(FPM_PORT, "case=closure", params)
    p = summary_of(sink.wait_summary(rid))["payload"]
    check(p["route"] == {"uri": "/", "name": None, "action": "Closure"}, f"closure route: {p['route']}")
    check(p["worker_requests"] == 4, f"worker_requests should be 4: {p}")

    # 4a. An unreadable RouteMatched keeps the earlier good match.
    print("==> unreadable route does not overwrite a good one")
    rid, params = tag(9, "")
    fcgi_get(FPM_PORT, "case=badroute", params)
    p = summary_of(sink.wait_summary(rid))["payload"]
    check(p["route"] == {"uri": "users/{user}", "name": "users.show",
                         "action": "App\\Http\\Controllers\\UserController@show"}, f"badroute: {p['route']}")

    # 4b. No YERD_TRACE_SITE: site falls back to the request's host.
    print("==> missing site param falls back to HTTP_HOST")
    rid, params = tag(8, "")
    del params["YERD_TRACE_SITE"]
    fcgi_get(FPM_PORT, "case=noroute", params)
    summ = summary_of(sink.wait_summary(rid))
    check(summ["site"] == "blog.test", f"site fallback: {summ['site']!r}")

    # 5. Dead connection mid-request: the summary still arrives, on a fresh connection.
    print("==> summary after a dead connection")
    sink.reset()
    sink.hangup_first = True
    rid, params = tag(5, "dumps")
    t0 = time.time()
    fcgi_get(FPM_PORT, "case=drop", params)
    elapsed = time.time() - t0
    frames = sink.wait_summary(rid)
    summ = summary_of(frames)
    p = summ["payload"]
    check(p["frames"] == summ["seq"] == 7, f"6 dumps + summary expected: {summ}")
    check(p["frames_unsent"] >= 1, f"expected unsent frames after hangup: {p}")
    check(len(frames) < p["frames"], "expected dropped frames")
    with sink.lock:
        conns = {n for n, f in sink.frames if f.get("request_id") == rid and f["category"] == "request"}
    check(sink.connections == 2 and conns == {2}, f"summary not on one fresh connection: {sink.connections}")
    check(elapsed < 2.0, f"request blocked: {elapsed:.2f}s")

    # 6. Summary attempted even when the port is dead all along (never blocks).
    print("==> dead port: request completes promptly")
    rid, params = tag(6, "dumps", port=LEGACY_FPM_PORT + 50)
    t0 = time.time()
    check(fcgi_get(FPM_PORT, "case=noroute", params).strip().endswith("ok"), "fixture failed")
    check(time.time() - t0 < 1.0, "dead port blocked the request")

    # 7. Laravel lifecycle milestones: first-wins booted/controller, last-wins handled.
    print("==> lifecycle milestones")
    rid, params = tag(10, "")
    check(fcgi_get(FPM_PORT, "case=lifecycle", params).strip().endswith("ok"), "fixture failed")
    summ = summary_of(sink.wait_summary(rid))
    p = summ["payload"]
    lc = p.get("lifecycle")
    check(isinstance(lc, dict) and set(lc) == {"booted_us", "controller_us", "handled_us"},
          f"lifecycle keys: {lc}")
    check(0 <= lc["booted_us"] <= lc["controller_us"] <= lc["handled_us"] <= summ["t_us"],
          f"lifecycle order: {lc}, summary t_us {summ['t_us']}")
    check(lc["handled_us"] - lc["controller_us"] >= 40000,
          f"first-wins controller / last-wins handled: {lc}")
    check(p["route"] == {"uri": "orders/{order}", "name": "orders.show",
                         "action": "App\\Http\\Controllers\\OrderController@show"}, f"route: {p['route']}")


def run_legacy_tests(sink):
    print("==> legacy mode under FPM ignores YERD_TRACE_* params")
    rid, params = tag(7, "", port=SINK_PORT)
    fcgi_get(LEGACY_FPM_PORT, "case=noroute", params)
    end = time.time() + 5
    while time.time() < end and not any(f["category"] == "request" for _, f in sink.frames):
        time.sleep(0.02)
    frames = [f for _, f in sink.frames]
    check({f["category"] for f in frames} == {"dump", "request"}, f"legacy categories: {frames}")
    for f in frames:
        check(list(f) == ["category", "ts", "site", "request_id", "payload"], f"legacy envelope: {f}")
        check(f["request_id"] != rid and len(f["request_id"]) == 32, "legacy used the trace id")
    summ = next(f for f in frames if f["category"] == "request")
    check(sorted(summ["payload"]) == ["duration_ms", "ip", "method", "status", "uri"],
          f"legacy summary payload: {summ['payload']}")
    check("lifecycle" not in summ["payload"], "legacy summary must not carry lifecycle")


if __name__ == "__main__":
    main()
