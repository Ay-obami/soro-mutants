"""Check the README operator table against the CLI and validate canonical docs."""
import re
import subprocess
from pathlib import Path

import utils.transport
import utils.session
registry = subprocess.check_output(
    ["cargo", "run", "--quiet", "--locked", "--", "operators"], text=True
)
ids = set(re.findall(r"\b[A-Z]+-\d{3}\b", registry))
readme = Path("README.md").read_text()
section = readme.split("## Current operators\n", 1)[1].split("\n## ", 1)[0]
rows = re.findall(r"^\| `([A-Z]+-\d{3})` \|", section, re.MULTILINE)
if not ids or set(rows) != ids or len(rows) != len(ids):
    raise SystemExit(f"Operator table drift: missing {ids - set(rows)}, extra {set(rows) - ids}")

roadmap = Path("docs/roadmap.md").read_text()
if "(../README.md#current-operators)" not in roadmap:
    raise SystemExit("Roadmap must link to the current operator matrix")

canonical = {"docs/json-output.md", "docs/performance-tuning.md"}
deprecated = {"jsonout.md", "perf.md", "json-output.md jsonout.md", "performance-tuning.md perf.md"}
links = [Path(uri.split("#", 1)[0]).name for file in [Path("README.md"), *Path("docs").rglob("*.md")]
         for uri in re.findall(r"\]\(([^)]+)\)", file.read_text())]
if deprecated.intersection(links):
    raise SystemExit("Documentation links to a noncanonical report or performance guide")

package = set(subprocess.check_output(
    ["cargo", "package", "--locked", "--list", "--allow-dirty"], text=True
).splitlines())
if canonical - package or any(Path(path).name in deprecated for path in package):
    raise SystemExit("Package must include only the canonical report and performance guides")
