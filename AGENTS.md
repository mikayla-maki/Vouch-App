# Vouch — agent field guide

Vouch is being rebooted. The design is being resettled in conversation with
Mikayla; nothing about the existing code's design is binding. All Rust, GPUI.

The public repo is `github.com/mikayla-maki/Vouch-App`; a relay runs at
`vouch-app.online`.

[DESIGN.md](DESIGN.md) is how the pieces fit together. [PLAN.md](PLAN.md)
is the build order and what is done.

## Workspace map

| Crate | What it is |
|---|---|
| `crates/vouch-proto` | The relay wire protocol: message types and their CBOR encoding. |
| `crates/vouch-relay` | The relay: `store.rs` (SQLite), `relay.rs` (rules, no sockets), `server.rs` (WebSockets). |

## Conventions

- **Design first, explicit go.** Mikayla settles design in conversation
  before implementation. "Thoughts?" means assessment only — do not build.
- Never commit or push without being asked; never `git add -A` (stage
  files by name — user deletions in the worktree are theirs). The repo is
  public: committing publishes.
- Comments explain constraints and invariants, not narration.
- Tests are behavior-named. Workspace must stay warning-free.
- macOS has no `timeout(1)`; use background processes + polling.

## Commands

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
```
