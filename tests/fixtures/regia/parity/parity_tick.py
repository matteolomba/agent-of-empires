"""Parity harness: run the v1 read-only tick on the shared fixture.

Usage (Windows python or any python3):
    python parity_tick.py [--fixture-input FILE] [--expected FILE]
                          [--write-expected] [--scripts DIR] [--fixture DIR]

Defaults: scripts = ambiente v1 regia scripts, fixture = this directory.
--fixture-input defaults to input.json in the fixture dir; the expected file
defaults to the sibling with "input" replaced by "expected"
(input-scadenza.json -> expected-scadenza.json). --expected with no
--write-expected compares byte for byte and exits 2 on mismatch.
Prints the normalized tick outcome as sorted-key JSON: proposte, transizioni,
segnalazioni/ferme, azioni (fake-runner dispatches), coda risultante,
inviate, scadute. The runner is fake: `hc send` and notification commands
are recorded and succeed, nothing is actually sent or notified.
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
    ap.add_argument("--fixture-input", default="")
    ap.add_argument("--expected", default="")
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
    input_path = Path(args.fixture_input) if args.fixture_input else fixture_dir / "input.json"
    if args.expected:
        expected_path = Path(args.expected)
    elif input_path.name.startswith("input"):
        expected_path = input_path.with_name("expected" + input_path.name[len("input"):])
    else:
        expected_path = input_path.with_name("expected.json")
    inp = json.loads(input_path.read_text(encoding="utf-8"))

    _stub_fcntl()
    sys.path.insert(0, args.scripts)
    import regia_supervisore as sup

    ora = datetime.fromisoformat(inp["ora"])
    sessioni = inp["sessioni"]

    dispatches: list[dict] = []
    notifiche: list[dict] = []

    # Optional fixture field `invio_fallisce: true`: the fake `hc send`
    # fails (rc 1) instead of succeeding, exercising the v1 dispatch
    # `errore` branch. Absent/false = the send succeeds.
    invio_fallisce = bool(inp.get("invio_fallisce"))

    def runner(cmd, timeout=10.0):
        if cmd[:2] == ["hc", "send"] and len(cmd) >= 4:
            if invio_fallisce:
                dispatches.append(
                    {"sessione": cmd[2], "prompt": cmd[3], "esito": "errore"}
                )
                return 1, "", "hc send fallito (parity fake)"
            dispatches.append(
                {"sessione": cmd[2], "prompt": cmd[3], "esito": "inviato"}
            )
            return 0, "", ""
        if cmd[:4] == ["collie", "hill", "post", "sessione ferma"] and len(cmd) >= 6:
            notifiche.append({"oggetto": cmd[3], "messaggio": cmd[5]})
            return 0, "", ""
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
        # Optional fixture field `dispatch_log`: prior v1 dispatch records
        # (one JSON object per line) seeded into REGIA_HOME so the v1
        # `in_flight` set sees them, exactly as a previous tick's `hc send`
        # left them. Absent/empty = no prior dispatch.
        dispatch_log = inp.get("dispatch_log") or []
        if dispatch_log:
            lines = "".join(
                json.dumps(rec, ensure_ascii=False, sort_keys=True) + "\n"
                for rec in dispatch_log
            )
            (tmp / "dispatch.log.jsonl").write_text(lines, encoding="utf-8")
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

    coda = [
        {
            "id": v["id"],
            "stato": v.get("stato", ""),
            "tentativi": int(v.get("tentativi", 0)),
            "ultimo_esito": v.get("ultimo_esito", ""),
        }
        for v in after.get("coda", [])
    ]
    coda.sort(key=lambda v: v["id"])

    azioni = []
    for d in dispatches:
        prompt = d["prompt"]
        fetta = prompt[len("Fetta "):].split(":", 1)[0] if prompt.startswith("Fetta ") else ""
        voce = next(
            (
                v
                for v in after.get("coda", [])
                if v.get("sessione") == d["sessione"] and v.get("fetta") == fetta
            ),
            {},
        )
        azioni.append(
            {
                "voce": voce.get("id", ""),
                "sessione": d["sessione"],
                "progetto": voce.get("progetto", ""),
                "change": voce.get("change", ""),
                "fetta": fetta,
                "esito": d.get("esito", "inviato"),
            }
        )
    azioni.sort(key=lambda a: a["voce"])

    segnalazioni = []
    for sid in sorted(result.get("ferme", [])):
        cwd = str(after.get("sessioni", {}).get(sid, {}).get("cwd", ""))
        msg = next(
            (n["messaggio"] for n in notifiche if sid in n["messaggio"]),
            f"Sessione {sid} ferma in {cwd}",
        )
        segnalazioni.append({"sessione": sid, "cwd": cwd, "messaggio": msg})

    transizioni = [
        {"sessione": t["sessione"], "da": t.get("da", ""), "a": t.get("a", "")}
        for t in result.get("transizioni", [])
    ]
    transizioni.sort(key=lambda t: t["sessione"])

    out = {
        "azioni": azioni,
        "coda": coda,
        "ferme": sorted(result.get("ferme", [])),
        "ferma_segnalata": {
            sid: bool(info.get("ferma_segnalata", False))
            for sid, info in sorted(after.get("sessioni", {}).items())
        },
        "inviate": sorted(result.get("inviate", [])),
        "proposte": proposte,
        "scadute": sorted(result.get("scadute", [])),
        "segnalazioni": segnalazioni,
        "transizioni": transizioni,
    }
    text = json.dumps(out, indent=1, sort_keys=True, ensure_ascii=False) + "\n"
    if args.write_expected:
        expected_path.write_text(text, encoding="utf-8")
    elif args.expected:
        actual = expected_path.read_text(encoding="utf-8") if expected_path.is_file() else None
        if actual != text:
            print(f"parity mismatch: {expected_path}", file=sys.stderr)
            sys.stdout.write(text)
            return 2
    sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
