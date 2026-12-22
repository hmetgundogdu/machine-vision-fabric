"""The CLI and every SDK carry one version (docs/versioning.md). With a tag argument, that too."""
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent


def found(file, pattern):
    match = re.search(pattern, (root / file).read_text(encoding="utf-8-sig"), re.M | re.S)
    if not match:
        sys.exit(f"{file}: no version")
    return match.group(1)


version = found("rust/Cargo.toml", r'^\[workspace\.package\][^\[]*?^version = "([^"]+)"')
python = version.replace("-rc.", "rc")
others = {
    "src/sdk/python/pyproject.toml": (r'^version = "([^"]+)"', python),
    "src/sdk/python/mvf_sdk/__init__.py": (r'^__version__ = "([^"]+)"', python),
    "src/sdk/cpp/CMakeLists.txt": (r"^project\(mvf_sdk_cpp[^)]*VERSION ([0-9.]+)\)", version.split("-")[0]),
    "src/sdk/dotnet/Mvf.Worker/Mvf.Worker.csproj": (r"<Version>([^<]+)</Version>", version),
}
wrong = [
    f"{file}: {found(file, pattern)}, expected {expected}"
    for file, (pattern, expected) in others.items()
    if found(file, pattern) != expected
]
if len(sys.argv) > 1 and sys.argv[1] != f"v{version}":
    wrong.append(f"tag {sys.argv[1]}, but rust/Cargo.toml says {version}")
print("\n".join(wrong) if wrong else f"version {version}")
sys.exit(1 if wrong else 0)
