# Vouch build plan

How the design in [DESIGN.md](DESIGN.md) gets built. Execution only; how the
pieces fit together lives there.

Status: the old code was deleted for a clean start. It remains in git
history (last commit with it: `9ca2b93`) as a reference and a source of
test cases.

## Order

Each step is small enough to read in one sitting and lands with its tests.

1. ~~`vouch-proto` + `vouch-relay`: message types and the server.~~ Built.
2. `vouch-core`: identity, cards, sealing, grants.
3. `vouch-core`: the `handle` state machine.
4. `vouch-client`, ending in a headless test: Alice publishes, Bob reads,
   Alice removes Bob, Bob stops receiving.
5. The app on gpui-kit: contacts, compose, a flat feed.
6. The app model: places and the fold.
7. Redeploy the relay at `vouch-app.online`.

## Deferred

- One-sided invites: one person shares a card, the other accepts in app.
- Photos and other media.
- Multiple devices per identity.
- Direct peer-to-peer connections.
