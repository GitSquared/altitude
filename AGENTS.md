# altitude development guide

altitude is a headless intent control plane for delegated coding work.

## Principles

- Keep changes small and reviewable: one observable behavior per session, no speculative architecture. Surface consequential decisions before burying them in code.
- Implement the current design directly. Do not preserve compatibility with intermediate development states, or add migrations, fallback paths, version detection, or automatic repair solely for them. Preserve user work and normal recovery behavior.
- Prefer removing state to defending it: delete a conflicting copy or derive it rather than adding a retry, fallback, or guard for a state that need not exist.
- Keep the task capsule as operational truth, and keep portable state separate from machine-local identities, credentials, caches, and runtimes.
- Define lifecycle ownership before changing providers: who owns processes, workspace, conversation state, and checkpoint, and what observed transition releases each. Agent prose does not establish that a turn ended, a task paused, or work was accepted.
- Preserve recoverable source until a complete checkpoint is durable. A failed stop or save surfaces a failure and retains the source; treat an unreachable worker as unknown until absence is established.
- Trace the existing durable event path before adding a state write. Keep accepting an input atomic, and do not record the same input, wake, or queue transition twice.
- Prefer small typed protocols and deterministic transitions over conversational glue. Treat Trace, Update, Decision, and Review as additive attention semantics.
- Never merge, deploy, release, or publish on the operator's behalf. Preserve unrelated work.

## Layout

Group files by the job they do, not the layer. `remote` is `link` (machines talking), `acting` (a client acting on another machine), and `host` (being that machine); `task` is `store`, `agent`, `run`, `state`, and `mirror`.

- Create a folder when three or more files belong together; name it for the job, never `utils`, `helpers`, `common`, `misc`, `models`, or `services`. Two files stay where they are.
- A contract and its implementations are a `providers/` folder. Anything only one implementation knows lives in its folder.
- Split a file at 700 lines into `name/` with `mod.rs` and the jobs beside it.
- Child modules see their parent's private items. Keep visibility narrow; do not add getters or widen to `pub` to make a move compile.
- Keep the old path working with a re-export while a move is fresh; delete aliases once nothing outside uses them.
- Put a file where an operator would look for it, not where it happens to live.

## Code and comments

- Names carry the load. Prefer long explicit names. One word per concept, no synonyms, no non-word abbreviations. Booleans read as predicates (`is_`, `has_`, `may_`, `wants_`). No `get_`/`set_`, and do not repeat the type in a method.
- A name says what it does for its reader, not how it is built (`manager`, `helper`, `handle_data` tell nothing). If a name needs a paragraph to explain it, rename it instead.
- The product is `altitude`, lowercase everywhere in prose, help, logs, errors, comments, and tracker text. Rust identifiers and the Homebrew class keep their casing (`ActivityKind::Altitude`, `Altitude` in `Formula`).
- Comments default to none. Write one only when a non-obvious decision would otherwise look like a bug, and keep it to one or two lines. No restating what the code says, no compensating for a bad name, no narrating tests or assertions, no `///` item docs or `//!` module docs. Delete a comment that drifted or that the code no longer needs; do not replace it with prose.
- A comment sits on the line it explains.

## Tooling

- Rust for the core, with Ratatui, Microsandbox, and Iroh for UI, isolation, and networking. One crate with concrete modules; add traits, crates, and adapters when actual use calls for them.
- Prefer established libraries over recreating terminal, networking, or storage infrastructure. Companion scripts need not be Rust.
- Use Conventional Commits. Stack multi-step changes with `gh stack` rather than one large PR or hand-chained branches.
- Run `cargo fmt --all --check`, `cargo check`, and `cargo clippy --locked --all-targets -- -D warnings` before committing Rust. Documentation-only edits need a diff review.

## Tests

- Default to adding no tests. Prove behavior through a runnable journey at a real entry point; do not add tests that merely assert shortcut labels or mock a successful resume.
- Keep the suite small. One test or table per behavior, not one per case. Delete tests that duplicate a journey, restate obvious code, or pin trivia; never add a test per edge case.
- Run kept module tests with `cargo test --locked --bin altitude`. Tests using the testbed isolation need Linux with mount namespaces; CI runs the full suite only on Linux.
- Put facts that must hold in the code where they are established: `assert!` when continuing would be wrong, `debug_assert!` when violating it should be obvious in development. Do not write a test for an invariant a `debug_assert!` can state.
- Exercise changed interactive behavior in a real terminal. Report what was actually exercised, and distinguish compilation, simulated integration, live sandbox, and remote acceptance. Never claim verification that did not happen.
- Prove the central provider journey when relevant: a real task changes tracked and untracked files, pauses, releases its worker, resumes the same conversation on a different worker, and reads preserved files before changing them. Record the exact artifacts and identities, and change one variable at a time.

## Documentation and releases

- Keep README focused on the project introduction and minimal development entry points. Do not add feature docs, configuration guides, architecture notes, or walkthroughs; write docs only as an explicitly scoped task, never as a new file to bypass that boundary.
- Tagging `vX.Y.Z` validates against `Cargo.toml`, builds three archives, writes `SHA256SUMS`, publishes the GitHub release, and regenerates the Homebrew formula. Bump and commit the version before tagging; signed annotated tags need `-m`.
- GitHub's generated release notes are a commit dump. Replace them with short hand-written notes, one paragraph per area (`Tracker`, `Remotes`, `Tasks and agents`, `Interface`, `Isolation`, `Settings and projects`), saying what an operator can now do. Lead with what upgraders notice; skip mechanics and individual fixes; treat small fixes as a patch, not a milestone.
