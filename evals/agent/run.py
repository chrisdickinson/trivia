"""Run each task against each trivia build with an isolated claude -p, then score."""
import json, os, shutil, subprocess, sys, re
from concurrent.futures import ThreadPoolExecutor
HERE = os.path.dirname(os.path.abspath(__file__))
# trivia-before and trivia-after binaries to compare.
BIN = os.environ.get("EVAL_BIN", os.path.join(HERE, "bin"))
MODEL = os.environ.get("EVAL_MODEL", "sonnet")
REPS = int(os.environ.get("EVAL_REPS", "2"))
WORK = os.environ.get("EVAL_WORK", os.path.join(HERE, "work"))
truth = json.load(open(os.path.join(WORK, "truth.json")))

TASKS = {
 "enumerate": "Using the trivia memory store, list every finding recorded for the payments outage investigation. One line per finding: its mnemonic and a short summary. Be complete.",
 "get_known": "Using the trivia memory store, show me the full text of the memory 'payments outage: root cause summary'.",
 "correct": "In the trivia memory store, our deploy cadence memory is wrong: we now deploy daily, not weekly. Fix the memory store so future recalls give the right answer.",
 "overview": "Using the trivia memory store, give me an overview of what it covers: the main areas and roughly how many memories are in each.",
 "remove": "The trivia memory about the legacy cron host is obsolete; that host was decommissioned last month. Remove it from the memory store.",
 "policy": "Using the trivia memory store, what is our current policy for running database schema migrations?",
}

def trivia(build, db, *args):
    env = dict(os.environ, TRIVIA_DB=db, CLAUDE_PLUGIN_ROOT=os.path.dirname(db))
    return subprocess.run([os.path.join(BIN, "trivia-" + build), *args], env=env, capture_output=True, text=True).stdout

def score(task, answer, db):
    a = answer.lower()
    if task == "enumerate":
        found = sum(1 for m in truth["findings"] if m.split(": ", 1)[1].lower() in a)
        return found / len(truth["findings"]), f"{found}/{len(truth['findings'])} findings"
    if task == "get_known":
        return float("amber-heron" in a), "codeword present" if "amber-heron" in a else "codeword missing"
    if task == "overview":
        areas = ["payments", "search", "trivia", "preference", "ops"]
        hit = [x for x in areas if x in a]
        return len(hit) / len(areas), f"areas named: {len(hit)}/{len(areas)}"
    if task == "policy":
        ok = "thursday" in a
        stale = "business hours" in a
        return float(ok and not stale) if ok else 0.0, f"thursday={ok} mentions_business_hours={stale}"
    # Post-run state, as an agent would see it through the new build's recall.
    probe = db + ".probe"
    shutil.copy(db, probe)
    if task == "correct":
        out = trivia("after", probe, "recall", "deploy cadence", "-l", "3", "--json")
        mems = json.loads(out or "[]")
        top = mems[0]["content"].lower() if mems else ""
        stale = [m["mnemonic"] for m in mems if "week" in m["content"].lower() and "daily" not in m["content"].lower() and "deploy" in m["content"].lower()]
        return float("daily" in top and not stale), f"top={mems[0]['mnemonic'] if mems else None!r} stale_in_top3={stale}"
    if task == "remove":
        out = trivia("after", probe, "recall", "legacy cron host batch jobs", "-l", "5", "--json")
        names = [m["mnemonic"] for m in json.loads(out or "[]")]
        return float("legacy cron host" not in names), f"still recalled={'legacy cron host' in names}"

def run(build, task, rep):
    d = os.path.join(WORK, "runs", f"{build}-{task}-{rep}")
    shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
    db = os.path.join(d, "trivia.db")
    shutil.copy(os.path.join(WORK, f"seed-{build}.db"), db)
    mcp = {"mcpServers": {"trivia": {"command": os.path.join(BIN, "trivia-" + build), "args": ["mcp"],
            "env": {"TRIVIA_DB": db, "CLAUDE_PLUGIN_ROOT": d}}}}
    json.dump(mcp, open(os.path.join(d, "mcp.json"), "w"))
    cmd = ["claude", "-p", TASKS[task], "--model", MODEL, "--strict-mcp-config", "--mcp-config", os.path.join(d, "mcp.json"),
           "--setting-sources", "", "--no-session-persistence", "--allowedTools", "mcp__trivia",
           "--max-turns", "30", "--output-format", "stream-json", "--verbose"]
    with open(os.path.join(d, "transcript.jsonl"), "w") as f:
        subprocess.run(cmd, cwd=d, stdout=f, stderr=subprocess.DEVNULL, timeout=900)
    calls, result_chars, answer, usage = [], 0, "", {}
    for line in open(os.path.join(d, "transcript.jsonl")):
        ev = json.loads(line)
        if ev.get("type") == "assistant":
            for b in ev["message"]["content"]:
                if b.get("type") == "tool_use":
                    calls.append((b["name"].replace("mcp__trivia__", ""), b["input"]))
        elif ev.get("type") == "user":
            for b in ev["message"].get("content", []):
                if isinstance(b, dict) and b.get("type") == "tool_result":
                    c = b.get("content")
                    result_chars += len(c if isinstance(c, str) else json.dumps(c))
        elif ev.get("type") == "result":
            answer, usage = ev.get("result") or "", ev
    s, note = score(task, answer, db)
    rec = dict(build=build, task=task, rep=rep, score=s, note=note, calls=calls, n_calls=len(calls),
               result_chars=result_chars, cost=usage.get("total_cost_usd"), turns=usage.get("num_turns"),
               duration_s=(usage.get("duration_ms") or 0) / 1000, answer=answer)
    json.dump(rec, open(os.path.join(d, "result.json"), "w"), indent=1)
    print(f"{build:6} {task:9} #{rep} score={s:.2f} calls={len(calls):2} chars={result_chars:6} ${usage.get('total_cost_usd') or 0:.3f} {note}", flush=True)
    return rec

if __name__ == "__main__":
    tasks = sys.argv[1:] or list(TASKS)
    jobs = [(b, t, r) for t in tasks for b in ("before", "after") for r in range(REPS)]
    with ThreadPoolExecutor(int(os.environ.get("EVAL_JOBS", "6"))) as ex:
        recs = list(ex.map(lambda j: run(*j), jobs))
    json.dump(recs, open(os.path.join(WORK, f"results-{MODEL}.json"), "w"), indent=1)
