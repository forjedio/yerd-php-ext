//! Per-request state and the emit entry point.
//!
//! FPM is non-thread-safe (one request per worker thread at a time), so all
//! mutable per-request state lives in a `thread_local!` — no locks, and the
//! observer singleton itself stays trivially `Send + Sync`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::config::{self, Armed, Features, State};
use crate::frame;
use crate::transport::Conn;

/// Feature categories that gate individual observers.
#[derive(Clone, Copy)]
pub enum Feature {
    Dumps,
    Queries,
    Jobs,
    Views,
    Requests,
    Logs,
    Cache,
    Http,
}

impl Features {
    #[must_use]
    fn allows(&self, f: Feature) -> bool {
        match f {
            Feature::Dumps => self.dumps,
            Feature::Queries => self.queries,
            Feature::Jobs => self.jobs,
            Feature::Views => self.views,
            Feature::Requests => self.requests,
            Feature::Logs => self.logs,
            Feature::Cache => self.cache,
            Feature::Http => self.http,
        }
    }
}

/// Trace-mode (protocol >= 2) per-request bookkeeping.
struct TraceCtx {
    /// Wall-clock epoch µs at RINIT (`start_us`).
    start_us: u64,
    /// Last assigned frame sequence number (0 = none built yet).
    seq: u64,
    /// Frames built whose write did not succeed.
    unsent: u64,
    /// This worker's request count at RINIT, including this one.
    worker_requests: u64,
    /// `RouteMatched` route, if one fired this request.
    route: Option<RouteInfo>,
    /// Laravel lifecycle milestones recorded this request.
    lifecycle: Lifecycle,
}

/// A Laravel lifecycle point recorded in trace mode.
#[derive(Clone, Copy)]
pub enum Milestone {
    /// `bootstrapped: ...BootProviders` dispatched (providers booted).
    Booted,
    /// `Illuminate\Routing\Route::run` entered (controller start).
    Controller,
    /// `RequestHandled` dispatched (response built).
    Handled,
}

/// Lifecycle milestones (`lifecycle` in the trace-mode summary), each in µs
/// since RINIT on the same clock as frame `t_us`. Unset keys are omitted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
struct Lifecycle {
    #[serde(skip_serializing_if = "Option::is_none")]
    booted_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    controller_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handled_us: Option<u64>,
}

impl Lifecycle {
    /// Record `m` at `t_us`. `Booted` and `Controller` keep the first value (a
    /// nested sub-request or a second app cannot move them); `Handled` keeps
    /// the last (the outer response is built after any nested one).
    fn record(&mut self, m: Milestone, t_us: u64) {
        match m {
            Milestone::Booted => {
                self.booted_us.get_or_insert(t_us);
            }
            Milestone::Controller => {
                self.controller_us.get_or_insert(t_us);
            }
            Milestone::Handled => self.handled_us = Some(t_us),
        }
    }

    /// Whether no milestone fired (the summary then omits `lifecycle`).
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The matched Laravel route (`route` in the trace-mode summary).
#[derive(Debug, Clone, Serialize)]
pub struct RouteInfo {
    pub uri: String,
    pub name: Option<String>,
    pub action: String,
}

struct RequestCtx {
    request_id: String,
    site: String,
    port: u16,
    features: Features,
    conn: Conn,
    /// Monotonic RINIT instant (all `t_us` / durations are relative to this).
    started: Instant,
    /// `Some` in trace mode; `None` in legacy mode (frames stay byte-identical).
    trace: Option<TraceCtx>,
}

impl RequestCtx {
    /// Build one frame line, assigning `seq`/`t_us` in trace mode.
    fn build(&mut self, category: &str, ts: u64, event_start: Instant, payload: Value) -> String {
        let trace = self.trace.as_mut().map(|t| {
            t.seq += 1;
            frame::Trace {
                seq: t.seq,
                t_us: micros(event_start.saturating_duration_since(self.started)),
            }
        });
        frame::build_line_with(category, ts, &self.site, &self.request_id, payload, trace)
    }

    /// Send a built line, counting it as unsent in trace mode if the write fails.
    fn send(&mut self, line: &str) {
        let sent = self.conn.send(self.port, line);
        if let (false, Some(t)) = (sent, self.trace.as_mut()) {
            t.unsent += 1;
        }
    }
}

thread_local! {
    /// `Some` for an armed request; `None` on the disabled/untagged fast path.
    static CTX: RefCell<Option<RequestCtx>> = const { RefCell::new(None) };
}

/// Requests this worker process has started (every request, either mode,
/// traced or not). Process-global: never reset, so `1` marks a cold start.
static WORKER_REQUESTS: AtomicU64 = AtomicU64::new(0);
/// The pid [`WORKER_REQUESTS`] belongs to. A forked child inherits the
/// parent's counter (e.g. after `opcache.preload` ran a request startup in the
/// FPM master), so a pid change resets the count to zero first.
static COUNTER_PID: AtomicU32 = AtomicU32::new(0);

/// Count this request for the current process; returns the count including it.
/// NTS: one request at a time per process, so the swap/store pair can't race.
fn count_worker_request() -> u64 {
    let pid = std::process::id();
    if COUNTER_PID.swap(pid, Ordering::Relaxed) != pid {
        WORKER_REQUESTS.store(0, Ordering::Relaxed);
    }
    WORKER_REQUESTS.fetch_add(1, Ordering::Relaxed) + 1
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// Generate a request id: a per-process random seed + a monotonic counter,
/// hex-encoded to 32 chars. Not a security token (it only groups GUI rows), so
/// this never blocks and never fails.
fn new_request_id() -> String {
    static SEED: OnceLock<u64> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let seed = *SEED.get_or_init(|| {
        let mut buf = [0u8; 8];
        // Best-effort randomness; fall back to a fixed value if unavailable.
        let _ = getrandom::getrandom(&mut buf);
        u64::from_le_bytes(buf)
    });
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{seed:016x}{n:016x}")
}

/// Best-effort `$_SERVER[HTTP_HOST | SERVER_NAME]` for the `site` field.
fn read_site() -> String {
    use ext_php_rs::zend::ProcessGlobals;
    let globals = ProcessGlobals::get();
    let Some(server) = globals.http_server_vars() else {
        return String::new();
    };
    for key in ["HTTP_HOST", "SERVER_NAME"] {
        if let Some(v) = server.get(key).and_then(ext_php_rs::types::Zval::str) {
            if !v.is_empty() {
                return v.to_owned();
            }
        }
    }
    String::new()
}

/// Look up a FastCGI param through the SAPI's `getenv` hook.
///
/// Under FPM this is `fcgi_getenv`: a hash lookup returning a pointer into the
/// request's param table — no allocation unless the param is present (then one
/// owned copy). SAPIs without the hook (e.g. CLI) report every param absent.
fn sapi_param(name: &str) -> Option<String> {
    // NUL-terminated copies of the names we look up (the hook takes a length,
    // but php-cgi's non-FastCGI path falls back to libc `getenv(name)`).
    let cname: &[u8] = match name {
        config::PARAM_TRACE_ID => b"YERD_TRACE_ID\0",
        config::PARAM_TRACE_PORT => b"YERD_TRACE_PORT\0",
        config::PARAM_TRACE_SITE => b"YERD_TRACE_SITE\0",
        config::PARAM_TRACE_FEATURES => b"YERD_TRACE_FEATURES\0",
        "HTTP_HOST" => b"HTTP_HOST\0",
        "SERVER_NAME" => b"SERVER_NAME\0",
        _ => return None,
    };
    // SAFETY: `ext_php_rs_sapi_module` returns `&sapi_module`, valid for the
    // process lifetime; we only read its `getenv` fn pointer. The hook receives
    // a NUL-terminated name plus its length (excluding the NUL) and returns
    // either NULL or a NUL-terminated string owned by the SAPI, which we copy
    // out immediately and never free.
    unsafe {
        let sapi = ext_php_rs::ffi::ext_php_rs_sapi_module();
        if sapi.is_null() {
            return None;
        }
        let getenv = (*sapi).getenv?;
        let value = getenv(cname.as_ptr().cast(), cname.len() - 1);
        if value.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr(value)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// RINIT: count the request, then arm it.
///
/// * Legacy (protocol 1): load `state.json`; if enabled, arm with a generated id.
/// * Trace (protocol >= 2): never read `state.json`; arm only if Yerd's proxy
///   tagged the request with `YERD_TRACE_ID` (one param lookup when untagged).
pub fn on_rinit() {
    let worker_requests = count_worker_request();
    let ctx = config::plan_request(config::trace_mode(), sapi_param, State::load).map(|armed| {
        let started = Instant::now();
        match armed {
            Armed::Legacy(state) => RequestCtx {
                request_id: new_request_id(),
                site: read_site(),
                port: state.port,
                features: state.features,
                conn: Conn::Idle,
                started,
                trace: None,
            },
            Armed::Trace(params) => RequestCtx {
                request_id: params.id,
                // `$_SERVER` is not yet populated at RINIT under FPM, so the
                // fallback reads the host straight from the FastCGI params.
                site: params
                    .site
                    .or_else(|| sapi_param("HTTP_HOST").filter(|s| !s.is_empty()))
                    .or_else(|| sapi_param("SERVER_NAME").filter(|s| !s.is_empty()))
                    .unwrap_or_else(read_site),
                port: params.port,
                features: params.features,
                conn: Conn::Idle,
                started,
                trace: Some(TraceCtx {
                    start_us: frame::now_us(),
                    seq: 0,
                    unsent: 0,
                    route: None,
                    worker_requests,
                    lifecycle: Lifecycle::default(),
                }),
            },
        }
    });
    CTX.with(|c| *c.borrow_mut() = ctx);
}

/// RSHUTDOWN: emit the request summary (if enabled), then tear down the request
/// (drops the socket).
pub fn on_rshutdown() {
    emit_request_summary();
    CTX.with(|c| *c.borrow_mut() = None);
}

/// Whether telemetry is active and `feature` is enabled for this request.
/// Cheap; used by observers to bail before doing any rendering work.
#[must_use]
pub fn active(feature: Feature) -> bool {
    CTX.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|ctx| ctx.features.allows(feature))
    })
}

/// Whether this request wants the matched route (trace mode, always — the
/// summary carries it whatever the features say).
#[must_use]
pub fn wants_route() -> bool {
    CTX.with(|c| c.borrow().as_ref().is_some_and(|ctx| ctx.trace.is_some()))
}

/// Record the matched route for the trace-mode summary (last match wins).
pub fn set_route(route: RouteInfo) {
    CTX.with(|c| {
        if let Some(t) = c.borrow_mut().as_mut().and_then(|ctx| ctx.trace.as_mut()) {
            t.route = Some(route);
        }
    });
}

/// Record a lifecycle milestone at "now" (µs since RINIT). A no-op outside
/// trace mode, so legacy and untagged requests are unaffected.
pub fn mark(m: Milestone) {
    CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().as_mut() {
            let t_us = micros(Instant::now().saturating_duration_since(ctx.started));
            if let Some(t) = ctx.trace.as_mut() {
                t.lifecycle.record(m, t_us);
            }
        }
    });
}

/// Build a frame line (via `make_payload`) and send it, but only if `feature` is
/// enabled. `make_payload` is invoked lazily so disabled categories cost nothing.
///
/// INVARIANT: `make_payload` must not call back into PHP (e.g. lazy `__toString`
/// / `get_property` on a magic object) — it runs while this `RefCell` is held, so
/// a re-entrant observer would double-borrow. All observers build the payload
/// from already-owned data captured *before* calling `emit`. (A violation would
/// only panic and be swallowed by the guard, never UB — but don't rely on that.)
pub fn emit<F>(feature: Feature, category: &str, make_payload: F)
where
    F: FnOnce() -> Value,
{
    emit_at(
        feature,
        category,
        frame::now_ms(),
        Instant::now(),
        make_payload,
    );
}

/// Like [`emit`] but with an explicit timestamp and event start — used by
/// deferred query frames (emitted at fetch/RSHUTDOWN time but stamped with the
/// original execute time so GUI ordering is preserved) and by `http` (emitted
/// at the end of the transfer). `event_start` drives the trace-mode `t_us`.
pub fn emit_at<F>(feature: Feature, category: &str, ts: u64, event_start: Instant, make_payload: F)
where
    F: FnOnce() -> Value,
{
    CTX.with(|c| {
        let mut guard = c.borrow_mut();
        let Some(ctx) = guard.as_mut() else { return };
        if !ctx.features.allows(feature) {
            return;
        }
        let payload = make_payload();
        let line = ctx.build(category, ts, event_start, payload);
        ctx.send(&line);
    });
}

/// Assemble and send the `request` summary frame.
///
/// Legacy: only when `features.requests`, payload unchanged. Trace mode:
/// always, as the request's last frame, with the protocol-2 additions, and sent
/// via [`Conn::send_final`] so it survives an earlier dead connection.
fn emit_request_summary() {
    use ext_php_rs::types::Zval;
    use ext_php_rs::zend::{ProcessGlobals, SapiGlobals};

    CTX.with(|c| {
        let mut guard = c.borrow_mut();
        let Some(ctx) = guard.as_mut() else { return };
        if ctx.trace.is_none() && !ctx.features.allows(Feature::Requests) {
            return;
        }

        // Prefer $_SERVER: under Yerd's FastCGI proxy, REQUEST_URI is the real
        // path + query string and REQUEST_METHOD is the verb. (The SAPI
        // request_info / SCRIPT_NAME path reads "/index.php" instead.) Fall back
        // to SAPI request_info for non-FPM/CLI contexts where $_SERVER is absent.
        let pg = ProcessGlobals::get();
        let server = pg.http_server_vars();
        let sv = |k: &str| {
            server
                .and_then(|s| s.get(k))
                .and_then(Zval::str)
                .map(str::to_owned)
        };
        let mut method = sv("REQUEST_METHOD").unwrap_or_default();
        let mut uri = sv("REQUEST_URI").unwrap_or_default();
        let ip = sv("REMOTE_ADDR").unwrap_or_default();
        drop(pg);

        let sapi = SapiGlobals::get();
        if method.is_empty() {
            method = sapi
                .request_info()
                .request_method()
                .unwrap_or("")
                .to_owned();
        }
        if uri.is_empty() {
            uri = sapi.request_info().request_uri().unwrap_or("").to_owned();
        }
        // Status via the SAPI globals (C-level) — equivalent to the value
        // `http_response_code()` returns, but without a userland call.
        let status = sapi.sapi_headers().http_response_code;
        drop(sapi);

        let now = Instant::now();
        let elapsed = now.saturating_duration_since(ctx.started);
        let duration_ms = elapsed.as_secs_f64() * 1000.0;
        let mut payload = serde_json::json!({
            "method": method,
            "uri": uri,
            "status": status,
            "duration_ms": duration_ms,
            "ip": ip,
        });

        let Some(trace) = ctx.trace.as_ref() else {
            // Legacy: exactly the protocol-1 frame.
            let line = frame::build_line(
                "request",
                frame::now_ms(),
                &ctx.site,
                &ctx.request_id,
                payload,
            );
            ctx.conn.send(ctx.port, &line);
            return;
        };

        // The summary is the last frame: its seq is the total frame count.
        let frames = trace.seq + 1;
        if let Value::Object(map) = &mut payload {
            map.insert("start_us".into(), trace.start_us.into());
            map.insert("duration_us".into(), micros(elapsed).into());
            map.insert("worker_pid".into(), std::process::id().into());
            map.insert("worker_requests".into(), trace.worker_requests.into());
            map.insert(
                "route".into(),
                serde_json::to_value(&trace.route).unwrap_or(Value::Null),
            );
            map.insert("frames".into(), frames.into());
            map.insert("frames_unsent".into(), trace.unsent.into());
            if !trace.lifecycle.is_empty() {
                map.insert(
                    "lifecycle".into(),
                    serde_json::to_value(trace.lifecycle).unwrap_or(Value::Null),
                );
            }
        }
        let line = ctx.build("request", frame::now_ms(), now, payload);
        ctx.conn.send_final(ctx.port, &line);
    });
}

#[cfg(test)]
mod tests {
    use super::{count_worker_request, Lifecycle, Milestone};

    #[test]
    fn worker_counter_increments_and_resets_on_fork() {
        // Simulate a counter inherited from a parent process (e.g. preload).
        super::COUNTER_PID.store(u32::MAX, std::sync::atomic::Ordering::Relaxed);
        super::WORKER_REQUESTS.store(41, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            count_worker_request(),
            1,
            "pid change must reset (cold start)"
        );
        assert_eq!(count_worker_request(), 2);
        assert_eq!(count_worker_request(), 3);
    }

    #[test]
    fn lifecycle_first_and_last_wins() {
        let cases: &[(&[(Milestone, u64)], Lifecycle)] = &[
            (&[], Lifecycle::default()),
            (
                &[(Milestone::Booted, 5), (Milestone::Booted, 9)],
                Lifecycle {
                    booted_us: Some(5),
                    ..Lifecycle::default()
                },
            ),
            (
                &[(Milestone::Controller, 10), (Milestone::Controller, 20)],
                Lifecycle {
                    controller_us: Some(10),
                    ..Lifecycle::default()
                },
            ),
            (
                &[(Milestone::Handled, 30), (Milestone::Handled, 40)],
                Lifecycle {
                    handled_us: Some(40),
                    ..Lifecycle::default()
                },
            ),
            (
                &[
                    (Milestone::Booted, 1),
                    (Milestone::Controller, 2),
                    (Milestone::Handled, 3),
                    (Milestone::Controller, 4),
                    (Milestone::Handled, 5),
                ],
                Lifecycle {
                    booted_us: Some(1),
                    controller_us: Some(2),
                    handled_us: Some(5),
                },
            ),
        ];
        for (marks, expected) in cases {
            let mut l = Lifecycle::default();
            for (m, t) in *marks {
                l.record(*m, *t);
            }
            assert_eq!(l, *expected);
        }
    }

    #[test]
    fn lifecycle_serializes_only_set_keys() {
        let empty = Lifecycle::default();
        assert!(empty.is_empty());
        assert_eq!(serde_json::to_value(empty).unwrap(), serde_json::json!({}));
        let partial = Lifecycle {
            booted_us: Some(5),
            handled_us: Some(9),
            ..Lifecycle::default()
        };
        assert!(!partial.is_empty());
        assert_eq!(
            serde_json::to_value(partial).unwrap(),
            serde_json::json!({"booted_us": 5, "handled_us": 9})
        );
    }
}
