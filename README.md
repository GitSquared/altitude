# ⛰  altitude

**altitude helps you get shit done with agents.**

i care more about what gets built and the decisions made along the way, than how a very verbose harness and agent cares to narrate me its every side-quest. i already have both team and personal task trackers and don't want my agent sessions list to become a third distinct one to manage. i parallelize my work massively and need agents to understand my attention is a precious resource that needs to be earned, not a direct message channel they can take as granted. i don't trust LLMs about unsupervised access to a shell on my home machine.

so i built **altitude**. it:
- focuses on tasks and decisions, not chat logs
- uses strong microsandbox primitives for agents isolation & host machine flexibility
- drives agents to be more autonomous using a set of opinionated rules and organize attention requests in rationalized "signals"
- plugs in bidirectionally with your existing tools (coding harness, version control, task tracker) rather than replacing them
- supports "remotes" deployment for letting your task run even when your primary device isn't awake

## install

on macOS (apple silicon), via Homebrew:

```sh
brew tap gitsquared/altitude https://github.com/gitsquared/altitude
brew install gitsquared/altitude/altitude
```

on Linux (the host needs KVM access):

```sh
curl -fsSL https://raw.githubusercontent.com/gitsquared/altitude/main/install.sh | sh
```

the installer verifies the release checksum and puts the binary in `~/.local/bin`.
set `ALTITUDE_VERSION` to pin a release, or `ALTITUDE_INSTALL_DIR` to install
somewhere else.

## call a remote from a script

`altitude serve once --json` reads one version 1 request to EOF and emits one
JSON line. Without `--json`, the existing text and request-file commands are
unchanged.

```sh
printf '%s\n' '{"version":1,"request":{"type":"tick"}}' | altitude serve once --json
# {"status":"idle","version":1}
```

A Linear receiver sends a request of type `linear` instead, with
`body_base64` (standard base64 of the original request bytes, up to 1 MiB),
`signature` (the `linear-signature` header), and `delivery_id` (the
`linear-delivery` header). Do not reserialize the webhook body. An
`admitted` or `duplicate` result includes the same durable `task_id`;
admission does not run the task. Schedule a separate tick.

For HTTPS worker completion, the checkpoint transport accepts up to 2.5 MiB
of encoded binary checkpoint data before base64, and up to 16 MiB after
decompression. Keep the signed JSON request limit at least 3,560,792 bytes
while retaining the 4 KiB worker control and 1 MiB Linear body limits.

Exit 0 means the invocation finished, not that a task succeeded. A tick may
return `idle`, `queued`, `settled`, `paused`, `completed`, `failed` or
`rested`; inspect its status before taking action. Exit 1 distinguishes
`input_refused`, `store_busy`, `reconnecting`, `recovery_failed` and
`unavailable`. Retry a delivery with the same id and bytes, and back off if
the store is busy or a worker is reconnecting. If ownership stays stuck after
a crash, verify the previous invocation is gone before running store
reconciliation; never assume a busy store is abandoned.

## development

altitude is built as a single Rust binary.

```sh
cargo run
```

for automatic rebuilds and restarts on save (macOS):

```sh
brew install just watchexec
just dev
```

check changes with `cargo fmt --check`, `cargo check`, and `cargo clippy -- -D warnings`.


## license

[Business Source License 1.1](LICENSE) — source available, non-commercial self-hosting permitted. converts to MIT on 2050-01-01. commercial use requires a license from the author.

---

###### © 2026 Gabriel Saillard <gabriel@saillard.dev>
