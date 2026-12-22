"""Fail on a relative Markdown link that points at nothing."""
import re
import subprocess
import sys
from pathlib import Path
from urllib.parse import unquote

root = Path(__file__).resolve().parent.parent
files = subprocess.run(
    ["git", "ls-files", "--cached", "--others", "--exclude-standard", "*.md"],
    cwd=root, capture_output=True, text=True, check=True,
).stdout.splitlines()

broken = []
for name in files:
    path = root / name
    if not path.exists():
        continue
    fenced = False
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if line.lstrip().startswith("```"):
            fenced = not fenced
        if fenced:
            continue
        for target in re.findall(r"\]\(([^)\s]+)\)", re.sub(r"`[^`]*`", "", line)):
            if re.match(r"[a-z]+:", target) or target.startswith("#"):
                continue
            file = unquote(target.split("#")[0])
            if not (path.parent / file).exists():
                broken.append(f"{name}:{number}: {target}")

print("\n".join(broken) if broken else f"{len(files)} files, no broken links")
sys.exit(1 if broken else 0)
