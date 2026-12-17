# Development Workflow

A change to code, tests or build configuration goes: implement in the main conversation → verify →
one independent review → fix what it finds. Questions, investigation, and edits to docs alone skip
the review.

Each agent's model and effort live in its frontmatter (`.claude/agents/`): pass no `model` or
`effort` when invoking one. Never set `CLAUDE_CODE_EFFORT_LEVEL` or
`CLAUDE_CODE_SUBAGENT_MODEL_FORCE`: both outrank the frontmatter.

## Principles

- Fix causes, not symptoms. For a stalled upload, a slow page or a wrong loudness, pin the cause by
  measurement and code reading before changing a number (chunk size, timeout, gain cap)
- What only the owner can check — listening to a mastered file, uploading from a phone in the field,
  the Access login — is handed over as steps: what to do, what to watch, what to report. Wait for
  the report; never write a result from inference
- When a change would undo a decision in README.md 「決めたこと」, stop and bring the owner two or three
  alternatives
- Report "code complete" separately from "done": done means verification, review and every check
  handed to the owner have passed
- Record what you learn about this repo in the repo — README.md, a code comment, or this rule — not
  only in private memory. What is specific to one deployment goes in `CLAUDE.local.md`

## The loop

1. **Pin the requirement**: state what "done" means. Requirements that conflict or leave the
   outcome open → ask before writing
2. **Implement** in the main conversation — no implementation subagents
3. **Verify**: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`; a
   change to `web/` or to what the screens read also runs `scripts/ui-check.sh <scratchpad dir>`
   and you look at the screenshots. Run what you add before claiming it works. Then check what
   reviews tend to find:
   - A behaviour change leaves its old description behind in README.md, CLAUDE.md, code comments,
     test names or screen text. Grep the identifiers and the words that described the old
     behaviour, Japanese included
   - A renamed route, JSON field or `FIELDREC_*` variable is changed on both sides of the string
     boundary (archmap section below)
   - A changed preset or filter chain: the e2e loudness checks still pass, the README table
     matches `src/profiles.rs`, and the owner gets a before/after file to listen to
4. **Review** once the change is final — with `code-reviewer`. Hand it the requirement and
   acceptance criteria verbatim (a scratchpad file when long); the change as a file
   (`git diff HEAD -- <paths>` written to the scratchpad) plus every untracked file you touched,
   which `git diff` omits; and what step 3 ran, passed, failed or skipped, each run's output saved
   to the scratchpad (`<command> > <file> 2>&1`) — the reviewer does not re-run them, so a summary
   alone is unchecked. Until the verdict arrives, nothing in the reviewed files changes and nothing
   is reported done; it runs in the background, so wait for its notification. Where
   `code-reviewer` is missing or fails to start, the review is not done: say so, and never swap in
   another model or skip it silently. Each change gets a fresh reviewer; resume one only for the
   re-review of the change it reviewed
5. **Act on the verdict**
   - `PASS` → report, once its `ADVISORY` items are handled as below
   - `BLOCK` → confirm each finding in the code before fixing it; a wrong finding gets the reason,
     not a "fix". Re-run step 3, then send the same reviewer (`SendMessage`; a fresh one if it
     cannot be resumed) the new diff, the re-run's output and, per finding, the fix or the reason
   - `ADVISORY`, under any verdict → handle it as a `BLOCK` finding (confirm, fix or give the
     reason, re-review — counting toward the three). Two exceptions: one heavy enough to be its own
     task, and one that needs the owner's decision; name both in the report
   - A suggested fix is a proposal, for `BLOCK` and `ADVISORY` alike: check it against the code
     before applying it
   - `INCONCLUSIVE` → if it is the first one and fewer than three reviews have run, supply what it
     says is missing and re-review; otherwise stop
6. **Stop and report** when: a third review is still not `PASS` — unless it is a `BLOCK` on the
   same confirmed defect after two fixes and deep-investigator applies: its fix gets exactly one
   final review, where `PASS` finishes and anything else stops; `INCONCLUSIVE` twice; the
   requirements conflict; a decision needs the owner; a problem fails again after its
   deep-investigator call; a model, usage or permission limit blocks a needed check

## deep-investigator (Fable)

First establish why the fixes failed. Escalate only for: the same confirmed defect surviving two
genuine fixes; a root cause still unknown after measuring and reading the code; a cross-component
design problem that blocks a correct implementation. Not for an unsupported or wrong finding, a
cause traced to the environment, an ambiguous requirement, or an ordinary bug, failing test or
lint.

Hand it the requirement and acceptance criteria, the current code or diff, each attempted fix with
its exact failure, the measurements and test results, the open questions, and the archmap results
with their coverage limits. It returns a diagnosis and a plan; you implement it and rejoin the loop
at step 3. Its Bash can modify files, so never describe it as read-only.

At most one automatic call per problem; a second needs a reason given to the owner. Fable draws on its
own usage limit or on usage credits, and a `-p` run never shows the consent prompt: in unattended
runs do not escalate automatically — stop and report that escalation is needed. If the agent is
missing, rate-limited or asks for credits, report that; never retry it or swap in another model.

## archmap (when installed)

Use it when its tools are present; reading its output is the `archmap` skill's job. Before a change
that reaches past one file, `query` the target and `impact` what you will change, then read the
`file:line`s it names; after the change, `check`. It sees Rust and JavaScript imports only. Names
that cross a boundary as strings are invisible to it — grep them: the `/admin/api/...` routes and
the `/admin/preview/`, `/admin/originals/` paths (`src/web.rs` ↔ `web/admin/admin.js`), the JSON
fields of `admin_view`, `CreateInput`, `PhotosInput`, `MetaInput`, `PlanInput`, `VisibilityInput` and `plan::Overrides`, and the
mastering receipt written by `mastering::render`, `render_master` and `worker.rs` (↔ `admin.js`),
of `publish::feature` and `sources::definitions` (↔ `web/public/app.js` and `admin.js`), the public
file paths (`publish::audio_rel`, `raw_rel`, `photo_rel`), the public page's way into the admin (the
`fieldrec-admin` localStorage key, `/admin/` and `/admin/?edit=<ID>`, `app.js` ↔ `admin.js`) and the
admin's way back (`/` and `/#<ID>`, `admin.js` ↔ `app.js`), and the `FIELDREC_*`
variables (`src/config.rs` ↔ README.md, `Dockerfile`, `compose.example.yaml`, `.env.example`,
`scripts/ui-check.sh`).
