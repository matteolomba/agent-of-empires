"""Parity harness: run the v1 read-only tick on the shared fixture.

Usage (Windows python or any python3):
    python .git/parity_tick.py [--write-expected] [--scripts DIR] [--fixture DIR]

Defaults: scripts = ambiente v1 regia scripts, fixture = tests/fixtures/regia/parity
relative to the fork root (parent of .git). Prints normalized proposals as
sorted-key JSON. --write-expected also writes that JSON to expected.json.
The tick runs with an empty coda and a fake runner, so it never sends and
never notifies (idle remembered for 10 min < the 120 min stuck threshold).
"""
import argparse
import json
import os
import sys
import tempfile
import types
from datetime import datetime
from pathlib import Path


def _stub_fcntl() -> None:
    if "fcntl" in sys.modules:
        return
    try:
        import fcntl  # noqa: F401
        return
    except ImportError:
        stub = types.ModuleType("fcntl")
        stub.LOCK_EX = 2
        stub.LOCK_UN = 8
        stub.flock = lambda *a, **k: None
        sys.modules["fcntl"] = stub


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--write-expected", action="store_true")
    ap.add_argument("--scripts", default=str(
        Path("D:/Cartelle/Officina/toolkit/ambiente/shared/skills/_core/regia/scripts")))
    ap.add_argument("--fixture", default="")
    args = ap.parse_args()

    # The script lives in the fixture directory; fall back to the fork root
    # layout when run from a copy elsewhere (e.g. .git/).
    here = Path(__file__).resolve().parent
    fork_root = here.parent.parent.parent.parent
    fixture_dir = (
        Path(args.fixture)
        if args.fixture
        else here
        if (here / "input.json").is_file()
        else fork_root / "tests/fixtures/regia/parity"
    )
    inp = json.loads((fixture_dir / "input.json").read_text(encoding="utf-8"))

    _stub_fcntl()
    sys.path.insert(0, args.scripts)
    import regia_supervisore as sup

    ora = datetime.fromisoformat(inp["ora"])
    sessioni = inp["sessioni"]

    def runner(cmd, timeout=10.0):
        if cmd[:3] == ["hc", "ls", "--json"]:
            terminals = [
                {
                    "address": s["id"],
                    "state": "live",
                    "status": s["stato"],
                    "cwd": s["cwd"],
                    "where": s.get("nome", ""),
                    "agent": "parity-agent",
                }
                for s in sessioni
            ]
            return 0, json.dumps({"terminals": terminals}), ""
        if cmd[:2] == ["collie", "sessions"]:
            return 0, json.dumps({"rows": []}), ""
        return 1, "", f"parity harness: unexpected command {cmd!r}"

    with tempfile.TemporaryDirectory(prefix="regia-parity-") as td:
        tmp = Path(td)
        os.environ["REGIA_HOME"] = str(tmp)
        state_path = tmp / "supervisore.json"
        stato = dict(inp["stato"])
        stato.setdefault("storia", [])
        state_path.write_text(json.dumps(stato, ensure_ascii=False), encoding="utf-8")
        result = sup.tick_loop(
            runner=runner,
            registro=inp["registro"],
            impatto_fn=None,
            state_path=state_path,
            adesso=ora,
        )
        if not result.get("completo"):
            print(json.dumps({"completo": False, "proposte": []}, indent=1, sort_keys=True))
            return 1
        after = json.loads(state_path.read_text(encoding="utf-8"))

    proposte = [
        {
            "id": p["id"],
            "sessione": p["sessione"],
            "progetto": p["progetto"],
            "change": p["change"],
            "fetta": p["fetta"],
            "titolo": p.get("titolo", ""),
            "collisioni_basse": p.get("collisioni_basse", 0),
            "collisioni_alte": p.get("collisioni_alte", 0),
        }
        for p in after.get("proposte", [])
    ]
    proposte.sort(key=lambda p: p["id"])
    out = {"proposte": proposte}
    text = json.dumps(out, indent=1, sort_keys=True, ensure_ascii=False) + "\n"
    if args.write_expected:
        (fixture_dir / "expected.json").write_text(text, encoding="utf-8")
    sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
