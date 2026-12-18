# Agent eval

Runs `claude -p` against two trivia builds and scores whether the agent uses the
tools well. Each run is isolated: its own copy of a seeded DB, an MCP config naming
only trivia (`--strict-mcp-config`), no settings sources, no session persistence,
and only `mcp__trivia` tools pre-approved. Sign-in comes from your normal Claude
config, so it is not fully hermetic.

```bash
mkdir -p evals/agent/bin evals/agent/work
cp <old build>/trivia evals/agent/bin/trivia-before
cp target/release/trivia evals/agent/bin/trivia-after
python3 evals/agent/gen_seed.py evals/agent/work/seed
for b in before after; do
  TRIVIA_DB=$PWD/evals/agent/work/seed-$b.db evals/agent/bin/trivia-$b import evals/agent/work/seed
done
EVAL_REPS=3 python3 evals/agent/run.py            # all tasks; or name some
```

Per run it prints the score, tool calls, characters of tool output, and cost.
`EVAL_MODEL` (default `sonnet`), `EVAL_REPS`, `EVAL_JOBS` adjust the sweep. The
seed is synthetic: 72 memories in tag families, one stale fact, one retired
policy with a successor.
