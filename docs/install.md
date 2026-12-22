# Install

Build from source with the Rust toolchain pinned in `rust/rust-toolchain.toml`:

```bash
cargo build --release --manifest-path rust/Cargo.toml -p mvf-cli   # -> rust/target/release/mvf
```

Released binaries are on the
[releases page](https://github.com/hmetgundogdu/machine-vision-fabric/releases).

Python nodes need no installed Python: the first `mvf run` downloads a pinned CPython with `curl`
and `tar` (both part of Windows 10 and later) and checks it. Without network access to GitHub, put
the archive where the error message says, or set `MVF_PYTHON`.
