# Changelog

## Unreleased

### Added
- **Protocol 2 ("trace mode") for Yerd Insights.** There is a new INI directive,
  `yerd_dump.protocol` (`PHP_INI_SYSTEM`, default `1`), and new Yerd passes
  `-d yerd_dump.protocol=2`. In trace mode:
  - `state.json` is never read.
  - Only requests that Yerd's proxy tags with the FastCGI params `YERD_TRACE_ID`,
    `YERD_TRACE_PORT`, `YERD_TRACE_SITE` and `YERD_TRACE_FEATURES` are captured. An
    untagged request costs one param lookup.
  - Frames carry `v: 2`, a per-request `seq` and `t_us` (µs from RINIT to the start of the
    event), and use `YERD_TRACE_ID` verbatim as `request_id`.
  - The `request` summary is always the last frame. It adds `start_us`, `duration_us`,
    `worker_pid`, `worker_requests` (`1` = cold start), `route` (Laravel `RouteMatched`
    `{uri, name, action}` or `null`), `frames` and `frames_unsent`, plus an optional
    `lifecycle` object of Laravel milestones (`booted_us`, `controller_us`, `handled_us`,
    µs since RINIT), omitted when none fired. This adds one observed symbol,
    `Illuminate\Routing\Route::run`.
  - If the connection has died, the summary gets one fresh connect attempt (50 ms timeout).
- `tests/integration/trace_smoke.py`: an end-to-end trace-mode test against a real php-fpm
  over FastCGI, which also runs in CI.

### Compatibility
- With the directive absent or `1` (every older Yerd), behaviour and frames are
  byte-for-byte identical to the previous release. No frame categories or existing payload
  keys changed. The release is drop-in for older Yerd.
