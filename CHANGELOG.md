# Changelog

All notable changes to this crate are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crate
follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- Release workflow (`.github/workflows/release.yml`): pushing a `v*` tag
  publishes that commit to crates.io through trusted publishing. It refuses a
  tag that does not match the `Cargo.toml` version and skips a version that is
  already published.

### Changed

- README: install with `cargo add quonfig` from crates.io.

## [0.1.0] - 2026-12-18

First release, published to crates.io from commit `fac0e98` (tag `v0.1.0`).

### Added

- README: install, quickstart, the typed getters and their outcome table, init
  failure, contexts, secrets, telemetry, shutdown (with `WeakClient` in
  `on_config_update`), logging and dynamic log levels, the panic-hook note,
  datadir mode and diagnostics (and that this release reads qf1 secrets only).
  Every Rust snippet in it compiles as a doctest.
- Crate skeleton: `quonfig` (MSRV 1.85) and the unpublished `quonfig-conformance`
  runner, CI (fmt, clippy, tests on 1.85 and stable, cargo-deny), and the hidden
  `test-hooks` seams (SDK runtime clock control, wait recorder, bootstrap env map).
- Datadir mode: `Client::builder().datadir(..).environment(..).build()` loads a
  local workspace with sdk-go's loader rules. `build()` returns
  `BuildError::Config` for invalid settings or for neither an SDK key nor a
  datadir, and `BuildError::Datadir` when the workspace does not load.
  `Client::config_install_count` and `Client::held_generation` report installs.
  No evaluation yet.
- Evaluation of segments (`IN_SEG` / `NOT_IN_SEG`, with reference-cycle
  detection), weighted values (MurmurHash3 bucketing as sdk-go) and
  ENV_VAR-provided values coerced to the config's type with Go's parsing rules;
  the Quonfig ISO 8601 duration grammar. `ClientBuilder::env_lookup` sets how
  ENV_VAR values are read (default: the process environment).
- Typed getters with owned returns: `get_string`, `get_int`, `get_float`,
  `get_bool`, `get_string_list`, `get_duration` and `get_json` return
  `Result<Option<T>, EvalError>`, and each has a `_or(key, ctx, default)` form
  that never fails. `is_enabled`, `evaluate_details` (`EvaluationDetails` with
  `Value`, `Reason`, `ErrorCode`, variant and flag metadata), `should_log` and
  `should_log_path` (`LogLevel`, `ClientBuilder::logger_key`). Failed reads log
  one WARN per key; a panic during evaluation returns the default.
- `Client::with_context` returns a `BoundClient`; `ClientBuilder::global_context`;
  the `qfg login` dev context (`quonfig-user.email`, on by default, off with
  `quonfig_user_context(false)` or `QUONFIG_DEV_CONTEXT=false`).
- `ClientBuilder::on_config_update` runs on a `quonfig-callbacks` thread, in
  install order; the callback may call getters or `close()`. `Client::close`,
  `Client::is_ready`, and `Client::downgrade` / `WeakClient`.
- qf1 secrets: a `secret` config (a `secrets/` document or a type `secret`
  delivery entry) is decrypted on every read (X25519, HKDF-SHA256,
  AES-256-GCM) with the keyset its value names, read through `env_lookup`.
  A failure fails only that read with `EvalError::UnableToDecrypt` and its
  `Qf1ErrorClass`; messages never hold key material, the stored value or the
  plaintext.
- CI replays the shared golden evaluation corpus (ITD `corpus/golden-v1`, 20,000
  cases) through the public client with zero differences from sdk-go v2.2.1,
  pinned by the hash of the output stream, and runs the conformance suite and
  the corpus again with serde_json's `arbitrary_precision` and `preserve_order`
  on.
- Delivery mode over HTTP: with an SDK key and no datadir, `build()` fetches
  config from `api_urls` (default `https://primary.<domain>` and
  `https://secondary.<domain>`), hedged as sdk-go: the secondary fires when the
  primary fails or is still pending after `config_fetch_hedge_delay` (2s), each
  leg aborted after `config_fetch_hedge_abort` (6s), the primary never
  cancelled. Installs pass the generation guard (newer only; an unversioned
  payload only while no generation is held), and a dropped older or unversioned
  200 does not keep its ETag. `init_timeout` (10s) and `on_init_failure`
  (`Fail`, `Wait`, `Continue`) decide what happens without config;
  `BuildError::Init(InitError)` carries the reason (`Timeout`, `Unavailable`,
  `Unauthorized`), elapsed time and attempts. `build_async`,
  `Client::refresh`, `wait_for_ready` / `wait_for_ready_async`,
  `last_successful_refresh` and `resolved_from`. Init log lines are sdk-go's.
  Errors and logs never carry URL userinfo, the SDK key or a response body.
- Live updates over SSE: once the first config is installed (or `Continue`
  returned an empty client) the client keeps a stream open to `stream.` plus
  the primary host, HTTP/1.1 only (ALPN `http/1.1`), and installs each event
  through the generation guard. A connection counts as connected at its first
  valid frame (a keepalive or an envelope), never at its headers; one that ends
  before a frame backs off (500ms doubling to 30s, sleeps in `[d/2, d]`), as
  does an event over 4 MiB (one WARN per episode). A 90s header timeout and a
  90s idle watchdog drop a dead stream. `ClientBuilder::sse(bool)` (default on),
  `Client::connection_state` (`ConnectionState`) and
  `Client::sse_failed_over_to_secondary` (always false: the stream stays on the
  primary).
- Fallback poller: while the stream has not been connected for 2 minutes (or
  from the start with `sse(false)`), the client fetches config every
  `fallback_poll` interval (default on, 60s) through the hedged fetch, and
  `connection_state` reports `FallingBack`; it stops when the stream connects
  again. `ClientBuilder::fallback_poll(enabled, interval)` (a zero interval
  while enabled is `BuildError::Config`), `Client::fallback_poller_active`, and
  one startup line naming the refresh mode. A worker that panics or returns an
  error is restarted with backoff (500ms doubling to 30s).
- Auth-failed: when the primary rejects a background fetch with 401, 403, 404
  or 410 and no leg returns config, the client logs one ERROR (status and host, never the
  key), stops the stream and the poller, reports `Disconnected`, and retries
  with one fetch every 150s to 300s (or the poll interval, when longer). The
  first accepted fetch installs, logs one INFO, and restarts the stream from
  its base backoff.
