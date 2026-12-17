# quonfig (Rust)

The Quonfig SDK for Rust: feature flags, live config and dynamic log levels for
long-running servers.

- Reads are synchronous and lock-free: every getter evaluates against an
  in-memory config set and never waits on the network.
- Live updates arrive over a server-sent-events stream. If the stream is down,
  a fallback poller takes over. Each fetch is hedged across a primary and a
  secondary delivery host on separate infrastructure.
- The SDK runs its own background thread, so it behaves the same from a sync
  `main`, an async app on any executor, and `#[tokio::test]`.
- TLS is rustls with the platform certificate verifier. There is no OpenSSL
  dependency.

Full documentation: <https://docs.quonfig.com/docs/sdks/rust>.

## Install

```toml
[dependencies]
quonfig = "0.1"
```

The minimum supported Rust version is 1.85.

> The crate is not on crates.io yet. Until the first release, depend on the
> repository: `quonfig = { git = "https://github.com/quonfig/sdk-rust" }`.

## Quickstart

```rust,no_run
use quonfig::{Client, Contexts};

fn main() -> Result<(), quonfig::BuildError> {
    // With no sdk_key(..), the key comes from QUONFIG_BACKEND_SDK_KEY.
    let client = Client::builder().build()?;

    let ctx = Contexts::new().with("user", [("key", "u-123"), ("email", "ada@example.com")]);

    if client.is_enabled("new-checkout", Some(&ctx)) {
        println!("new checkout is on for this user");
    }
    let limit = client.get_int_or("api.rate-limit", Some(&ctx), 100);
    let theme = client.get_string_or("ui.theme", Some(&ctx), "light");
    println!("limit {limit}, theme {theme}");

    // Sends the last telemetry window and stops the background threads.
    client.close();
    Ok(())
}
```

`Client` is `Clone + Send + Sync`, and a clone is a cheap handle to the same
client. Build one per process and share it.

`build()` blocks until the first config arrives, which takes about 100-300ms on
a healthy boot. In async code, use `build_async().await` instead. It waits
without blocking an executor thread, and it works on tokio or any other
executor:

```rust,no_run
async fn start() -> Result<quonfig::Client, quonfig::BuildError> {
    quonfig::Client::builder()
        .sdk_key(std::env::var("MY_QUONFIG_KEY").unwrap_or_default())
        .build_async()
        .await
}
```

## Typed getters

Each config type has two getters:

- The `_or` form (`get_string_or`, `get_int_or`, ...) returns the config's
  value, or the default you pass. It never fails. Most code should use it.
- The `Result` form (`get_string`, `get_int`, ...) returns
  `Result<Option<T>, EvalError>`. Use it when you need to know *why* there was
  no value.

| Getter | Returns | Reads |
|---|---|---|
| `get_string_or` / `get_string` | `String` | `string` and `log_level` configs |
| `get_int_or` / `get_int` | `i64` | `int`, or a `double` that holds a whole number within +/-(2^53-1) |
| `get_float_or` / `get_float` | `f64` | `double` or `int` |
| `get_bool_or` / `get_bool` | `bool` | `bool` |
| `get_string_list_or` / `get_string_list` | `Vec<String>` | `string_list` |
| `get_duration_or` / `get_duration` | `std::time::Duration` | `duration` (ISO 8601, such as `PT90S`) |
| `get_json_or` / `get_json` | `serde_json::Value` | `json` |
| `is_enabled` | `bool` | true only for a `bool` config whose value is `true` |

Strings are never coerced. A stored `"false"` is a string, so `get_bool` reports
a type mismatch instead of returning `false`. The only conversions are between
numbers, and only when they are exact: `3.9` is a type mismatch for
`get_int`. It is never truncated.

What the `Result` form returns:

| Situation | Result | Logged |
|---|---|---|
| A value of the getter's type | `Ok(Some(value))` | no |
| The key exists, but no rule matched | `Ok(None)` | no |
| Missing key | `Err(EvalError::NotFound)` | no |
| Client has no config yet (`OnInitFailure::Continue`) | `Err(EvalError::NotReady)` | once per key |
| Value of another type | `Err(EvalError::TypeMismatch { .. })` | once per key |
| Malformed stored or ENV_VAR value | `Err(EvalError::UnableToCoerce { .. })` | once per key |
| ENV_VAR not set | `Err(EvalError::MissingEnvVar { .. })` | once per key |
| Secret cannot be decrypted | `Err(EvalError::UnableToDecrypt { .. })` | once per key |

The `_or` form returns your default in every row except the first, and logs
the same warnings. `is_enabled` returns false for everything except
`Ok(Some(true))`. It also logs one WARN per key for a missing key or a flag
with no matching rule, so a typo in a flag name shows up in your logs.

```rust,no_run
use quonfig::{Client, Contexts, EvalError};

fn max_jobs(client: &Client, ctx: &Contexts) -> i64 {
    match client.get_int("max-jobs-per-second", Some(ctx)) {
        Ok(Some(n)) => n,
        Ok(None) => 10,
        Err(e) if e.is_not_found() => 10,
        Err(e @ EvalError::TypeMismatch { .. }) => {
            eprintln!("max-jobs-per-second is misconfigured: {e}");
            10
        }
        Err(e) => {
            eprintln!("max-jobs-per-second: {e}");
            10
        }
    }
}
```

The other getters work the same way:

```rust,no_run
use std::time::Duration;
use quonfig::Client;

fn settings(client: &Client) {
    let ratio = client.get_float_or("sampling.ratio", None, 0.1);
    let hosts = client.get_string_list_or("cache.hosts", None, vec!["localhost".to_owned()]);
    let timeout = client.get_duration_or("http.timeout", None, Duration::from_secs(5));
    let slack = client.get_json_or("slack.bot.config", None, serde_json::json!({}));
    println!("{ratio} {hosts:?} {timeout:?} {slack}");
}
```

To read a JSON config into your own type, deserialize the value with
`serde_json::from_value(client.get_json_or(key, ctx, serde_json::Value::Null))`.

`evaluate_details` returns the value along with its `Reason`, variant and flag
metadata. When there is no value, it also returns an `ErrorCode`. This is the
record an OpenFeature provider needs:

```rust,no_run
use quonfig::{Client, Reason};

fn explain(client: &Client) {
    let details = client.evaluate_details("new-checkout", None);
    if details.reason() == Reason::Error {
        println!("no value: {:?} {:?}", details.error_code(), details.error_message());
    } else {
        println!("{:?} via {}", details.value(), details.variant());
    }
}
```

## If Quonfig is unreachable at startup

While delivery is unreachable, `build()` retries with backoff for up to
`init_timeout` (default 10s) and logs at WARN. What happens next is set by
`on_init_failure`:

| Policy | At the timeout |
|---|---|
| `OnInitFailure::Fail` (default) | `build()` returns `Err(BuildError::Init(..))`. No client exists, so your process exits and your orchestrator's restart is the retry. |
| `OnInitFailure::Wait` | `build()` keeps blocking and retrying until a config arrives, logging a WARN every 30s. |
| `OnInitFailure::Continue` | `build()` returns a client with no config and logs an ERROR. It keeps retrying in the background. Until it heals, the `_or` getters return your defaults, the `Result` getters return `Err(EvalError::NotReady)`, and `is_ready()` is false. |

If every delivery host rejects the SDK key (401, 403, 404 or 410), the policy
acts at once instead of waiting for the timeout. `Fail` returns
`Err(BuildError::Init(..))` with reason `InitErrorReason::Unauthorized`. `Continue` returns its
not-ready client and logs an ERROR. `Wait` logs one ERROR and keeps blocking,
because the key may be provisioned late.

An `init_timeout` of zero runs exactly one attempt, then applies the policy. It
does not mean "no deadline".

```rust,no_run
use std::time::Duration;
use quonfig::{BuildError, Client, OnInitFailure};

fn connect() -> Client {
    let built = Client::builder()
        .on_init_failure(OnInitFailure::Fail) // the default
        .init_timeout(Duration::from_secs(10))
        .build();
    match built {
        Ok(client) => client,
        Err(BuildError::Init(e)) => {
            // reason: Timeout | Unavailable | Unauthorized
            eprintln!("quonfig: {} after {:?} ({} attempts): {e}", e.reason(), e.elapsed(), e.attempts());
            std::process::exit(1);
        }
        Err(e) => {
            // BuildError::Config: invalid settings, or neither an SDK key nor a datadir.
            // BuildError::Datadir: the local workspace did not load.
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
```

With `Continue`, wire your readiness probe to `client.is_ready()`, or block
until the client is ready with `wait_for_ready(Some(timeout))` (or
`wait_for_ready_async`). Getters never wait for initialization.

`build()` checks its settings before doing any I/O. An empty SDK key, a zero
telemetry interval, or neither an SDK key nor a datadir returns
`Err(BuildError::Config(..))`.

## Contexts

Rules target properties of named contexts such as `user`, `team` or `device`.
A `Contexts` value holds any number of them:

```rust,no_run
use quonfig::{ContextValue, Contexts};

fn request_context(user_id: &str, plan: &str, seats: i64) -> Contexts {
    Contexts::new()
        .with("user", [("key", user_id), ("plan", plan)])
        .with("team", [
            ("key", ContextValue::from("t-42")),
            ("seats", ContextValue::from(seats)),
            ("beta", ContextValue::from(true)),
            ("regions", ContextValue::from(vec!["us", "eu"])),
        ])
}
```

Contexts come in three tiers. A newer tier replaces a whole named context, and
the named contexts it does not mention are kept:

1. **Global context**, set once on the builder.
2. **Bound context**, set with `client.with_context(ctx)`. This returns a
   `BoundClient` whose getters take no context argument. Each further
   `with_context` call merges over the last.
3. **Per-call context**, the `Option<&Contexts>` argument of every `Client`
   getter.

```rust,no_run
use quonfig::{Client, Contexts};

fn main() -> Result<(), quonfig::BuildError> {
    let client = Client::builder()
        .global_context(Contexts::new().with("host", [("name", "web-1"), ("region", "us-east-1")]))
        .build()?;

    // Per request: bind the user once, then read without passing context.
    let request = client.with_context(Contexts::new().with("user", [("key", "u-123")]));
    let on = request.is_enabled("new-checkout");
    let limit = request.get_int_or("api.rate-limit", 100);

    // Just in time: a context for one read.
    let team = Contexts::new().with("team", [("key", "t-42")]);
    let theme = client.get_string_or("ui.theme", Some(&team), "light");
    println!("{on} {limit} {theme}");
    Ok(())
}
```

Use the `key` property of a context to identify it. Weighted rollouts hash it,
and telemetry uses it to pick example contexts.

On a developer machine where `qfg login` has run, the SDK adds
`quonfig-user.email` from `~/.quonfig/tokens.json` under the global context.
This lets `qfg override` flip a flag for just you. A production server has no
tokens file, so this does nothing there. To turn it off, use
`quonfig_user_context(false)` or set `QUONFIG_DEV_CONTEXT=false`.

## Secrets

A [secret](https://docs.quonfig.com/docs/explanations/features/secret-management)
is read like any string config. The SDK decrypts it in your process, on every
read, with the private key in the environment variable that the stored value
names (for example `QUONFIG_KEYSET_PROD`):

```rust,no_run
use quonfig::{Client, EvalError};

fn database_password(client: &Client) -> Option<String> {
    match client.get_string("database.password", None) {
        Ok(value) => value,
        Err(EvalError::UnableToDecrypt { class, .. }) => {
            // The message names the keyset and fingerprint it needed, never key material.
            eprintln!("cannot decrypt database.password: {class:?}");
            None
        }
        Err(e) => {
            eprintln!("database.password: {e}");
            None
        }
    }
}
```

If the keyset variable is missing or does not hold the right key, only that
read fails. Startup and every other config are unaffected. If a broken secret
must stop your service, check the error and fail on it.

This release reads `qf1` secrets only. A
[post-quantum `qf2:`](https://docs.quonfig.com/docs/explanations/features/secret-management#post-quantum-secrets)
value fails that read with `Qf1ErrorClass::UnsupportedVersion`, and the client
skips `qf2-priv-` entries in a keyset with one WARN. `qfg` 0.18.0 and newer
create only qf2 keys, so a Rust service can read secrets only from a keyset
made by an older `qfg`, and only until that keyset is rotated.

By default, keysets and ENV_VAR-provided config values are read from the
process environment. To read them from somewhere else, use `env_lookup`:

```rust,no_run
use std::collections::HashMap;
use quonfig::Client;

fn with_vault(secrets: HashMap<String, String>) -> Result<Client, quonfig::BuildError> {
    Client::builder()
        .env_lookup(move |name| secrets.get(name).cloned())
        .build()
}
```

## Telemetry

By default, the SDK sends two kinds of telemetry: evaluation summaries (how
often each config and rule was served) and context data (the names and types
of your context properties, plus occasional examples). The Quonfig app uses
them to show flag usage and suggest rule targets. Telemetry runs on the SDK
thread. A getter never waits on it.

```rust,no_run
use std::time::Duration;
use quonfig::{Client, ContextTelemetryMode};

fn main() -> Result<(), quonfig::BuildError> {
    let client = Client::builder()
        .collect_evaluation_summaries(true)
        // None | Shapes | PeriodicExample (the default)
        .context_telemetry_mode(ContextTelemetryMode::Shapes)
        .telemetry_sync_interval(Duration::from_secs(60))
        .build()?;

    // Sends what has been collected so far, without waiting for the next interval.
    client.flush();
    Ok(())
}
```

`all_telemetry_disabled()` turns all of it off. Telemetry is sent only when
the client has an SDK key. The limits on retained batches and on distinct
summaries and contexts have their own builder setters (`telemetry_max_*`), with
the same defaults as every Quonfig server SDK.

## Shutdown

Call `close()` (or `close_async().await`) when your process shuts down. It
stops the stream and the poller, then sends the last telemetry window, bounded
by 5 seconds. Calling it more than once is safe. After `close()`, getters keep
answering from the config the client holds. When the last `Client` handle is
dropped, the background threads stop too, but the last telemetry window is not
sent.

`on_config_update` runs after every config install, on the SDK's
`quonfig-callbacks` thread. Calls run one at a time, in install order. The
callback may call getters, `refresh()` or `close()`. A callback that captures
a `Client` keeps the client alive forever, so capture a `WeakClient` instead:

```rust,no_run
use std::sync::{Arc, OnceLock};
use quonfig::{Client, WeakClient};

fn main() -> Result<(), quonfig::BuildError> {
    let slot: Arc<OnceLock<WeakClient>> = Arc::new(OnceLock::new());
    let in_callback = Arc::clone(&slot);

    let client = Client::builder()
        .on_config_update(move || {
            // Empty until set below, and after the client has been dropped.
            if let Some(client) = in_callback.get().and_then(WeakClient::upgrade) {
                let theme = client.get_string_or("ui.theme", None, "light");
                println!("config updated; theme is now {theme}");
            }
        })
        .build()?;
    let _ = slot.set(client.downgrade());

    // ... serve ...

    client.close();
    Ok(())
}
```

A panic in the callback is caught and logged at ERROR, and later calls still
run.

## Logging

The SDK logs through the [`log`](https://docs.rs/log) facade with target
`quonfig`. Install any `log` backend (`env_logger`, `tracing-log`, ...) to see
its messages. A typical client logs a few INFO lines at startup and is quiet
after that. WARNs mean a config read fell back to your default, or delivery is
degraded.

### Dynamic log levels

A `log_level` config, such as `log-level.my-app`, holds `TRACE`, `DEBUG`,
`INFO`, `WARN`, `ERROR` or `FATAL`. Its rules can target individual loggers.
Name the config with `logger_key`, then ask `should_log_path` before logging:

```rust,no_run
use quonfig::{Client, LogLevel};

fn main() -> Result<(), quonfig::BuildError> {
    let client = Client::builder().logger_key("log-level.my-app").build()?;

    // Evaluates log-level.my-app with quonfig-sdk-logging.key = "my_app::auth".
    if client.should_log_path("my_app::auth", LogLevel::Debug, None) {
        println!("debug detail");
    }

    // Or read a specific log-level config directly.
    let verbose = client.should_log("log-level.worker", LogLevel::Trace, None);
    println!("{verbose}");
    Ok(())
}
```

Both fail open: a missing or unreadable config returns `true`. Set levels with
`qfg log-level log-level.my-app --target=my_app::auth --value=DEBUG`.
`LogLevel` implements `FromStr` (case-insensitive) and `Ord`.

## Panics

Every getter is a panic boundary. If evaluation panics, the getter catches it,
logs an ERROR, and returns your default (`EvalError::General` in the `Result`
form). Rust still runs the process panic hook for a caught panic, so you may
see a `thread '...' panicked at` line on stderr, or an event in a panic
reporter such as Sentry, even though your code kept running.

`should_log_path` on a client built without `logger_key` panics outside that
boundary, on the first call. It is a programmer error that shows up in
development.

## Datadir mode (offline and tests)

To evaluate without the network, point the client at a local Quonfig workspace
(see [Local Workspace](https://docs.quonfig.com/docs/explanations/concepts/local-workspace))
and choose an environment:

```rust,no_run
use quonfig::Client;

fn main() -> Result<(), quonfig::BuildError> {
    let client = Client::builder()
        .datadir("./quonfig-workspace")
        .environment("development") // or QUONFIG_ENVIRONMENT
        .build()?;
    println!("{}", client.get_string_or("ui.theme", None, "light"));
    Ok(())
}
```

A datadir client loads once, in `build()`, and does not contact the delivery
service. It sends telemetry only if you also give it an SDK key.

## Delivery and diagnostics

The SDK fetches from `https://primary.quonfig.com` and fails over to
`https://secondary.quonfig.com`. It streams updates from
`https://stream.primary.quonfig.com`. Set `QUONFIG_DOMAIN` to change the
domain, or pass both URLs to `api_urls([..])`. A single URL turns failover off,
and the SDK logs a warning at startup.

These read-only methods report the client's delivery state:
`connection_state()`, `resolved_from()` (which host served the config you
hold), `last_successful_refresh()`, `held_generation()`,
`config_install_count()`, `sse_failed_over_to_secondary()` and
`fallback_poller_active()`. `refresh()` fetches config now.

## License

MIT

## Development

Tests read the shared integration-test-data suites. Check out
`quonfig/integration-test-data` next to this repo at the tag pinned in
`.github/workflows/test.yaml`, or point `QUONFIG_ITD_DIR` at a checkout, then:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo deny check
```

`cargo test --doc` compiles every Rust snippet in this README.
