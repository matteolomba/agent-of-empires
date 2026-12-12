"""Regenerate the golden files from the regia v1 Python registry.

Usage (from the fork root, with the v1 scripts available):

    python3 tests/fixtures/regia/golden/regenerate.py \
        /path/to/ambiente/shared/skills/_core/regia/scripts

The Rust test `matches_the_v1_python_output_on_the_golden_fixture` compares
its own output with these files, normalizing the fixture root to `<ROOT>`.
"""

import json
import sys
from datetime import date
from pathlib import Path

if len(sys.argv) != 2:
    sys.exit(__doc__)

sys.path.insert(0, sys.argv[1])
import regia_registro as r  # noqa: E402

root = Path(__file__).resolve().parents[1]

# The date the archived-change windows are computed against.
TODAY = date(2026, 12, 12)


def norm(value):
    if isinstance(value, dict):
        return {k: norm(v) for k, v in value.items()}
    if isinstance(value, list):
        return [norm(v) for v in value]
    if isinstance(value, str):
        return value.replace(str(root), "<ROOT>")
    return value


registry = r.build_registry([root])
archived = r.scan_archived([root], TODAY)
report = r.impatto(registry, "change-uno", "")

out = Path(__file__).resolve().parent
for name, doc in (("registry", registry), ("archived", archived), ("impatto", report)):
    (out / f"{name}.json").write_text(
        json.dumps(norm(doc), indent=1, sort_keys=True) + "\n", encoding="utf-8"
    )
print(f"golden files written under {out}")
