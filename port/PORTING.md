# Porting rules

Read this, `DECISIONS.md`, and `~/.claude/skills/rust-anything/languages/{c,swift}.md` before porting a unit.

## Behaviour
- Keep the original's behaviour, limits, timeouts, status codes and error texts exactly, apart from the rebranding and the ADRs. Port a bug as it is and report it.
- Security checks (origin, token, path, permission, ownership, address filters) are behaviour. Never weaken one to make something work.
- Read the whole original unit and its tests first. Port its test cases as Rust tests. Never weaken a test to pass.
- Return an error where the original returns one. No `unwrap`/`expect`/`panic!` outside tests, except for a state that cannot happen, marked `// INFALLIBLE: why`. Input from the network must never panic: use checked slicing.
- No stubs, `todo!()` or silently dropped features. If something cannot be ported, say so in your report.

## Code
- Edition 2024, latest idioms, small functions, existing helpers from `remota-core`. Comments only for what the code cannot say.
- `unsafe` only at OS boundaries, each block with a `// SAFETY:` comment.
- Edit only the files you own. Add dependencies only to your own crate's `Cargo.toml`, and prefer none. Remove unused ones.
- Done means `cargo fmt`, `cargo clippy -p <crate> --all-targets -- -D warnings` and `cargo test -p <crate>` are clean.

## This is the user's own computer
- Never change real display modes, create virtual displays, post input events, touch the general pasteboard, prompt for permissions, sleep the machine, or open windows. Put such calls behind a seam and test the logic with a fake.
- Tests bind only 127.0.0.1 with port 0, and write only to a fresh temporary folder. Set `REMOTA_SETTINGS_PATH` rather than touching real settings.
- No commits, no installs, no changes outside this project and your scratch folder. Stop only processes you started.
- Keep commands under about a minute: use `-p <crate>`, run independent checks in parallel, and use the shared `target/`.
