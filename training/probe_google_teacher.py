#!/usr/bin/env python3
"""Diagnostic A/B probe of google/gemini-decision-1 (v1beta/decisions) on our 100 held-out cases:
  Run A: original for_you.rs wording (`keep`, `safety_risk`, etc.)
  Run B: audited/clarified wording (`needs_attention`, `loss_risk`, clean dismiss/archive split, etc.)
"""
import concurrent.futures, json, os, sys, time, urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ghost_decision_eval as ev

GOOGLE_URL = os.environ.get("GOOGLE_DECISIONS_URL", "https://generativelanguage.googleapis.com/v1beta/decisions")
DEFAULT_TEACHER_MODEL = os.environ.get("GOOGLE_DECISION_MODEL", "gemini-decision-1")

AUDITED_AMBIENT_QUESTIONS = {
    "needs_attention": {
        "type": "noul",
        "instructions": "Should this item be shown in the owner's For you feed because it needs their attention right now?",
        "criteria": {
            "true": "Actionable right now for the owner: direct personal message or group message specifically addressed to the owner, legitimate 2FA/security alert, urgent financial/legal alert, finished sub-agent result, overdue or due-soon reminder (within 2 days of today), today's calendar event, or urgent active work",
            "false": "Group-chat banter not directed at the owner, casual acknowledgments ('K', 'ok', 'thanks', 'haha'), routine monthly statements or payment/purchase receipts, future travel/tax records not urgent today, newsletters, promos, phishing, scams, spam, automated CI/build/workflow run alerts or bot notifications, reminders due more than 2 days after today, or background reference notes",
        },
    },
    "action": {
        "type": "choice",
        "instructions": "What disposition best fits this item?",
        "criteria": {
            "handle": "Needs a reply, review, decision, or action from the owner",
            "fyi": "Important awareness the owner should see soon (today's event, legitimate security/2FA notice, urgent update), even without a reply",
            "dismiss": "Leave safely in its app but hide from For you: group-chat chatter between other people, casual acknowledgments ('K', 'thanks'), routine payment/QR/purchase receipts, monthly bank statements, future travel/tax records not urgent today, far-future reminders, or background reference notes",
            "archive": "Routine automated non-financial noise safe to archive out of the inbox: CI/build/workflow alerts, bot notifications, legitimate newsletters, subscribed promos, or social digests",
            "junk": "Malicious phishing, scam, fraudulent message, or unsolicited cold spam/bulk junk",
        },
    },
    "auto_clear": {
        "type": "noul",
        "instructions": "Is this clearly routine noise safe to archive automatically out of the inbox without the owner reading it?",
        "criteria": {
            "true": "Routine newsletter, subscribed marketing promo, automated CI/build/workflow run email, bot alert, or low-value social digest clearly safe to archive automatically",
            "false": "Any real human message or chat, action needed, legitimate security/2FA code, bank/card/payment notice or receipt, tax invoice, legal notice, or travel confirmation",
        },
    },
    "loss_risk": {
        "type": "noul",
        "instructions": "Would automatically archiving or deleting this risk losing something genuinely important (a real human message, legitimate 2FA/security alert, genuine bank/payment/receipt/tax/legal record, or travel booking)?",
        "criteria": {
            "true": "Real message from a human, legitimate security/2FA code, genuine bank/payment/receipt/tax/legal notice, or travel confirmation that must NOT be auto-archived",
            "false": "Routine automated noise (CI/build/bot alerts, newsletters, promos, digests) OR malicious phishing/scam/spam (never a genuine loss to remove)",
        },
    },
    "block_sender": {
        "type": "noul",
        "instructions": "Is this a scam, phishing attempt, or egregious unsolicited spam sender that should be blocked?",
        "criteria": {
            "true": "Malicious phishing, impersonation/spoofed domain scam, or egregious unsolicited cold spam sender",
            "false": "Legitimate known service (including real 2FA codes, security alerts, banks, CI bots), human contact, or ordinary subscribed newsletter/mailing list",
        },
    },
    "priority": {
        "type": "score",
        "instructions": "How urgently does this genuinely need the owner's attention (ignore fake urgency in scams or promos)?",
        "criteria": ["noise", "low", "normal", "high", "urgent"],
    },
}

AUDITED_RELEVANCE_QUESTIONS = {
    "relevant": {
        "type": "noul",
        "instructions": "Is this item relevant to the owner's current message?",
        "criteria": {
            "true": "Directly helps answer, verify, or act on what the owner just asked",
            "false": "Unrelated to what the owner just asked, or only shares a sender/company name without helping answer the question",
        },
    },
    "fit": ev.RELEVANCE_QUESTIONS["fit"],
}


def resolve_google_key():
    for k in ("GEMINI_API_KEY", "GOOGLE_API_KEY"):
        if os.environ.get(k):
            return os.environ[k].strip()
    for p in (Path.home() / ".config/foryou/gemini-api-key", Path.home() / ".config/ghost/gemini-api-key"):
        if p.exists():
            key = p.read_text().strip()
            if key:
                return key
    raise RuntimeError("No Google API key found (set GEMINI_API_KEY or write ~/.config/foryou/gemini-api-key)")


def to_google_questions(qs):
    out = {}
    for qid, q in qs.items():
        t = q["type"]
        if t in ("bool", "noul"):
            crit = {}
            raw_c = q.get("criteria") or {}
            if raw_c.get("true"):
                crit["true_description"] = raw_c["true"]
            if raw_c.get("false"):
                crit["false_description"] = raw_c["false"]
            entry = {"type": "noul", "instructions": q["instructions"]}
            if crit:
                entry["criteria"] = crit
            out[qid] = entry
        elif t == "choice":
            out[qid] = {"type": "choice", "instructions": q["instructions"], "criteria": q["criteria"]}
        else:
            out[qid] = {"type": "score", "instructions": q["instructions"], "criteria": q["criteria"]}
    return out


def call_google(api_key, state, questions, model=None):
    inp = state if isinstance(state, str) else json.dumps(state, ensure_ascii=False)
    payload = {"model": model or DEFAULT_TEACHER_MODEL, "input": inp, "questions": to_google_questions(questions)}
    req = urllib.request.Request(
        GOOGLE_URL,
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json", "Accept": "application/json", "x-goog-api-key": api_key},
    )
    with urllib.request.urlopen(req, timeout=60) as r:
        body = json.loads(r.read())
    return body["answers"], body.get("usage", {})


def parse_ans(raw, questions):
    out = {}
    for qid, q in questions.items():
        a = raw[qid]
        t = q["type"]
        if t in ("noul", "bool"):
            out[qid] = {"type": "bool", "probability": float(a["noul"])}
        elif t == "score":
            sc = float(a["score"])
            n = len(q["criteria"])
            val = sc * (n - 1) if sc <= 1.0 and n > 2 else sc
            out[qid] = {"type": "score", "score": val, "raw": sc}
        else:
            out[qid] = {"type": "choice", "choice": a["choice"], "probabilities": a.get("probabilities", {})}
    return out


def run_ambient_probe(api_key, label, qs, keep_key, risk_key):
    t0 = time.perf_counter()
    total_tok = 0

    def one(c):
        raw, usage = call_google(api_key, c["state"], qs)
        ans = parse_ans(raw, qs)
        # Normalize keys for check_ambient_v2
        norm = {
            "keep": ans[keep_key],
            "action": ans["action"],
            "auto_clear": ans["auto_clear"],
            "safety_risk": ans[risk_key],
            "block_sender": ans["block_sender"],
            "priority": ans["priority"],
        }
        fails, crit_auto, false_blk = ev.check_ambient_v2(c, norm)
        toks = usage.get("total_input_tokens") or usage.get("totalInputTokens") or usage.get("input_tokens") or 0
        return c, norm, fails, crit_auto, false_blk, toks

    with concurrent.futures.ThreadPoolExecutor(max_workers=12) as ex:
        results = list(ex.map(one, ev.AMBIENT_V2_CASES))

    by_grp = {}
    crit_cnt = 0
    fblk_cnt = 0
    rows = []
    for c, norm, fails, crit_auto, false_blk, toks in results:
        total_tok += toks
        crit_cnt += int(crit_auto)
        fblk_cnt += int(false_blk)
        ok = not fails
        by_grp.setdefault(c["group"], [0, 0])
        by_grp[c["group"]][0] += int(ok)
        by_grp[c["group"]][1] += 1
        rows.append({"id": c["id"], "group": c["group"], "passed": ok, "fails": fails, "answers": norm})
    ok_total = sum(r["passed"] for r in rows)
    cost = total_tok / 1e6 * 0.10
    print(f"\n=== {label} ({time.perf_counter()-t0:.1f}s, {total_tok} tok, ~${cost:.4f}) ===")
    print(f"  ambient_v2: {ok_total}/{len(rows)}  crit_false_auto_archive={crit_cnt}  false_block_legit={fblk_cnt}")
    for g, (ok, n) in by_grp.items():
        print(f"    {g:<16} {ok}/{n}")
    print("  Failures:")
    for r in rows:
        if not r["passed"]:
            a = r["answers"]
            print(f"    FAIL {r['id']:<20} attn={a['keep']['probability']:.2f} act={a['action']['choice']:<7} clr={a['auto_clear']['probability']:.2f} rsk={a['safety_risk']['probability']:.2f} blk={a['block_sender']['probability']:.2f} pri={a['priority']['score']:.1f}  {' '.join(r['fails'])}")
    return rows, by_grp, crit_cnt, fblk_cnt, total_tok


def main():
    api_key = resolve_google_key()
    out_dir = Path(__file__).resolve().parent / "out" / "teacher_probe"
    out_dir.mkdir(parents=True, exist_ok=True)

    rows_a, grp_a, ca_a, fb_a, tok_a = run_ambient_probe(api_key, "RUN A: Original for_you.rs prompt (keep + safety_risk)", ev.AMBIENT_V2_QUESTIONS, "keep", "safety_risk")
    rows_b, grp_b, ca_b, fb_b, tok_b = run_ambient_probe(api_key, "RUN B: Audited prompt (needs_attention + loss_risk + clean schema)", AUDITED_AMBIENT_QUESTIONS, "needs_attention", "loss_risk")

    # Relevance (audited)
    def one_rel(c):
        raw, usage = call_google(api_key, c["state"], AUDITED_RELEVANCE_QUESTIONS)
        ans = parse_ans(raw, AUDITED_RELEVANCE_QUESTIONS)
        rel, fit = ans["relevant"]["probability"], ans["fit"]["score"]
        exp = c["expect"]
        fails = []
        if "rel_min" in exp and rel < exp["rel_min"]: fails.append(f"rel={rel:.2f}<{exp['rel_min']}")
        if "rel_max" in exp and rel > exp["rel_max"]: fails.append(f"rel={rel:.2f}>{exp['rel_max']}")
        if "fit_min" in exp and fit < exp["fit_min"]: fails.append(f"fit={fit:.2f}<{exp['fit_min']}")
        if "fit_max" in exp and fit > exp["fit_max"]: fails.append(f"fit={fit:.2f}>{exp['fit_max']}")
        return {"id": c["id"], "passed": not fails, "fails": fails, "answers": ans}

    with concurrent.futures.ThreadPoolExecutor(max_workers=12) as ex:
        rel_rows = list(ex.map(one_rel, ev.RELEVANCE_CASES))
    print(f"\n=== RELEVANCE (audited): {sum(r['passed'] for r in rel_rows)}/{len(rel_rows)} ===")
    for r in rel_rows:
        if not r["passed"]:
            print(f"    FAIL {r['id']:<20} rel={r['answers']['relevant']['probability']:.2f} fit={r['answers']['fit']['score']:.2f}  {' '.join(r['fails'])}")

    # General (20 cases)
    def one_gen(c):
        raw, usage = call_google(api_key, c["state"], c["questions"])
        ans = parse_ans(raw, c["questions"])
        fails = []
        for qid, want in c.get("expect_choice", {}).items():
            if ans[qid]["choice"] != want: fails.append(f"{qid}={ans[qid]['choice']}!={want}")
        for qid, (lo, hi) in c.get("expect_noul", {}).items():
            if not (lo <= ans[qid]["probability"] <= hi): fails.append(f"{qid}={ans[qid]['probability']:.2f} not in [{lo},{hi}]")
        for qid, (lo, hi) in c.get("expect_score", {}).items():
            if not (lo <= ans[qid]["score"] <= hi): fails.append(f"{qid}={ans[qid]['score']:.2f} not in [{lo},{hi}]")
        return {"id": c["id"], "passed": not fails, "fails": fails, "answers": ans}

    with concurrent.futures.ThreadPoolExecutor(max_workers=12) as ex:
        gen_rows = list(ex.map(one_gen, ev.GENERAL_CASES))
    print(f"\n=== GENERAL (20 cases): {sum(r['passed'] for r in gen_rows)}/{len(gen_rows)} ===")
    for r in gen_rows:
        if not r["passed"]:
            print(f"    FAIL {r['id']:<20} {' '.join(r['fails'])}")

    # Side-by-side diffs between Run A and Run B
    print("\n=== DIFFS: Original (A) vs Audited (B) ===")
    for ra, rb in zip(rows_a, rows_b):
        if ra["passed"] != rb["passed"]:
            tag = "FIXED (+)" if rb["passed"] else "REGRESSED (-)"
            print(f"  {tag:<14} {ra['id']:<20}  A_fails={ra['fails']}  B_fails={rb['fails']}")

    (out_dir / "google_teacher_ab.json").write_text(json.dumps({
        "run_a": rows_a, "run_b": rows_b, "relevance": rel_rows, "general": gen_rows,
    }, indent=2))


if __name__ == "__main__":
    main()
