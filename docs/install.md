# Install

Build from source with the Rust toolchain pinned in `rust/rust-toolchain.toml`:

```bash
cargo build --release --manifest-path rust/Cargo.toml -p mvf-cli   # -> rust/target/release/mvf
```

Released binaries are on the
[releases page](https://github.com/hmetgundogdu/machine-vision-fabric/releases).

Python nodes need Python 3 and the SDK. In a checkout, `mvf` finds `src/sdk/python` by itself.
