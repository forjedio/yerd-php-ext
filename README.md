# yerd-php-ext (`yerd-dump`)

A [Forjed](https://forjed.io) Project

A native PHP extension, written in Rust with [`ext-php-rs`](https://ext-php.rs), that
captures Laravel/PHP telemetry (dumps, queries, jobs, views, requests, logs, cache) and
streams it as newline-delimited JSON to **Yerd's** loopback dump server for display in
Yerd's GUI "Dumps" window. It is the open-source equivalent of Laravel Herd's proprietary
dump extension.

It is **consumed by Yerd**, not installed by end users: the Yerd daemon downloads the
matching artifact per installed PHP version and loads it into PHP-FPM. There is no
`composer`/`pecl` step.

See [`RELEASING.md`](RELEASING.md) for the release process.

## Also published here: `pcov`

Each `v*` release *additionally* carries the upstream
[`krakjoe/pcov`](https://github.com/krakjoe/pcov) code-coverage driver (pinned to
`v1.0.12`, PHP 8.2–8.5) so Yerd can download and load it the same way it loads `yerd-dump`.
pcov is **upstream C, not Rust** — built by the `build-pcov` job in `release.yml`. It rides
the same release (one release stream keeps `releases/latest` correct for `yerd-dump`), but
its artifacts are listed in a **separate `pcov-manifest.json`** (with `SHA256SUMS-pcov`),
never merged into `yerd-dump`'s `manifest.json`, so the consumer's `(php, os, arch)` match
can't confuse the two. See [`RELEASING.md`](RELEASING.md#pcov-rides-the-same-v-release).

## Also published here: `xdebug`

Each `v*` release also carries upstream [Xdebug](https://xdebug.org/) (pinned to `3.5.3`,
PHP 8.2–8.5), built by the `build-xdebug` job in `release.yml`, so Yerd can download it and
load it with `-d zend_extension=<path>`. Like pcov it rides the same release but is listed in
its **own `xdebug-manifest.json`** (with `SHA256SUMS-xdebug`), never merged into the others.
Xdebug is licensed under the Xdebug License, not MIT; the release attaches it as
`LICENSE-xdebug`. This product includes Xdebug software, freely available from
<https://xdebug.org/>. See [`RELEASING.md`](RELEASING.md#xdebug-rides-the-same-v-release).

## How it works

The extension registers a single `zend_observer` fcall observer (modern, cached per
function definition) plus RINIT/RSHUTDOWN hooks. It observes:

| Category | Observed symbol |
|----------|-----------------|
| `dump`   | `Symfony\Component\VarDumper\VarDumper::dump` (the chokepoint `dump()`/`dd()` funnel through) |
| `query`  | `PDO::{exec,query}`, `PDOStatement::{execute,bindValue,bindParam,fetchAll}` (framework-agnostic); emits `sql` + `bindings` + `sql_full` (interpolated) + `row_count` |
| `job` / `view` / `cache` / `log` | `Illuminate\Events\Dispatcher::dispatch` (event class → category) |
| `request`| assembled at RSHUTDOWN: `uri`/`method`/`ip` from `$_SERVER` (Yerd's proxy sets the real `REQUEST_URI` incl. query string), `status` from SAPI globals |
| `http`   | `curl_exec` (also covers Guzzle / PSR-18 clients that use the curl handler); reads `curl_getinfo` for url/status/time |
| `request` `lifecycle` (trace mode) | `Illuminate\Routing\Route::run` (begin: `controller_us`), plus the `Dispatcher::dispatch` events `bootstrapped: Illuminate\Foundation\Bootstrap\BootProviders` (`booted_us`) and `Illuminate\Foundation\Http\Events\RequestHandled` (`handled_us`) |

Every observer body runs behind a panic firewall; all telemetry is best-effort and must
never break the user's application.

## Loading contract (IMPORTANT — coordinate with Yerd)

`ext-php-rs` produces a **regular PHP extension** (the modern `zend_observer` API works
from a normal extension's MINIT). It is therefore loaded with **`-d extension=<path>`**,
not `-d zend_extension=<path>`. Yerd must wire `extension=`.

The rest of the contract is unchanged: NDJSON loopback transport, the frame schema, the
`yerd_dump.state_path` INI directive, `state.json` (legacy mode), the
`yerd_dump.protocol` directive and `YERD_TRACE_*` params (trace mode, below), and the
`yerd-dump-<minor>-<os>-<arch>.{so,dll}` artifact naming (`.so` on Linux/macOS, `.dll` on
Windows — loaded the same way, `extension=<path>`).

### Protocol 2: trace mode (Yerd Insights)

A second INI directive selects how requests are captured:

| Directive | Scope | Default | Set by |
|-----------|-------|---------|--------|
| `yerd_dump.protocol` | `PHP_INI_SYSTEM` | `1` | new Yerd: `php-fpm -d yerd_dump.protocol=2` |

- **`1` / unset (legacy, what older Yerd runs):** unchanged, byte for byte.
  `state.json` is read every RINIT and its `enabled`/`port`/`features` are honoured. Any
  value that isn't an integer `>= 1` falls back to `1`.
- **`>= 2` (trace mode):** `state.json` is **never read**. At RINIT the extension looks
  up the FastCGI param `YERD_TRACE_ID` through the SAPI's `getenv` hook. Under FPM that is
  one hash lookup with no allocation. If the param is absent, the request costs nothing
  more: no context, no socket, no frames. A tagged request is armed from the params Yerd's
  proxy sets:

  | Param | Meaning |
  |-------|---------|
  | `YERD_TRACE_ID` | used **verbatim** as every frame's `request_id` |
  | `YERD_TRACE_PORT` | dump-server loopback port (`1..=65535`; invalid → request not captured) |
  | `YERD_TRACE_SITE` | every frame's `site` (falls back to the `HTTP_HOST`/`SERVER_NAME` params) |
  | `YERD_TRACE_FEATURES` | comma-separated categories to emit (unknown names ignored, empty = none) |

  SAPIs without a `getenv` hook, such as the CLI, never see these params, so they are never
  traced in trace mode.

Trace-mode frames add `v` (always `2`), `seq` and `t_us` to the envelope:
`{category, ts, site, request_id, payload, v, seq, t_us}`.

- `seq` starts at 1 and is assigned when a frame is built, whether or not the write
  succeeds.
- `t_us` is µs from RINIT to the **start** of the event. For a query that is the execute
  start, even though the frame is emitted at fetch time.

The `request` summary is **always** emitted in trace mode, as the last frame, whatever the
features say. It adds these keys to `method, uri, status, duration_ms, ip`:

| Key | Meaning |
|-----|---------|
| `start_us` | wall-clock epoch µs at RINIT |
| `duration_us` | µs from RINIT to building the summary |
| `worker_pid` | the FPM worker's pid |
| `worker_requests` | requests this worker process has served, every request in either mode, including this one; `1` = cold start |
| `route` | `{uri, name, action}` from Laravel's `RouteMatched` (e.g. `orders/{order}`, `orders.show`, `App\…\OrderController@show` or `Closure`), else `null` |
| `frames` | equals the summary's own `seq`: frames built, including the summary |
| `frames_unsent` | earlier frames whose write failed (the summary can't count itself) |
| `lifecycle` | Laravel lifecycle milestones, µs since RINIT on the same clock as `t_us`: `booted_us` (providers booted, first-wins), `controller_us` (`Route::run` entered, first-wins), `handled_us` (`RequestHandled` dispatched, last-wins). Each key is omitted unless it fired; the object is omitted when none did |

`route` is read from the `Illuminate\Routing\Route` public properties behind `uri()`,
`getName()` and `getActionName()`, so no PHP code runs from the observer.

If the request's connection has died (for example `WouldBlock` on a slow reader), the
summary gets **one** fresh connect attempt, bounded by the same 50 ms timeout. No new
categories were added, and existing payload keys are unchanged.

### New `http` category (needs the Yerd side too)

Outgoing HTTP telemetry is a **new category** and a contract change Yerd must mirror:

- **`state.json`**: add `features.http` (bool). When absent/false the extension does not
  observe `curl_exec` — fully backward compatible.
- **Dump server / GUI**: add an `http` `DumpCategory` (+ counts + an "HTTP" tab).
- **Frame payload** (`category: "http"`): `{ method, url, status (int), duration_ms (float) }`
  — `url` is the effective URL incl. query string; `method` is best-effort (`effective_method`,
  empty on older curl).

Until Yerd ships these, set `features.http=false` (or omit it) and behaviour is unchanged.

### `query` payload gained `sql_full` and `row_count`

The `query` payload now includes (all additive / backward-compatible):
- **`sql_full`** — the statement with bound values interpolated for display
  (e.g. `… WHERE "id" = 7 AND name = 'Ada'`), alongside `sql` (parameterized) + `bindings`.
  Display-only (never executed): strings quoted/escaped, `NULL`/bool handled, and `?`/`:name`
  inside string literals left untouched. Yerd's GUI should show `sql_full` for the runnable query.
- **`row_count`** (int or `null`) — writes use the affected-row count (`PDO::exec` return
  value / `rowCount()`); **reads** are deferred and counted from the rows returned by
  `fetchAll` (so SELECTs report the real count, not the driver-dependent `rowCount()`).
  Reads fetched row-by-row or never fetched fall back to `rowCount()` / `null`.

**Laravel parameter binding:** Eloquent binds via `PDOStatement::bindValue()` and calls
`execute()` with no args, so the extension accumulates `bindValue`/`bindParam` per
statement (correlated by object handle) to populate `bindings` and `sql_full`. Deferred
read frames keep their execute-time `ts`, so ordering is preserved even though they're
emitted at `fetchAll` (or flushed at request end).

### `file` / `line` added to more categories

Call-site resolution now skips all `vendor/` frames and reports the user's **app** frame.
`file`/`line` are present on: **`dump`**, **`query`**, **`http`**, **`log`**, **`cache`**,
**`view`**, and **`job`**. Caveats: `job` events fire inside the queue worker during
execution, so their `file:line` is usually empty / not the dispatch site; `view`/`cache`
point at the app call that triggered them. `request` has no single call site (omitted).

## Build & test (local, macOS/Linux)

Requires Rust (**stable** on macOS/Linux; Windows needs **nightly** — see below), a PHP with
dev headers + `php-config` on `PATH`, and `libclang` (for bindgen). On macOS the simplest
source of headers is Homebrew (`brew install php`).

```bash
# Build
cargo build                  # debug → target/debug/libyerd_dump.{so,dylib}
cargo build --release        # release (stripped, LTO)

# Lint + unit tests
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all

# End-to-end smoke (loads the .so into PHP, asserts frames on a sink)
cp target/debug/libyerd_dump.{so,dylib} /tmp/yerd_dump.so 2>/dev/null
EXT_SO=/tmp/yerd_dump.so PHP=$(which php) bash tests/integration/smoke.sh

# Trace mode (protocol 2) end to end: drives a real php-fpm over FastCGI
EXT_SO=/tmp/yerd_dump.so PHP_FPM=$(which php-fpm) python3 tests/integration/trace_smoke.py
```

### Manual one-shot

```bash
echo '{"enabled":true,"port":2304,"features":{"dumps":true,"queries":true}}' > /tmp/state.json
nc -l 2304 &   # or any loopback listener
php -d extension=$PWD/target/debug/libyerd_dump.so \
    -d yerd_dump.state_path=/tmp/state.json \
    tests/integration/fixtures/telemetry.php
```

### Build on Windows

The Windows build (`yerd-dump-<minor>-windows-x86_64.dll`, NTS x64) differs from Unix:

- **Nightly Rust** — `ext-php-rs` uses the unstable `abi_vectorcall` feature on Windows
  (`#![cfg_attr(windows, feature(abi_vectorcall))]` in `src/lib.rs`):
  `rustup toolchain install nightly`.
- **LLVM** (for `libclang`/bindgen and the `lld-link` linker configured in
  `.cargo/config.toml`) and **VS Build Tools** (`cl.exe`) on `PATH`.
- A PHP from [windows.php.net](https://windows.php.net) on `PATH` — `ext-php-rs`
  auto-downloads the matching dev pack (headers + `php8.lib`) from there.

```powershell
cargo +nightly build --release          # → target\release\yerd_dump.dll
php -d extension=target\release\yerd_dump.dll -d display_startup_errors=1 `
    -r "exit(extension_loaded('yerd-dump') ? 0 : 1);"
```

(The bash/`nc`-based frame smoke above is Linux/macOS-only; on Windows verify with the
`extension_loaded` load check and an `ini_get('yerd_dump.state_path')` check.)

## Repository layout

```
src/
  lib.rs        MINIT/RINIT/RSHUTDOWN + #[php_module]
  config.rs     INI directive + state.json
  observer.rs   the single fcall observer (symbol classification + dispatch)
  observers/    per-category logic: dumps, queries, events, http
  frame.rs      frame schema + serialized-line truncation
  transport.rs  non-blocking loopback TCP, connect-once-per-request
  request.rs    per-request state (thread-local) + emit
  render.rs     bounded, panic-safe Zval → text/HTML
  caller.rs     → see zend_util.rs (caller resolution)
  zend_util.rs  thin raw-Zend glue (arg/identity/caller)
  panic.rs      catch_unwind firewall
tests/integration/  TCP sink + fixture + smoke.sh
.github/workflows/  ci.yml, release.yml
```

## License

[MIT](LICENSE)
