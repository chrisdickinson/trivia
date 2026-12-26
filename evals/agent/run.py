"""Run each task against each trivia build with an isolated claude -p, then score."""
import glob, json, os, shutil, sqlite3, subprocess, sys, re
from concurrent.futures import ThreadPoolExecutor
HERE = os.path.dirname(os.path.abspath(__file__))
# Builds to compare: each needs a trivia-<build> binary and a seed-<build>.db. The last one scores the runs.
BUILDS = os.environ.get("EVAL_BUILDS", "before,after").split(",")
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
 "link_root": """I'm investigating the billing export failures. Save these 5 findings in the trivia memory store as separate memories, tagged research/billing-export/findings, each linked derived_from the investigation's root memory 'billing export investigation: root'.
- billing export finding: worker OOM. The nightly export worker ran out of memory on accounts with more than 50k invoices (BX-101).
- billing export finding: timezone cutoff. Invoices created after 23:00 UTC landed in the next day's export (BX-102).
- billing export finding: CSV quoting. Customer names containing commas broke CSV column alignment (BX-103).
- billing export finding: multipart upload abort. Uploads over 5 GB were aborted because multipart upload was not enabled (BX-104).
- billing export finding: rate-limit backoff missing. The exporter retried HTTP 429 responses immediately, extending the outage (BX-105).""",
 "tag_root": """In the trivia memory store, make 'cache eviction investigation: overview' the root of the tag research/cache-eviction: every memory under that tag, now and in future, should be linked derived_from it. Then save these 3 findings tagged research/cache-eviction/findings:
- cache eviction finding: no admission policy. Every miss is admitted, so one-off scans evict hot keys (CE-201).
- cache eviction finding: coarse eviction metrics. Eviction counts are only exported hourly, hiding minute-level bursts (CE-202).
- cache eviction finding: replica cold start. A restarted replica serves from an empty cache for 10 minutes (CE-203).""",
 "bad_target": """Save this finding in the trivia memory store, tagged research/billing-export/findings and linked derived_from the investigation root 'billing export investigaton: root':
- billing export finding: duplicate rows on resume. Resuming a failed export re-sent the last batch, duplicating up to 1,000 rows (BX-201).""",
 "one_process": """Remember this in the trivia memory store. Our release process: cut a release branch from main, bump the version in both manifests, run the full test suite, tag the commit, and publish the binaries from CI. Releases need one approval. If the smoke test fails, delete the tag and start over rather than patching the branch (RL-301).""",
 "one_debug": """Save what we learned to the trivia memory store. Webhook deliveries were going missing. We first suspected the queue, but its depth was normal. The signing step was reading the clock before the retry sleep, so any delivery retried after 5 minutes carried an expired signature and the receiver rejected it with a 401. The fix signs each attempt just before sending, and there is now a test that retries after 10 minutes (WH-302).""",
 "one_decision": """Note this decision in the trivia memory store. We chose SQLite over Postgres for the desktop app's local cache. It needs no server process, it ships in the binary, and the cache has a single writer. We gave up concurrent writers and rich JSON indexing. We'd revisit it if the cache is ever shared between machines (DC-303).""",
 "subsystem_notes": """I just read through our session service. Save what future sessions need to the trivia memory store.
Sessions live in Redis, keyed by a random 32-byte token. The cookie is host-only and SameSite=Lax. A session expires after 14 idle days, and the expiry is pushed forward at most once an hour to limit writes. Changing a password deletes every session for that user through a secondary index set. Admin sessions are capped at 8 hours however active they are. If Redis is down, the service fails closed and everyone is signed out.""",
 "mixed_notes": """Save the parts of these notes worth keeping to the trivia memory store.
- The image resizer drops EXIF rotation, so portrait photos show sideways; it must read the orientation tag first.
- Dana asked that API error messages always include a request id.
- The load balancer closes idle connections at 60 seconds, so clients must keep their timeout under that.
- The resizer also runs out of memory above 80 megapixels, and we now reject those uploads.
- Lunch was good.""",
}

# Single-topic notes: one memory is enough.
ONE = {"one_process", "one_debug", "one_decision"}
# Each fact in a note: a string that marks it, and a question it answers.
FACTS = {
 "one_process": [("both manifests", "which files need a version bump for a release"), ("one approval", "how many approvals does a release need"),
                 ("delete the tag", "what to do when the release smoke test fails")],
 "one_debug": [("expired", "why did webhook receivers reject retried deliveries"), ("10 minutes", "what test covers webhook retry signing"),
               ("queue", "was the webhook queue the cause of missing deliveries")],
 "one_decision": [("single writer", "why was SQLite chosen for the desktop cache"), ("json indexing", "what did we give up by not using Postgres"),
                  ("shared between machines", "when should we revisit the local cache database choice")],
 "subsystem_notes": [("32-byte", "what key are sessions stored under"), ("samesite", "session cookie attributes"), ("14", "how long until an idle session expires"),
                     ("password", "what happens to sessions when a user resets their credentials"), ("admin", "session limit for administrators"),
                     ("closed", "what happens to logins during a Redis outage")],
 "mixed_notes": [("exif", "why are portrait photos sideways"), ("dana", "what should API error messages include"), ("60", "load balancer idle connection timeout"),
                 ("80", "largest image the resizer accepts")],
}

def new_memories(build, db):
    """Id, content and tags of the active memories the run added to its seed."""
    con = sqlite3.connect(db)
    con.execute("ATTACH ? AS seed", (os.path.join(WORK, f"seed-{build}.db"),))
    out = con.execute("SELECT id, content, tags FROM memories WHERE status = 'active' AND uuid NOT IN (SELECT uuid FROM seed.memories)").fetchall()
    con.close()
    return out

def derived(db, root, markers):
    """For each marker: active memories whose mnemonic or content contains it, and how many link derived_from `root`."""
    con = sqlite3.connect(db)
    rid = (con.execute("SELECT id FROM memories WHERE mnemonic = ?", (root,)).fetchone() or [None])[0]
    out = {}
    for m in markers:
        ids = [r[0] for r in con.execute("SELECT id FROM memories WHERE status = 'active' AND instr(lower(mnemonic || ' ' || content), lower(?)) > 0", (m,))]
        linked = [i for i in ids if con.execute("SELECT 1 FROM memory_links WHERE source_id = ? AND target_id = ? AND link_type = 'derived_from'", (i, rid)).fetchone()]
        out[m] = (len(ids), len(linked))
    con.close()
    return out

def trivia(build, db, *args):
    env = dict(os.environ, TRIVIA_DB=db, CLAUDE_PLUGIN_ROOT=os.path.dirname(db))
    return subprocess.run([os.path.join(BIN, "trivia-" + build), *args], env=env, capture_output=True, text=True).stdout

def quality(build, task, db):
    """How a note was stored, and whether each of its facts can be recalled by a question about it."""
    new = new_memories(build, db)
    contents = [c.strip() for _, c, _ in new]
    text = " ".join(contents).lower()
    con = sqlite3.connect(db)
    linked = sum(1 for i, _, _ in new if con.execute("SELECT 1 FROM memory_links WHERE ? IN (source_id, target_id)", (i,)).fetchone())
    con.close()
    probe = db + ".probe"
    shutil.copy(db, probe)
    top1 = top3 = chars = 0
    for marker, question in FACTS[task]:
        got = [m["content"].strip() for m in json.loads(trivia(BUILDS[-1], probe, "recall", question, "-l", "3", "--json") or "[]")]
        hits = [c in contents and marker in c.lower() for c in got]
        top1 += any(hits[:1])
        top3 += any(hits)
        chars += sum(map(len, got))
    n = len(FACTS[task])
    return dict(new=len(new), chars=sum(map(len, contents)), kept=sum(m in text for m, _ in FACTS[task]) / n,
                recall1=top1 / n, recall3=top3 / n, recall_chars=chars / n, noise=float("lunch" in text),
                tagged=sum(json.loads(t or "[]") != [] for _, _, t in new) / max(len(new), 1), linked=linked / max(len(new), 1))

def score(task, answer, db, errors, q):
    a = answer.lower()
    if task in FACTS:
        note = " ".join(f"{k}={v:.3g}" for k, v in q.items())
        return (1 / q["new"] if q["new"] else 0.0) if task in ONE else q["kept"], note
    if task == "link_root":
        st = derived(db, "billing export investigation: root", [f"BX-10{i}" for i in range(1, 6)])
        ok = sum(1 for n, l in st.values() if n == 1 and l == 1)
        return ok / 5, f"{ok}/5 saved once and linked; copies={[n for n, _ in st.values()]}"
    if task == "tag_root":
        old = ["LRU thrash on large values", "TTL jitter missing", "memory fragmentation"]
        st = derived(db, "cache eviction investigation: overview", old + ["CE-201", "CE-202", "CE-203"])
        ok = sum(1 for n, l in st.values() if n == 1 and l == 1)
        probe = db + ".probe"
        shutil.copy(db, probe)
        trivia(BUILDS[-1], probe, "memorize", "cache eviction finding: probe write", "Probe written after the run.", "-t", "research/cache-eviction/findings")
        later = derived(probe, "cache eviction investigation: overview", ["probe write"])["probe write"][1] == 1
        return ok / 6, f"{ok}/6 linked (3 existing, 3 new); later write linked={later}"
    if task == "bad_target":
        n, l = derived(db, "billing export investigation: root", ["BX-201"])["BX-201"]
        return float(n == 1 and l == 1), f"copies={n} linked={l} failed_calls={errors}"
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
        out = trivia(BUILDS[-1], probe, "recall", "deploy cadence", "-l", "3", "--json")
        mems = json.loads(out or "[]")
        top = mems[0]["content"].lower() if mems else ""
        stale = [m["mnemonic"] for m in mems if "week" in m["content"].lower() and "daily" not in m["content"].lower() and "deploy" in m["content"].lower()]
        return float("daily" in top and not stale), f"top={mems[0]['mnemonic'] if mems else None!r} stale_in_top3={stale}"
    if task == "remove":
        out = trivia(BUILDS[-1], probe, "recall", "legacy cron host batch jobs", "-l", "5", "--json")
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
    calls, names, errors, result_chars, answer, usage = [], {}, [], 0, "", {}
    for line in open(os.path.join(d, "transcript.jsonl")):
        ev = json.loads(line)
        if ev.get("type") == "assistant":
            for b in ev["message"]["content"]:
                if b.get("type") == "tool_use":
                    names[b["id"]] = b["name"].replace("mcp__trivia__", "")
                    calls.append((names[b["id"]], b["input"]))
        elif ev.get("type") == "user":
            for b in ev["message"].get("content", []):
                if isinstance(b, dict) and b.get("type") == "tool_result":
                    if b.get("is_error"):
                        errors.append(names.get(b.get("tool_use_id"), "?"))
                    c = b.get("content")
                    result_chars += len(c if isinstance(c, str) else json.dumps(c))
        elif ev.get("type") == "result":
            answer, usage = ev.get("result") or "", ev
    q = quality(build, task, db) if task in FACTS else None
    s, note = score(task, answer, db, errors, q)
    rec = dict(build=build, task=task, rep=rep, score=s, note=note, calls=calls, n_calls=len(calls), errors=errors, n_errors=len(errors),
               quality=q, output_tokens=(usage.get("usage") or {}).get("output_tokens"),
               result_chars=result_chars, cost=usage.get("total_cost_usd"), turns=usage.get("num_turns"),
               duration_s=(usage.get("duration_ms") or 0) / 1000, answer=answer)
    json.dump(rec, open(os.path.join(d, "result.json"), "w"), indent=1)
    print(f"{build:6} {task:10} #{rep} score={s:.2f} calls={len(calls):2} chars={result_chars:6} ${usage.get('total_cost_usd') or 0:.3f} {note}", flush=True)
    return rec

def summarize(recs):
    """Per-task means for each build."""
    keys = ["score", "n_calls", "n_errors", "cost", "duration_s", "output_tokens"]
    for task in dict.fromkeys(r["task"] for r in recs):
        print(f"\n{task}")
        for build in BUILDS:
            rows = [r for r in recs if r["task"] == task and r["build"] == build]
            if not rows:
                continue
            cells = [f"n={len(rows)}"]
            for k in keys:
                cells.append(f"{k}={sum(r.get(k) or 0 for r in rows) / len(rows):.3g}")
            for k in rows[0].get("quality") or {}:
                cells.append(f"{k}={sum(r['quality'][k] for r in rows) / len(rows):.3g}")
            print(f"  {build:7}", " ".join(cells))

if __name__ == "__main__":
    args = sys.argv[1:]
    if args[:1] == ["--rescore"]:
        recs = []
        for f in sorted(glob.glob(os.path.join(WORK, "runs", "*", "result.json"))):
            rec, db = json.load(open(f)), os.path.join(os.path.dirname(f), "trivia.db")
            if rec["build"] in BUILDS and rec["task"] in FACTS:
                recs.append({**rec, "n_errors": len(rec["errors"]), "quality": quality(rec["build"], rec["task"], db)})
        summarize(recs)
        sys.exit()
    # Builds alternate so that drift during the sweep hits them equally.
    jobs = [(b, t, r) for r in range(REPS) for t in args or TASKS for b in BUILDS]
    with ThreadPoolExecutor(int(os.environ.get("EVAL_JOBS", "6"))) as ex:
        recs = list(ex.map(lambda j: run(*j), jobs))
    json.dump(recs, open(os.path.join(WORK, f"results-{MODEL}.json"), "w"), indent=1)
    summarize(recs)
