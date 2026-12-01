//! Laravel signal observation via `Illuminate\Events\Dispatcher::dispatch`.
//!
//! One observation point funnels jobs, cache, logs, and views. The event is the
//! first argument: usually an event **object** (class name → category), or a
//! **string** name (e.g. `"composing: home"` for views). Emitted in `begin`
//! (the event is fully formed by then; `dispatch` returns normally).
//!
//! Each frame carries the app `file:line` that triggered it (e.g. the
//! `Cache::get`/`Log::info`/`view()` call site), resolved by walking past
//! `vendor/`. Note: `job` events fire inside the queue worker during execution,
//! so their `file:line` is typically empty / not the dispatch site.
//!
//! `Illuminate\Routing\Events\RouteMatched` emits no frame: in trace mode it
//! records the matched route (`uri` template, `name`, `action`) for the
//! request summary. Two more dispatches record Laravel lifecycle milestones
//! for the summary's `lifecycle`: the string event
//! `bootstrapped: Illuminate\Foundation\Bootstrap\BootProviders` (`booted_us`)
//! and the `Illuminate\Foundation\Http\Events\RequestHandled` object
//! (`handled_us`). Neither reads a property or calls PHP.
//!
//! Property extraction is best-effort and bounded: a missing/odd property yields
//! an empty value rather than an error, so non-standard Laravel versions degrade
//! gracefully.

use std::collections::HashMap;

use serde_json::Value;

use crate::frame::{truncate, FIELD_CAP};
use crate::render::render;
use crate::request::{self, Feature, Milestone};
use crate::zend_util::{arg, caller_location};
use ext_php_rs::convert::FromZval;
use ext_php_rs::flags::DataType;
use ext_php_rs::types::{ZendObject, Zval};
use ext_php_rs::zend::ExecuteData;

/// Handle a `Dispatcher::dispatch($event, ...)` call.
pub fn on_dispatch(ex: &ExecuteData) {
    let Some(z) = arg(ex, 0) else {
        return;
    };
    let z = z.dereference();

    if let Some(obj) = z.object() {
        let Ok(class) = obj.get_class_name() else {
            return;
        };
        if class == ROUTE_MATCHED {
            capture_route(obj);
            return;
        }
        if class == REQUEST_HANDLED {
            request::mark(Milestone::Handled);
            return;
        }
        // In trace mode the observer gate is open for RouteMatched alone; skip
        // the stack walk unless an event-backed category is actually on.
        if !(request::active(Feature::Jobs)
            || request::active(Feature::Cache)
            || request::active(Feature::Logs))
        {
            return;
        }
        let (file, line) = caller_location(ex);
        dispatch_object(class.as_str(), obj, file, line);
    } else if let Some(name) = z.str() {
        if name == BOOTED {
            request::mark(Milestone::Booted);
            return;
        }
        if !request::active(Feature::Views) {
            return;
        }
        let (file, line) = caller_location(ex);
        dispatch_string(name, file, line);
    }
}

const ROUTE_MATCHED: &str = "Illuminate\\Routing\\Events\\RouteMatched";
/// Dispatched by `Application::bootstrapWith` after the last HTTP bootstrapper.
const BOOTED: &str = "bootstrapped: Illuminate\\Foundation\\Bootstrap\\BootProviders";
/// Dispatched by `Http\Kernel::handle` once the response is built.
const REQUEST_HANDLED: &str = "Illuminate\\Foundation\\Http\\Events\\RequestHandled";

fn dispatch_object(class: &str, obj: &ZendObject, file: Option<String>, line: u32) {
    match class {
        "Illuminate\\Queue\\Events\\JobProcessing" => emit_job(obj, "processing", file, line),
        "Illuminate\\Queue\\Events\\JobProcessed" => emit_job(obj, "processed", file, line),
        "Illuminate\\Queue\\Events\\JobFailed" => emit_job(obj, "failed", file, line),

        "Illuminate\\Cache\\Events\\CacheHit" => emit_cache(obj, "hit", file, line),
        "Illuminate\\Cache\\Events\\CacheMissed" => emit_cache(obj, "missed", file, line),
        "Illuminate\\Cache\\Events\\KeyWritten" => emit_cache(obj, "written", file, line),
        "Illuminate\\Cache\\Events\\KeyForgotten" => emit_cache(obj, "forgotten", file, line),

        "Illuminate\\Log\\Events\\MessageLogged" => emit_log(obj, file, line),

        _ => {}
    }
}

/// Record `RouteMatched::$route` for the trace-mode summary.
///
/// Reads the `Illuminate\Routing\Route` **public properties** that back
/// `uri()`, `getName()` and `getActionName()` (`$uri`, `$action['as']`,
/// `$action['controller'] ?? 'Closure'`) instead of calling those methods, so no
/// PHP code runs from inside the observer and nothing can throw into the app.
fn capture_route(event: &ZendObject) {
    if !request::wants_route() {
        return;
    }
    // An unreadable route records nothing (keeping any earlier good match)
    // rather than a bogus `{uri: "", action: "Closure"}`.
    if let Some(route) = route_info(event) {
        request::set_route(route);
    }
}

/// `None` unless the `route` object, a non-empty `uri` and the `action` array
/// were all readable — so `"Closure"` is only reported for a real closure route.
fn route_info(event: &ZendObject) -> Option<request::RouteInfo> {
    let route = event.get_property::<&ZendObject>("route").ok()?;
    let uri = prop_str(route, "uri").map(|u| truncate(&u, 2048))?;
    // Owned copy (see the `context` note in `emit_log`); values that are not
    // strings (closures, middleware arrays) become `None` instead of failing.
    let action = route
        .get_property::<HashMap<String, OptStr>>("action")
        .ok()?;
    let get = |k: &str| {
        action
            .get(k)
            .and_then(|v| v.0.as_deref())
            .filter(|s| !s.is_empty())
            .map(|s| truncate(s, 1024))
    };
    Some(request::RouteInfo {
        uri,
        name: get("as"),
        action: get("controller").unwrap_or_else(|| "Closure".to_owned()),
    })
}

/// A zval copied out as an owned string if it is one, else `None`. Infallible,
/// so a non-string entry can't abort a whole map conversion.
struct OptStr(Option<String>);

impl FromZval<'_> for OptStr {
    const TYPE: DataType = DataType::Mixed;

    fn from_zval(zval: &Zval) -> Option<Self> {
        Some(Self(zval.str().map(str::to_owned)))
    }
}

/// String events: views are dispatched as `"composing: <name>"` / `"creating: <name>"`.
fn dispatch_string(name: &str, file: Option<String>, line: u32) {
    for prefix in ["composing: ", "creating: "] {
        if let Some(view) = name.strip_prefix(prefix) {
            let view = view.to_owned();
            request::emit(
                Feature::Views,
                "view",
                move || serde_json::json!({ "name": view, "path": "", "data_keys": [], "file": file, "line": line }),
            );
            return;
        }
    }
}

fn emit_job(obj: &ZendObject, status: &str, file: Option<String>, line: u32) {
    let connection = prop_str(obj, "connectionName").unwrap_or_default();
    let queue = prop_str(obj, "queue").unwrap_or_default();
    let name = job_name(obj);
    let status = status.to_owned();
    request::emit(Feature::Jobs, "job", move || {
        serde_json::json!({
            "name": name,
            "connection": connection,
            "queue": queue,
            "status": status,
            "file": file,
            "line": line,
        })
    });
}

fn emit_cache(obj: &ZendObject, event: &str, file: Option<String>, line: u32) {
    let key = prop_str(obj, "key").unwrap_or_default();
    let store = prop_str(obj, "storeName").unwrap_or_default();
    let event = event.to_owned();
    request::emit(
        Feature::Cache,
        "cache",
        move || serde_json::json!({ "event": event, "key": key, "store": store, "file": file, "line": line }),
    );
}

fn emit_log(obj: &ZendObject, file: Option<String>, line: u32) {
    let level = prop_str(obj, "level").unwrap_or_default();
    let message = prop_str(obj, "message")
        .map(|m| truncate(&m, FIELD_CAP))
        .unwrap_or_default();
    // Read context as an OWNED map: `get_property::<&Zval>` would borrow a value
    // that may point into a temporary the engine drops (use-after-free). An owned
    // `HashMap<String, ContextValue>` copies the values out before that temporary
    // dies. Values convert per entry via `ContextValue` (strings verbatim, others
    // rendered), so one non-string value no longer drops the whole context.
    let context = obj
        .get_property::<HashMap<String, ContextValue>>("context")
        .ok()
        .map(|map| {
            let mut out = serde_json::Map::new();
            for (k, v) in map.into_iter().take(64) {
                out.insert(k, Value::from(truncate(&v.0, 4096)));
            }
            Value::Object(out)
        })
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    request::emit(
        Feature::Logs,
        "log",
        move || serde_json::json!({ "level": level, "message": message, "context": context, "file": file, "line": line }),
    );
}

/// A log-context value copied out as an owned string. Infallible, so one
/// non-string entry can't abort the whole map conversion (ext-php-rs's
/// `HashMap` `TryFrom` `?`s each entry). Strings pass through verbatim;
/// anything else gets the bounded `dump` text rendering.
struct ContextValue(String);

impl FromZval<'_> for ContextValue {
    const TYPE: DataType = DataType::Mixed;

    fn from_zval(zval: &Zval) -> Option<Self> {
        Some(Self(zval.string().unwrap_or_else(|| render(zval).1)))
    }
}

/// Best-effort job display name: the `Job::resolveName()`-style info isn't
/// cheaply reachable, so fall back to the queued job's class if present.
fn job_name(obj: &ZendObject) -> String {
    prop_str(obj, "job")
        .or_else(|| obj.get_class_name().ok())
        .unwrap_or_default()
}

fn prop_str(obj: &ZendObject, name: &str) -> Option<String> {
    obj.get_property::<String>(name)
        .ok()
        .filter(|s| !s.is_empty())
}
