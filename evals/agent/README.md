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
topics) leave the split to the agent and score the share of facts kept.

For these five tasks each run also reports, and the closing summary averages:

- `new`, `chars`: memories created and their total size
- `kept`: share of the note's facts stored
- `recall1`, `recall3`: share of facts returned first, or in the top 3, for a
  question about them
- `recall_chars`: characters those top-3 results cost per question
- `tagged`, `linked`: share of new memories with a tag, or any link
- `noise`: whether an irrelevant line in the note was saved

`EVAL_BUILDS=a,b,c` compares other or more builds, each with a `trivia-<build>`
binary and a `seed-<build>.db`; the last one answers the scoring recalls.
`run.py --rescore` recomputes these metrics for the runs already in `EVAL_WORK`.
