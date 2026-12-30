# MVF C++ SDK

The C++ SDK for authoring **MachineVisionFabric** modules. It mirrors the
reference Python SDK (`src/sdk/python/mvf_sdk`) and speaks the exact same wire
protocol, so a C++ module is interchangeable with a Python or .NET
(`src/sdk/dotnet/Mvf.Worker`) one.

- **Control plane**: the module's stdio. Protocol v2, binary frames
  (`protocol/worker-v2.md`), when the engine offers it with `MVF_PROTOCOL=2`; otherwise
  protocol v1, newline-delimited JSON (`protocol/README.md`). One build works with every
  host.
- **Data plane**: a shared-memory arena addressed by `MVF_ARENA_PATH`; payloads are
  typed and byte-based (`[192-byte descriptor | bytes]`), read and written **in place,
  zero copy**. No base64; bytes never travel inline.

Under v2 the SDK protects the channel: it keeps private duplicates of fd 0 and fd 1 for
the protocol (binary mode and non-inheritable on Windows, close-on-exec elsewhere), then
points fd 1 at stderr and fd 0 at the null device. A `printf` from the module or from a
native library then becomes a log line, not channel corruption. `mvf::log()` writes a
JSON line to stderr. A request costs one `read` and one `write`, and a processor's
result carries no JSON.

A module is a small executable that links this SDK. The engine launches it as an
out-of-process node — **no engine changes are required** to add a C++ module.

## Author API

```cpp
#include "mvf/sdk.hpp"
using namespace mvf;

int main() {
    // Processor: frame in -> new frame out (return std::nullopt to drop).
    return run_processor("cpp.invert-transformer",
        [](const Payload& in, const json& meta) -> std::optional<Output> {
            std::string out(in.size, '\0');
            for (size_t i = 0; i < in.size; ++i)
                out[i] = static_cast<char>(255 - in.data[i]);
            return blob(std::move(out));                    // or tensor(bytes, elem, shape)
        });
}
```

Classifiers use `run_classifier(id, fn)` where `fn` returns a `Classification`
(`label` + optional `measurement` / `unit` / `details`). Optional lifecycle hooks —
`on_start` (warmup / readiness), `on_checkpoint`, `on_restore` — are passed via
`ModuleHooks`.

Analyzers use `run_analyzer(id, fn)` where `fn` returns an `AnalysisResult` with any
combination of:
- `frame` — a derived visual payload written back to the shared-memory arena
- `classification` — the optional routing decision
- `value` — structured inference metadata as JSON

## Build

```bash
cmake -S src/sdk/cpp -B build/cpp -DCMAKE_BUILD_TYPE=Release
cmake --build build/cpp
```

Outputs the shared library:

| Platform | Artifact |
|---|---|
| Linux | `libmvf_sdk.so` |
| macOS | `libmvf_sdk.dylib` |
| Windows | `mvf_sdk.dll` (+ import lib `mvf_sdk.lib`) |

plus the `mvf_invert_transformer` and `mvf_mean_analyzer` examples (the analyzer
checkpoints a frame count and deliberately writes to stdout once). The only third-party dependency is the
single-header [`nlohmann/json`](https://github.com/nlohmann/json), fetched at
configure time (or pass `-DMVF_SDK_SYSTEM_JSON=ON` to use an installed copy).

## Requirements

- CMake ≥ 3.16, a C++17 compiler.
- Little-endian host (x86-64 / arm64), matching the on-wire descriptor layout.

## License

Apache-2.0

## Events

What events are, and what delivery promises: [docs/project.md](../../../docs/project.md#events).

```cpp
mvf::subscribe("recipe.get", [](const mvf::json& asked) {     // before run_*()
    return mvf::json{{"thread", "M8"}};                         // a request topic: the answer
});
mvf::publish("door.state", {{"open", true}});                   // never waits
auto answer = mvf::request("store.get", {{"key", "a"}});       // returns at once
if (answer.done()) use(answer.result());
```

`publish_confirmed` says which subscribers took the message. A node without ports runs with
`mvf::run_events(id, hooks)`; `examples/event_node.cpp` is one. `hooks.on_configure` receives the
node's `config`.

`declare_publishes`, `declare_expects` and `declare_replies` give `mvf check` the payload types, as
JSON Schema, to compare with the topics.
