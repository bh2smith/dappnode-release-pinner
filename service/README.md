# Service

The restricted pinning service, written in Rust, that verifies a release and pins it to the local IPFS node. See [the design](../docs/design.md).

Not implemented yet.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```
