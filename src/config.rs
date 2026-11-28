//! Configuration: the `yerd_dump.state_path` / `yerd_dump.protocol` INI
//! directives, `state.json`, and the per-request trace params.
//!
//! Per the Yerd integration contract the extension reads no
//! environment variables. Both INI directives are registered in MINIT.
//!
//! * **Protocol 1 (legacy, the default):** `yerd_dump.state_path` points at a
//!   `state.json` written by Yerd; that file carries the on/off switch, the
//!   loopback port, and per-feature flags. Read every RINIT.
//! * **Protocol >= 2 (trace mode):** `state.json` is never read. A request is
//!   captured only when Yerd's proxy tags it with the `YERD_TRACE_*` FastCGI
//!   params ([`TraceParams`]), which carry the id, port, site and features.

use std::sync::OnceLock;

use ext_php_rs::flags::IniEntryPermission;
use ext_php_rs::zend::{ExecutorGlobals, IniEntryDef};
use serde::Deserialize;

/// The INI directive name. Registered by THIS extension in MINIT; Yerd supplies
/// the value via `php-fpm -d yerd_dump.state_path=/abs/path/state.json`.
pub const INI_STATE_PATH: &str = "yerd_dump.state_path";

/// The protocol INI directive. Registered by THIS extension in MINIT; new Yerd
/// passes `-d yerd_dump.protocol=2`, old Yerd never passes it (default `1`).
pub const INI_PROTOCOL: &str = "yerd_dump.protocol";

/// FastCGI params Yerd's proxy sets on traced requests (trace mode only).
/// Deliberately not `HTTP_*`, so a client cannot inject them via headers.
pub const PARAM_TRACE_ID: &str = "YERD_TRACE_ID";
pub const PARAM_TRACE_PORT: &str = "YERD_TRACE_PORT";
pub const PARAM_TRACE_SITE: &str = "YERD_TRACE_SITE";
pub const PARAM_TRACE_FEATURES: &str = "YERD_TRACE_FEATURES";

/// Upper bound on an accepted `YERD_TRACE_ID` / `YERD_TRACE_SITE` (Yerd sends a
/// 32-char id and a short site name; anything huge is not from Yerd).
const MAX_PARAM_LEN: usize = 256;

/// Cached protocol version (read once in MINIT; `PHP_INI_SYSTEM`).
static PROTOCOL: OnceLock<u32> = OnceLock::new();

/// Cached, resolved state-file path. `PHP_INI_SYSTEM` is immutable after
/// startup, so we read it exactly once in MINIT (avoids a per-request HashMap
/// allocation). `None` => directive unset/empty => the extension no-ops.
static STATE_PATH: OnceLock<Option<String>> = OnceLock::new();

/// Register the INI directives. Call from MINIT (the `#[php(startup = ...)]` fn).
pub fn register_ini(module_number: i32) {
    let entries = vec![
        IniEntryDef::new(
            INI_STATE_PATH.to_owned(),
            String::new(), // default empty => disabled until Yerd points it at a file
            &IniEntryPermission::System,
        ),
        IniEntryDef::new(
            INI_PROTOCOL.to_owned(),
            "1".to_owned(), // default legacy: identical behaviour under old Yerd
            &IniEntryPermission::System,
        ),
    ];
    IniEntryDef::register(entries, module_number);
}

/// Read and cache the directive values. Call from MINIT *after* `register_ini`.
pub fn cache_ini() {
    let ini = ExecutorGlobals::get().ini_values();
    let state_path = ini
        .get(INI_STATE_PATH)
        .cloned()
        .flatten()
        .filter(|s| !s.is_empty());
    let protocol = parse_protocol(ini.get(INI_PROTOCOL).cloned().flatten().as_deref());
    let _ = STATE_PATH.set(state_path);
    let _ = PROTOCOL.set(protocol);
}

/// Parse the `yerd_dump.protocol` value. Unset, empty, non-numeric or `0`
/// all fall back to `1` (legacy) so a bad value can never disable old Yerd.
#[must_use]
pub fn parse_protocol(value: Option<&str>) -> u32 {
    value
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&p| p >= 1)
        .unwrap_or(1)
}

/// The cached protocol version (`1` if MINIT never cached one).
#[must_use]
pub fn protocol() -> u32 {
    PROTOCOL.get().copied().unwrap_or(1)
}

/// Whether trace mode (protocol >= 2) is active for this process.
#[must_use]
pub fn trace_mode() -> bool {
    protocol() >= 2
}

/// The cached state-file path, if configured.
#[must_use]
pub fn state_path() -> Option<&'static str> {
    STATE_PATH.get().and_then(|o| o.as_deref())
}

/// Per-feature on/off flags. Absent keys default to off —
/// a malformed/partial `features` object conservatively enables nothing.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct Features {
    pub dumps: bool,
    pub queries: bool,
    pub jobs: bool,
    pub views: bool,
    pub requests: bool,
    pub logs: bool,
    pub cache: bool,
    /// Outgoing HTTP client calls (curl/Guzzle). New category — Yerd must add
    /// the `http` DumpCategory + GUI tab and set `features.http` in state.json.
    pub http: bool,
}

impl Features {
    /// Parse `YERD_TRACE_FEATURES`: a comma-separated subset of the category
    /// names. Unknown names and blank entries are ignored; empty => all off.
    #[must_use]
    pub fn from_csv(csv: &str) -> Features {
        let mut f = Features::default();
        for name in csv.split(',').map(str::trim) {
            match name {
                "dumps" => f.dumps = true,
                "queries" => f.queries = true,
                "jobs" => f.jobs = true,
                "views" => f.views = true,
                "requests" => f.requests = true,
                "logs" => f.logs = true,
                "cache" => f.cache = true,
                "http" => f.http = true,
                _ => {}
            }
        }
        f
    }
}

/// The per-request params Yerd's proxy sets on a traced request (trace mode).
#[derive(Debug, Clone)]
pub struct TraceParams {
    /// `YERD_TRACE_ID`, used verbatim as every frame's `request_id`.
    pub id: String,
    /// `YERD_TRACE_PORT`, the dump server's loopback port.
    pub port: u16,
    /// `YERD_TRACE_SITE`, the frame `site` (`None` => fall back to the host).
    pub site: Option<String>,
    /// `YERD_TRACE_FEATURES`, the categories to emit.
    pub features: Features,
}

impl TraceParams {
    /// Read the trace params through `get` (a FastCGI param lookup).
    ///
    /// `YERD_TRACE_ID` is looked up first and alone: an untagged request costs
    /// exactly one lookup. Returns `None` (do nothing this request) when the id
    /// is absent/empty/oversized or the port is missing/invalid.
    pub fn from_lookup<G>(get: G) -> Option<TraceParams>
    where
        G: Fn(&str) -> Option<String>,
    {
        let id = get(PARAM_TRACE_ID).filter(|s| !s.is_empty() && s.len() <= MAX_PARAM_LEN)?;
        let port = get(PARAM_TRACE_PORT).as_deref().and_then(parse_port)?;
        let site = get(PARAM_TRACE_SITE).filter(|s| !s.is_empty() && s.len() <= MAX_PARAM_LEN);
        let features = get(PARAM_TRACE_FEATURES)
            .as_deref()
            .map(Features::from_csv)
            .unwrap_or_default();
        Some(TraceParams {
            id,
            port,
            site,
            features,
        })
    }
}

/// Parse a decimal port in `1..=65535`.
fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u16>().ok().filter(|&p| p != 0)
}

/// How a request is armed at RINIT.
#[derive(Debug)]
pub enum Armed {
    /// Protocol 1: `state.json` said enabled.
    Legacy(State),
    /// Protocol >= 2: the request was tagged by Yerd's proxy.
    Trace(TraceParams),
}

/// Decide how to arm this request — the pure, testable core of RINIT.
///
/// * Legacy: calls `load_state` (reads `state.json`); `get_param` is never called.
/// * Trace: calls `get_param` (FastCGI params); `load_state` is never called.
pub fn plan_request<G, L>(trace_mode: bool, get_param: G, load_state: L) -> Option<Armed>
where
    G: Fn(&str) -> Option<String>,
    L: FnOnce() -> Option<State>,
{
    if trace_mode {
        TraceParams::from_lookup(get_param).map(Armed::Trace)
    } else {
        load_state().map(Armed::Legacy)
    }
}

/// The `state.json` document Yerd writes.
#[derive(Debug, Clone, Deserialize)]
pub struct State {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub features: Features,
}

impl State {
    /// Load and parse `state.json`. Returns `None` (disabled fast-path) if the
    /// path is unset, the file is missing/unreadable/garbage, `enabled` is
    /// false, or `port` is zero. Never panics, never blocks meaningfully (one
    /// stat + read of an OS-page-cached file).
    #[must_use]
    pub fn load() -> Option<State> {
        let path = state_path()?;
        let bytes = std::fs::read(path).ok()?;
        Self::from_slice(&bytes)
    }

    /// Pure parse + gate (no IO) — the testable core of [`State::load`].
    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Option<State> {
        let state: State = serde_json::from_slice(bytes).ok()?;
        if !state.enabled || state.port == 0 {
            return None;
        }
        Some(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashMap;

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    const ID: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn protocol_defaults_to_1() {
        assert_eq!(parse_protocol(None), 1);
        assert_eq!(parse_protocol(Some("")), 1);
        assert_eq!(parse_protocol(Some("1")), 1);
    }

    #[test]
    fn protocol_2_is_honoured() {
        assert_eq!(parse_protocol(Some("2")), 2);
        assert_eq!(parse_protocol(Some(" 2 ")), 2);
        assert_eq!(parse_protocol(Some("3")), 3);
    }

    #[test]
    fn invalid_protocol_falls_back_to_1() {
        for bad in ["0", "-2", "two", "2.5", "on", "99999999999999"] {
            assert_eq!(parse_protocol(Some(bad)), 1, "{bad}");
        }
    }

    #[test]
    fn features_csv_parses_known_and_ignores_unknown() {
        let f = Features::from_csv("queries, dumps,bogus,,http");
        assert!(f.queries && f.dumps && f.http);
        assert!(!f.jobs && !f.views && !f.requests && !f.logs && !f.cache);
    }

    #[test]
    fn features_csv_empty_is_all_off() {
        let f = Features::from_csv("");
        assert!(!(f.dumps || f.queries || f.jobs || f.views));
        assert!(!(f.requests || f.logs || f.cache || f.http));
    }

    #[test]
    fn trace_params_full() {
        let p = params(&[
            (PARAM_TRACE_ID, ID),
            (PARAM_TRACE_PORT, "2304"),
            (PARAM_TRACE_SITE, "blog"),
            (PARAM_TRACE_FEATURES, "queries,views"),
        ]);
        let t = TraceParams::from_lookup(|k| p.get(k).cloned()).expect("armed");
        assert_eq!(t.id, ID);
        assert_eq!(t.port, 2304);
        assert_eq!(t.site.as_deref(), Some("blog"));
        assert!(t.features.queries && t.features.views && !t.features.dumps);
    }

    #[test]
    fn trace_params_need_id_and_valid_port() {
        let none = |pairs: &[(&str, &str)]| {
            let p = params(pairs);
            TraceParams::from_lookup(|k| p.get(k).cloned()).is_none()
        };
        assert!(none(&[(PARAM_TRACE_PORT, "2304")]));
        assert!(none(&[(PARAM_TRACE_ID, ""), (PARAM_TRACE_PORT, "2304")]));
        assert!(none(&[(PARAM_TRACE_ID, ID)]));
        for bad in ["0", "65536", "-1", "abc", "", "+80", " 80"] {
            assert!(
                none(&[(PARAM_TRACE_ID, ID), (PARAM_TRACE_PORT, bad)]),
                "{bad}"
            );
        }
        assert!(!none(&[(PARAM_TRACE_ID, ID), (PARAM_TRACE_PORT, "65535")]));
    }

    #[test]
    fn trace_params_missing_features_and_site_default() {
        let p = params(&[(PARAM_TRACE_ID, ID), (PARAM_TRACE_PORT, "1")]);
        let t = TraceParams::from_lookup(|k| p.get(k).cloned()).expect("armed");
        assert!(t.site.is_none());
        assert!(!t.features.queries && !t.features.requests);
    }

    #[test]
    fn untagged_request_costs_one_lookup() {
        let lookups = Cell::new(0);
        let got = TraceParams::from_lookup(|_| {
            lookups.set(lookups.get() + 1);
            None
        });
        assert!(got.is_none());
        assert_eq!(lookups.get(), 1);
    }

    #[test]
    fn trace_mode_never_reads_state_json() {
        let state_reads = Cell::new(0);
        let load = || {
            state_reads.set(state_reads.get() + 1);
            State::from_slice(br#"{"enabled":true,"port":2304,"features":{"dumps":true}}"#)
        };
        // Untagged: nothing armed, state.json untouched.
        assert!(plan_request(true, |_| None, load).is_none());
        assert_eq!(state_reads.get(), 0);
        // Tagged: armed from params, state.json still untouched.
        let p = params(&[(PARAM_TRACE_ID, ID), (PARAM_TRACE_PORT, "9")]);
        let load = || {
            state_reads.set(state_reads.get() + 1);
            None
        };
        assert!(matches!(
            plan_request(true, |k| p.get(k).cloned(), load),
            Some(Armed::Trace(_))
        ));
        assert_eq!(state_reads.get(), 0);
    }

    #[test]
    fn legacy_mode_reads_state_json_and_ignores_params() {
        let param_reads = Cell::new(0);
        let get = |_: &str| {
            param_reads.set(param_reads.get() + 1);
            Some(ID.to_owned())
        };
        let armed = plan_request(false, get, || {
            State::from_slice(br#"{"enabled":true,"port":2304,"features":{"dumps":true}}"#)
        });
        assert!(matches!(armed, Some(Armed::Legacy(s)) if s.port == 2304));
        assert_eq!(param_reads.get(), 0);
        assert!(plan_request(false, |_| Some(ID.to_owned()), || None).is_none());
    }

    #[test]
    fn enabled_state_parses() {
        let s = State::from_slice(
            br#"{"enabled":true,"port":2304,"features":{"dumps":true,"queries":true}}"#,
        )
        .expect("should parse");
        assert_eq!(s.port, 2304);
        assert!(s.features.dumps);
        assert!(s.features.queries);
        assert!(!s.features.jobs); // absent → false
    }

    #[test]
    fn disabled_state_is_none() {
        assert!(State::from_slice(br#"{"enabled":false,"port":2304}"#).is_none());
    }

    #[test]
    fn zero_port_is_none() {
        assert!(State::from_slice(br#"{"enabled":true,"port":0}"#).is_none());
    }

    #[test]
    fn garbage_is_none() {
        assert!(State::from_slice(b"not json {{{").is_none());
        assert!(State::from_slice(b"").is_none());
    }

    #[test]
    fn partial_features_default_off() {
        let s = State::from_slice(br#"{"enabled":true,"port":1,"features":{"logs":true}}"#)
            .expect("should parse");
        assert!(s.features.logs);
        assert!(!s.features.dumps);
        assert!(!s.features.cache);
    }
}
