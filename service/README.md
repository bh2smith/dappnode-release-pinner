# Service

The restricted pinning service, written in Rust, that verifies a release and pins it to the local IPFS node. See [the design](../docs/design.md).

Not implemented yet.

## Layout

Each module has one owner task, so parallel work rarely touches the same file.

- `src/api.rs`: request, response and error types ([docs/api.md](../docs/api.md)).
- `src/config.rs`: loading and validating the YAML package rules ([config.example.yaml](config.example.yaml)).
- `src/auth.rs`: OIDC verification and authorization (Task 3).
- `src/fetch.rs`: fetching and verifying a release (Task 4).
- `src/pin.rs`: pinning to Kubo, records and retries (Tasks 5 and 6).

Check a configuration file with `cargo run -- config.example.yaml`.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

The pinning tests start a real offline Kubo daemon. Put `ipfs` on `PATH` or set `KUBO_BIN`; CI installs the version in `.github/workflows/ci.yml`.
