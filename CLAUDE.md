# fieldrec

A field-recording archive. The owner uploads recordings with photos, sound sources (Krause's
biophony, geophony, anthrophony, plus radio), field choices, tags and a place; the server masters
each one into MP3 by the rules of a mastering profile; anyone browses them on a globe and listens.
One Rust binary plus ffmpeg serves both the admin and the public page, behind a Cloudflare Tunnel.
What was decided and why, and what is still open: `README.md`.
A deployment's own details (owner, hosts, paths, tickets) live in a gitignored `CLAUDE.local.md`.

## Never

- Never write a deployment's own details into a tracked file: the repository is public. Host names,
  server paths, ticket numbers, personal names (the copyright line in LICENSE excepted) and private
  repositories go in `CLAUDE.local.md`
- Never modify, truncate or delete an original (audio, photo, or an own master `master-<n>.<ext>`).
  Deleting a recording moves its folder to `originals/_deleted/`; only `meta.json` in it is ever
  rewritten. A new file never takes an existing name (`create_dir`, `create_new`)
- Never let an `/admin` route answer without `admin_auth` (Cloudflare Access JWT). It fails closed:
  no Access settings → 503. `/healthz` is the only route outside it and returns no data.
  `FIELDREC_DEV_NO_AUTH` is for local runs only
- Never add a download link or button for audio to the public page; it only plays the MP3.
  Downloads are an admin feature (`/admin/originals/`, `/admin/preview/`), behind `admin_auth` and
  `Cache-Control: private, no-store`
- Never add per-viewer work beyond returning files: the public side is static files written by
  `publish.rs` (no API, no server rendering), so Cloudflare's cache answers most requests
- Never decode a photo anywhere but `src/photos.rs`: the admin page sends originals; the server makes
  the WebP derivatives with ffmpeg, one photo at a time (its lock), and never writes metadata into
  them. When how they are made changes, raise `photos::VERSION` (startup remakes the older ones)
- Never change servers, Cloudflare (Tunnel, Access, cache) or GitHub settings from here. Write the
  change and hand it over

## Operating principles

- Lightness is a requirement (idle RSS is a few MB). Ask before adding a dependency, a thread pool
  or a resident process. Blocking work goes to `spawn_blocking` or the worker thread; ffmpeg runs
  under `nice`
- Sound sources and their fields live only in `src/sources.rs`; mastering profiles and the
  recommended profile only in `src/profiles.rs`. Both screens read them as JSON. The steps shared by
  every profile and their thresholds live in
  `src/analysis.rs` (measure), `src/plan.rs` (decide) and `src/mastering.rs` (render, verify). When a
  profile or a shared step changes, update the table and the steps in README.md
- Routes, JSON fields and `FIELDREC_*` variables cross Rust ↔ JS ↔ docs as strings: change every
  side and grep for the old name (list: `.claude/rules/development-workflow.md`, archmap section)
- How a mastered file sounds is the owner's call: after changing a preset or filter, hand the owner
  a before/after to listen to; never report the sound from loudness numbers alone
- Screen text and code comments are Japanese, like the existing code

## Commands

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` (the e2e tests
  need ffmpeg and ffprobe, one unit test in `src/mastering.rs` needs ffmpeg, the JWT test needs
  openssl; each is skipped without its tool)
- Screens: `scripts/ui-check.sh <dir for screenshots>` (Python playwright with Chromium, network)
- Local run: `FIELDREC_DEV_NO_AUTH=1 FIELDREC_SERVE_PUBLIC=1 cargo run`, then `/admin/` and `/`
  on 127.0.0.1:8080. Data goes to `./data` (gitignored)
- Build output is in `$CARGO_TARGET_DIR` when set, not `./target`

Code changes follow `.claude/rules/development-workflow.md` (verify, then the `code-reviewer`
agent).
