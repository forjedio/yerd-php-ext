#!/usr/bin/env bash
# Integration smoke test: load the built extension into a real PHP, drive the
# fixture, and assert the expected frames arrive on a loopback sink. Also checks
# the negative paths (server down, disabled state) degrade silently.
#
# Usage:
#   EXT_SO=/path/to/yerd_dump.so PHP=/path/to/php tests/integration/smoke.sh
#
# Env:
#   EXT_SO  path to the built extension (required)
#   PHP     php binary (default: php)
#   PORT    loopback port (default: 2304)
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PHP="${PHP:-php}"
PORT="${PORT:-2304}"
EXT_SO="${EXT_SO:?set EXT_SO to the built extension path}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

STATE="$WORK/state.json"
FRAMES="$WORK/frames.log"
FIXTURE="$HERE/fixtures/telemetry.php"

# Opcache on, to exercise the internal-observer path that matters for FPM.
PHP_FLAGS=(-d "extension=$EXT_SO" -d "yerd_dump.state_path=$STATE" -d "opcache.enable_cli=1")

fail() { echo "SMOKE FAIL: $*" >&2; exit 1; }

# Confirm the extension loads, via the SCRIPT-EXECUTION path (`php -r` +
# extension_loaded), NOT `php -m`. The `-m` module-info path is intermittently
# flaky on macOS runners (transient dlopen issue under -undefined dynamic_lookup,
# never on Linux); the script path — the same one the real app uses — is reliable.
# extension_loaded() is also an exact assertion, not a substring grep. Retry +
# surface startup stderr on total failure as belt-and-braces.
load_check() {
  local rc
  for attempt in 1 2 3 4 5; do
    "$PHP" -d "extension=$EXT_SO" -d display_startup_errors=1 \
      -r 'exit(extension_loaded("yerd-dump") ? 0 : 1);' 2>/tmp/yerd-load.err
    rc=$?
    [ "$rc" -eq 0 ] && return 0
    echo "   load attempt $attempt failed (exit $rc); retrying…" >&2
    sleep 1
  done
  echo "   last startup stderr:" >&2; cat /tmp/yerd-load.err >&2 || true
  return 1
}

echo "==> [1/4] extension loads (extension_loaded via php -r)"
load_check || fail "extension_loaded(\"yerd-dump\") false after retries"

echo "==> [2/4] INI directives registered and -d values visible"
got="$($PHP "${PHP_FLAGS[@]}" -r 'echo ini_get("yerd_dump.state_path");')"
[ "$got" = "$STATE" ] || fail "state_path not visible (got '$got')"
got="$($PHP "${PHP_FLAGS[@]}" -r 'echo ini_get("yerd_dump.protocol");')"
[ "$got" = "1" ] || fail "protocol default should be 1 (got '$got')"
got="$($PHP "${PHP_FLAGS[@]}" -d yerd_dump.protocol=2 -r 'echo ini_get("yerd_dump.protocol");')"
[ "$got" = "2" ] || fail "protocol -d value not visible (got '$got')"

echo "==> [3/4] all categories stream to the sink"
cat > "$STATE" <<JSON
{"enabled":true,"port":$PORT,"features":{"dumps":true,"queries":true,"jobs":true,"views":true,"requests":true,"logs":true,"cache":true,"http":true}}
JSON

# Local HTTP target so the fixture's curl_exec produces an `http` frame.
HTTP_PORT=$((PORT + 1000))
python3 -m http.server "$HTTP_PORT" --bind 127.0.0.1 >/dev/null 2>&1 &
HTTPD=$!
for _ in $(seq 1 50); do
  if (exec 3<>"/dev/tcp/127.0.0.1/$HTTP_PORT") 2>/dev/null; then exec 3>&- 3<&-; break; fi
  sleep 0.1
done
export YERD_TEST_HTTP_URL="http://127.0.0.1:$HTTP_PORT/users?page=2"

# sink.py args: <port> <out-file> <inactivity-timeout-seconds>
python3 "$HERE/sink.py" "$PORT" "$FRAMES" 6 &
SINK=$!
# Wait until the sink is actually listening (avoids a fixed-sleep race on cold CI).
for _ in $(seq 1 50); do
  if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then exec 3>&- 3<&-; break; fi
  sleep 0.1
done
$PHP "${PHP_FLAGS[@]}" "$FIXTURE" >/dev/null 2>&1 || fail "fixture run errored"
wait "$SINK" 2>/dev/null || true
kill "$HTTPD" 2>/dev/null || true
unset YERD_TEST_HTTP_URL

python3 - "$FRAMES" <<'PY' || exit 1
import json, sys
cats = {}
log_payload = None
for line in open(sys.argv[1]):
    line = line.strip()
    if not line:
        continue
    d = json.loads(line)
    cats[d["category"]] = cats.get(d["category"], 0) + 1
    if d["category"] == "log":
        log_payload = d["payload"]
    # Contract (legacy golden): exactly the protocol-1 envelope, in order —
    # no trace-mode keys (v/seq/t_us) when yerd_dump.protocol is absent.
    assert list(d) == ["category", "ts", "site", "request_id", "payload"], f"legacy envelope changed: {d}"
    if d["category"] == "request":
        assert sorted(d["payload"]) == ["duration_ms", "ip", "method", "status", "uri"], f"legacy summary changed: {d}"
print("  captured:", cats)
expected = {"dump", "query", "job", "cache", "log", "view", "request", "http"}
missing = expected - set(cats)
if missing:
    print("SMOKE FAIL: missing categories:", missing, file=sys.stderr)
    sys.exit(1)
# Spot-check a couple of payloads.
# Log context survives mixed-type values (issue #3); values stay strings.
ctx = (log_payload or {}).get("context", {})
ok = (
    set(ctx) == {"free", "channel", "test", "user", "flag"}
    and all(isinstance(v, str) for v in ctx.values())
    and ctx["free"] == "5%"
    and ctx["test"] == "1"
    and "slack" in ctx["channel"]
    and ctx["user"].startswith("stdClass")
    and ctx["flag"] == "null"
)
if not ok:
    print("SMOKE FAIL: log context", log_payload, file=sys.stderr)
    sys.exit(1)
PY

# An invalid protocol value falls back to legacy (state.json is still honoured).
python3 "$HERE/sink.py" "$PORT" "$FRAMES" 3 &
SINK=$!
for _ in $(seq 1 50); do
  if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then exec 3>&- 3<&-; break; fi
  sleep 0.1
done
$PHP "${PHP_FLAGS[@]}" -d yerd_dump.protocol=garbage "$FIXTURE" >/dev/null 2>&1 || fail "invalid protocol run errored"
wait "$SINK" 2>/dev/null || true
grep -q '"category":"request"' "$FRAMES" || fail "invalid protocol did not fall back to legacy"
! grep -q '"v":2' "$FRAMES" || fail "invalid protocol produced trace frames"

# Trace mode (protocol 2) ignores the enabled state.json; the CLI SAPI has no
# FastCGI params, so nothing is tagged and nothing may be sent.
python3 "$HERE/sink.py" "$PORT" "$FRAMES" 3 &
SINK=$!
for _ in $(seq 1 50); do
  if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then exec 3>&- 3<&-; break; fi
  sleep 0.1
done
$PHP "${PHP_FLAGS[@]}" -d yerd_dump.protocol=2 "$FIXTURE" >/dev/null 2>&1 || fail "trace-mode run errored"
wait "$SINK" 2>/dev/null || true
[ ! -s "$FRAMES" ] || fail "trace mode without YERD_TRACE_ID emitted frames: $(head -c 300 "$FRAMES")"

echo "==> [4/4] negative paths degrade silently (no sink running)"
# Server down: app must still complete quickly and cleanly.
$PHP "${PHP_FLAGS[@]}" "$FIXTURE" >/dev/null 2>&1 || fail "server-down broke the app"
# Disabled state.
echo '{"enabled":false,"port":'"$PORT"',"features":{}}' > "$STATE"
$PHP "${PHP_FLAGS[@]}" -r 'echo "ok";' >/dev/null 2>&1 || fail "disabled state broke the app"
# Garbage state.
echo 'not-json{{{' > "$STATE"
$PHP "${PHP_FLAGS[@]}" -r 'echo "ok";' >/dev/null 2>&1 || fail "garbage state broke the app"

echo "SMOKE PASS"
