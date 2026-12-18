#!/usr/bin/env python3
"""Score native llama.cpp /v1/systemone decision models on Ghost's exact 40-case triage harness."""
import argparse, json, sys, time, urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ghost_triage_eval as g


def to_systemone_questions(questions):
    out = {}
    for qid, q in questions.items():
        entry = dict(q)
        if entry["type"] == "bool":
            entry["type"] = "noul"
        out[qid] = entry
    return out


def parse_answers(raw, questions):
    out = {}
    for qid, q in questions.items():
        a = raw[qid]
        t = q["type"]
        if t == "bool":
            prob = a.get("noul") if a.get("noul") is not None else a.get("probability")
            out[qid] = {"type": "bool", "probability": float(prob)}
        elif t == "score":
            sc = float(a.get("score"))
            out[qid] = {"type": "score", "score": sc, "raw_score": sc}
        else:
            out[qid] = {"type": "choice", "choice": a["choice"], "probabilities": a.get("probabilities", {})}
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", default="http://127.0.0.1:8096")
    ap.add_argument("--model", required=True)
    ap.add_argument("--out")
    args = ap.parse_args()

    # Check /v1/models first to verify native decisions modality
    with urllib.request.urlopen(args.root.rstrip("/") + "/v1/models", timeout=30) as r:
        models_meta = json.loads(r.read())
    print("/v1/models:", json.dumps(models_meta, ensure_ascii=False)[:300])

    wire_qs = to_systemone_questions(g.AMBIENT_QUESTIONS)
    rows = []
    by_group = {}
    critical_errors = 0

    for case in g.CASES:
        t0 = time.perf_counter()
        err = None
        ans = None
        try:
            body = g.post(args.root, "/v1/systemone", {
                "model": args.model,
                "state": case["state"],
                "questions": wire_qs,
            })
            ans = parse_answers(body["answers"], g.AMBIENT_QUESTIONS)
        except Exception as e:
            err = str(e)
        secs = time.perf_counter() - t0
        if err:
            fails, auto_arch = [f"ERR: {err}"], False
        else:
            fails, auto_arch = g.check_case(case, ans)
        if "CRITICAL_FALSE_AUTO_ARCHIVE" in fails:
            critical_errors += 1
        passed = not fails
        grp = case["group"]
        by_group.setdefault(grp, [0, 0])
        by_group[grp][0] += int(passed)
        by_group[grp][1] += 1
        rows.append({"id": case["id"], "group": grp, "passed": passed, "fails": fails, "seconds": round(secs, 4), "answers": ans})
        if ans:
            print(f"{'ok  ' if passed else 'FAIL'} {case['id']:<24} {secs*1000:6.0f}ms  keep={ans['keep']['probability']:.2f} act={ans['action']['choice']:<7} clear={ans['auto_clear']['probability']:.2f} risk={ans['safety_risk']['probability']:.2f} blk={ans['block_sender']['probability']:.2f} pri={ans['priority']['score']:.1f}  {' '.join(fails)}")
        else:
            print(f"FAIL {case['id']:<24} {secs*1000:6.0f}ms  {' '.join(fails)}")

    total_ok = sum(r["passed"] for r in rows)
    med_s = sorted(r["seconds"] for r in rows)[len(rows) // 2]
    print(f"\n=== {args.model} SYSTEMONE GHOST TRIAGE SUMMARY ===")
    for grp, (ok, n) in by_group.items():
        print(f"  {grp:<12} {ok}/{n}")
    print(f"  TOTAL        {total_ok}/{len(rows)}  critical_false_auto_archive={critical_errors}  median={med_s*1000:.0f}ms/item")
    if args.out:
        Path(args.out).write_text(json.dumps({
            "model": args.model,
            "total_ok": total_ok,
            "total": len(rows),
            "critical_false_auto_archive": critical_errors,
            "median_ms": round(med_s * 1000, 1),
            "by_group": by_group,
            "rows": rows,
        }, indent=2))


if __name__ == "__main__":
    main()
