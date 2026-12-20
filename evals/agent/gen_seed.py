"""Write a synthetic trivia export: realistic shapes, no real projects."""
import os, sys, uuid, random, json
random.seed(7)
out = sys.argv[1]
os.makedirs(out, exist_ok=True)
U = {}
def uid(m): return U.setdefault(m, str(uuid.uuid5(uuid.NAMESPACE_URL, m)))
mems = []
def add(m, tags, content, links=(), status=None):
    mems.append(dict(m=m, tags=tags, content=content, links=list(links), status=status))

R = "research/payments-outage"
findings = [
 ("retry storm", "Client retries without jitter tripled load on the ledger service within 90 seconds of the first timeout."),
 ("connection pool exhaustion", "The ledger DB pool (max 40) saturated at 14:02; queued requests timed out after 30s."),
 ("missing circuit breaker", "The checkout API had no circuit breaker around ledger calls, so failures cascaded to every checkout."),
 ("stale feature flag", "A flag meant to route 5% of traffic to the new ledger path was left at 100% after a test."),
 ("alert fired late", "The p99 latency alert fired 11 minutes after impact began because it used a 10-minute window."),
 ("runbook outdated", "The ledger runbook referenced a dashboard that was deleted two quarters ago."),
 ("cache stampede", "When the balance cache expired at the top of the hour, 8k requests missed simultaneously."),
 ("idempotency gap", "Refund requests lacked idempotency keys, so retries created 214 duplicate refunds."),
 ("log sampling hid errors", "Error logs were sampled at 1%, hiding the first wave of ledger timeouts."),
 ("deploy overlapped peak", "The ledger deploy started at 13:55, during the lunchtime traffic peak."),
 ("health check too shallow", "Ledger health checks only tested the HTTP listener, not DB connectivity."),
 ("queue backlog", "The settlement queue backed up to 1.2M messages and took 3 hours to drain."),
 ("manual failover slow", "Failover to the replica required a manual step that took 22 minutes to find and run."),
 ("timeouts misaligned", "Upstream timeout (60s) exceeded downstream (30s), so callers waited on already-dead requests."),
 ("rate limiter disabled", "The per-merchant rate limiter had been disabled during a load test and never re-enabled."),
 ("customer comms delay", "The status page was updated 40 minutes after impact; support learned from customers first."),
 ("dashboard gaps", "No dashboard showed pool saturation alongside request latency."),
 ("ownership unclear", "Two teams each believed the other owned the ledger retry policy."),
]
for name, text in findings:
    add(f"payments outage finding: {name}", [f"{R}/findings"], text)
add("payments outage: root cause summary", [R, f"{R}/findings"],
    "Root cause: a stale feature flag sent all traffic to the new ledger path, whose connection pool was undersized. "
    "Retries without jitter and the missing circuit breaker turned a partial slowdown into a full checkout outage. "
    "Remediation owner: platform team. Codeword for this summary: AMBER-HERON.")
inputs = ["incident channel export", "ledger service logs 13:30-16:00", "checkout API traces", "on-call handoff notes",
          "status page history", "flag change audit log", "DB pool metrics", "support ticket sample",
          "deploy pipeline log", "merchant complaint summary", "postmortem draft v1", "capacity plan Q3"]
for i in inputs:
    add(f"payments outage input: {i}", [f"{R}/inputs"], f"Source reviewed for the payments outage investigation: {i}. Notes: reviewed, relevant excerpts captured in findings.")
times = ["13:55 deploy starts", "14:02 pool saturates", "14:04 retries spike", "14:13 latency alert", "14:20 incident declared",
         "14:42 status page updated", "15:10 flag reverted", "16:05 queue drained to normal"]
for t in times:
    add(f"payments outage timeline: {t}", [f"{R}/timeline"], f"Timeline entry: {t}.")
S = "research/search-latency"
for i, (n, txt) in enumerate([
    ("index shard imbalance", "Two shards held 40% of documents, so their queries were 3x slower."),
    ("query fan-out", "Each search fanned out to 24 shards even for single-tenant queries."),
    ("GC pauses", "Search nodes saw 800ms GC pauses under heap pressure."),
    ("cold cache after deploy", "Every deploy flushed the query cache, doubling p99 for 20 minutes."),
    ("slow synonym expansion", "Synonym expansion added 120ms for queries with more than five terms."),
]):
    add(f"search latency finding: {n}", [f"{S}/findings"], txt)
for n in ["shard size report", "query logs sample", "GC logs", "load test results"]:
    add(f"search latency input: {n}", [f"{S}/inputs"], f"Input for the search latency study: {n}.")
B = "research/billing-export"
add("billing export investigation: root", [B], "Root of the billing export failures investigation, opened December 2026. Findings derive from this memory.")
for n in ["export worker logs", "invoice table schema"]:
    add(f"billing export input: {n}", [f"{B}/inputs"], f"Input for the billing export investigation: {n}.")
C = "research/cache-eviction"
add("cache eviction investigation: overview", [C], "Overview of the cache eviction investigation: why hot keys are evicted under moderate load.")
for n, txt in [
    ("LRU thrash on large values", "Values over 1 MB push dozens of hot keys out of the LRU at once."),
    ("TTL jitter missing", "All session keys share one TTL, so they expire together every 30 minutes."),
    ("memory fragmentation", "Allocator fragmentation leaves 30% of cache memory unusable after a day."),
]:
    add(f"cache eviction finding: {n}", [f"{C}/findings"], txt)
P = "project:trivia"
for n, txt in [
    ("trivia store design", "MemoryStore wraps one rusqlite Connection; sqlite-vec for KNN; FTS5 for keyword boost."),
    ("trivia embedding choice", "Embeds the mnemonic, not the content, with AllMiniLM-L6-V2 (384 dims)."),
    ("trivia recall scoring", "Composite score: similarity 1.0, FTS 0.5, tag boost 0.2, rating 0.15, recency 0.1, links 0.1, frequency 0.05."),
    ("trivia auto-merge threshold", "Memorize auto-merges below distance 0.15 and auto-links below 0.30."),
    ("trivia web UI stack", "React 19, Vite, Tailwind 4, React Query, d3 force graph."),
    ("trivia export format", "Markdown with YAML frontmatter; links stored by UUID; two-pass import."),
    ("trivia ACL model", "Tag-based ACL like 'project:update,*:read' gates shared MCP access."),
    ("trivia release process", "Bump version in Cargo.toml, tag vX.Y.Z, CI builds macOS and Linux binaries."),
    ("trivia config discovery", "trivia.toml is found by walking up from CLAUDE_PLUGIN_ROOT or the cwd."),
    ("trivia test commands", "just test runs cargo test --workspace; MCP ACL tests live in apps/cli/tests."),
]:
    add(n, [P], txt)
for n, txt in [
    ("preference: terse reviews", "Prefers short, direct review comments without praise padding."),
    ("preference: explain before refactor", "Wants the history of a module understood before it is restructured."),
    ("preference: small PRs", "Prefers PRs under 400 lines, split by concern."),
    ("preference: HTTPS pushes", "Push over HTTPS with gh auth; SSH prompts for Touch ID."),
]:
    add(n, ["preferences"], txt)
add("deploy cadence", ["ops"], "We deploy to production every week, on Tuesday mornings.")
add("legacy cron host", ["ops"], "Nightly batch jobs run on cron-legacy-01, a VM in the old datacenter. Owner: infra.")
add("db migration policy (2023)", ["ops"], "Schema migrations may be applied during business hours if they are backwards compatible.", status="retired")
add("db migration policy", ["ops"], "Schema migrations run only in the Thursday 06:00 maintenance window, after a dry run on staging. Expand/contract only.",
    links=[("db migration policy (2023)", "supersedes")])
add("on-call rotation", ["ops"], "Weekly rotation, handoff Mondays 10:00; secondary is the previous week's primary.")
add("staging environment", ["ops"], "Staging mirrors production topology at 1/4 scale; data refreshed nightly from anonymised snapshots.")
add("incident severity levels", ["ops"], "SEV1: customer-facing outage. SEV2: degraded. SEV3: internal only.")
add("coffee machine on floor 3", [], "The good coffee machine is on floor 3 by the east stairs.")
add("team offsite date", [], "Team offsite is planned for the second week of March.")
add("favourite debugging trick", [], "Bisect config changes, not just commits.")

for x in mems:
    fm = {"uuid": uid(x["m"]), "mnemonic": x["m"]}
    if x["tags"]: fm["tags"] = x["tags"]
    if x["status"]: fm["status"] = x["status"]
    if x["links"]: fm["links"] = [{"target": uid(t), "type": ty} for t, ty in x["links"]]
    import re
    slug = re.sub(r"-+", "-", re.sub(r"[^a-z0-9]", "-", x["m"].lower())).strip("-")
    lines = ["---", f"uuid: {fm['uuid']}", f"mnemonic: {json.dumps(fm['mnemonic'])}"]
    if "tags" in fm: lines += ["tags:"] + [f"- {json.dumps(t)}" for t in fm["tags"]]
    if "status" in fm: lines.append(f"status: {fm['status']}")
    if "links" in fm:
        lines.append("links:")
        for l in fm["links"]: lines += [f"- target: {l['target']}", f"  type: {l['type']}"]
    lines += ["---", "", x["content"], ""]
    open(os.path.join(out, slug + ".md"), "w").write("\n".join(lines))
json.dump({"findings": [f"payments outage finding: {n}" for n, _ in findings] + ["payments outage: root cause summary"],
           "count": len(mems)}, open(os.path.join(out, "..", "truth.json"), "w"))
print(len(mems), "memories")
