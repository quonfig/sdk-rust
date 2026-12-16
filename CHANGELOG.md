# Changelog

All notable changes to this crate are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crate
follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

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
  ENV_VAR values are read (default: the process environment). Typed getters
  come next.
