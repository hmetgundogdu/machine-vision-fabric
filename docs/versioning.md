# Versions

The CLI and the Python, C++ and C# SDKs have **one version**: the release tag without the `v`.

- The source of truth is `version` in `rust/Cargo.toml`.
- `src/sdk/python/pyproject.toml`, `mvf_sdk.__version__`, the C++ default in
  `src/sdk/cpp/CMakeLists.txt` and the C# project carry the same number.
- `tools/check_version.py` fails CI when they differ, and the release workflow refuses a tag that
  does not match.
- A pre-release is `X.Y.Z-rc.N`. Python spells it `X.Y.ZrcN`; CMake keeps only `X.Y.Z`.
