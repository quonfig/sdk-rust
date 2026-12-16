# quonfig (Rust)

Quonfig SDK for Rust: feature flags, live config, and dynamic log levels.

Under construction. The design is in the Quonfig project plan `plans/2026-12-15-sdk-rust.md`.
The crate is not yet published to crates.io.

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
