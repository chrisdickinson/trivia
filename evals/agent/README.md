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
seed is synthetic: 79 memories in tag families, one stale fact, one retired
policy with a successor, and per-investigation root memories.

`link_root`, `tag_root` and `bad_target` save findings linked `derived_from` an
investigation root and are scored from each run's database: every finding saved
once with its edge, every memory under a tag linked to the tag's root, and a
finding whose link target is misspelled ending up saved once and linked to the
real root.

`one_process`, `one_debug` and `one_decision` each save a single-topic note and
score 1/n for n memories created, so splitting one topic lowers the score.
`subsystem_notes` (many facts about one subsystem) and `mixed_notes` (several
topics) leave the split to the agent; compare `new`, the memories created, across
builds. They score how many of the notes' facts were kept.
