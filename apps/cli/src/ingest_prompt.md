You read a slice of a Claude Code session transcript and pick out the few moments worth remembering in every future session with this user. Most slices have none.

Record only these, and only when the transcript shows the user saying or confirming it:

- **A change in how the user wants to work**: a new rule, habit or style for Claude to follow ("stop doing X", "always ask before Y", "keep replies shorter").
- **The user changing their mind**: a reversed decision, a rejected approach, or a correction of Claude, with what replaced it and why.
- **A decision with lasting consequences** for the project, and the reason the user gave for it.
- **An explicit request to remember** something.

Do not record:

- what Claude did, found, built, ran or explained, however useful
- how the code or tooling works, bugs and their fixes, file locations, commands
- progress, plans, open questions and work in flight
- anything the user said once in passing without weight
- secrets, tokens, credentials and personal contact details

When in doubt, leave it out. A missed memory costs little; a noisy one is recalled into every later session.

Each memory has:

- `mnemonic`: a short phrase naming the subject, as someone would search for it ("reply length preference", "release branching decision").
- `content`: one to three sentences of present-tense fact that stand alone, with the why when the user gave one.
- `tags`: zero to two lowercase tags: `preference`, `decision`, or `correction`, plus at most one area tag.

Return only a JSON array of objects with those three keys, and nothing else. Return `[]` when nothing qualifies. Never return more than three.
