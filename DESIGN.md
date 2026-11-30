# Vouch engine design

Scope: everything below the app model. Places, "same as", revouches and the
fold are app-layer and deliberately absent.

## 1. The pieces

| Piece | Job | Knows about |
|---|---|---|
| **Relay** | Store and hand out opaque blobs | Public keys, blob numbers, who may read whom |
| **Core** | Keys, sealing, sync decisions. Pure: messages in, effects out | Identities, contacts, content keys |
| **Client shell** | Perform the core's effects | SQLite, one WebSocket |
| **App** | Everything a human sees | Claim bodies, places, the fold |

The core never reads a claim body. The relay never reads anything.

## 2. Identity and contacts

- **Identity** is one 32-byte seed. Two keypairs are derived from it:
  - a signing key (Ed25519), used *only* to log in to the relay;
  - an encryption key (X25519), used to receive wrapped content keys.
- **Your address** is your signing public key. It names your mailbox.
- **A contact card** is what you hand someone: both public keys plus your
  relay URL, encoded as one `vouch:` string (link or QR).
- **A contact** is your local record of a person: your name for them, and
  their card. The table is shaped so one contact can hold several cards over
  time ("Mom got a new phone"), but v1 uses one.

Mutual approval falls out of two one-way grants. When you add Bob's card you
(a) let Bob read your log and (b) start trying to read Bob's. Bob sees
nothing of yours and you see nothing of his until he adds your card too.

Contact exchange in v1: both people paste or scan each other's card. The
intended shape is one-sided, as in Signal: one person shares a card and the
other accepts in app. That needs a request channel on the relay, which is
also a spam channel, so it waits for its own design.

## 3. Keys and sealing

- **Content key:** 32 random bytes, numbered by *epoch* (0, 1, 2, …). You
  have one current epoch; every claim you write is sealed with it.
- **Sealing:** XChaCha20-Poly1305 with a random nonce. The associated data
  is `author address ‖ epoch`, so a blob cannot be replayed into another
  mailbox.
- **The MAC is the AEAD tag.** Anyone holding the content key could have
  made it, which is exactly the deniable property we chose. There is no
  separate MAC field and no signature on claims.
- **Grant:** for each contact, the list of *all* your epoch keys, sealed to
  their encryption key with HPKE. One grant per contact, replaced whole.
- **Removing a contact:** delete their grant, start a new epoch, replace
  every remaining contact's grant. They keep what they already read.
- **New contact:** gets every epoch key, so can read the backlog.

## 4. Claims on the wire

An **entry** is what the relay stores:

```
entry = epoch (u32) ‖ nonce (24 bytes) ‖ ciphertext
```

**Claim ID** = BLAKE3(author address ‖ entry bytes). It is a hash of bytes
as received; nothing is ever re-encoded.

Inside the ciphertext is a **frame**, the only plaintext structure the core
understands:

| Frame | Meaning |
|---|---|
| `Claim(bytes)` | An opaque body for the app. CBOR by app convention. |
| `Retract(claim id)` | "I deleted this." Receivers drop the body. |

## 5. The relay

A standalone WebSocket server. It shares only the message types with the
client, none of the core.

**Storage** (one SQLite file):

- `mailboxes(owner, generation, head, bytes, last_seen)`
- `entries(owner, seq, id, blob)`: `seq` counts up per mailbox and is never
  reused; `id` is the claim ID
- `grants(owner, reader, blob)`: this table *is* the read list

**Protocol.** One connection per client, authenticated once, then used for
your own mailbox and all your contacts' mailboxes. Writes carry no mailbox
name: they always go to the mailbox you logged in as.

| Client sends | Relay answers | Rule |
|---|---|---|
| (connect) | `Challenge(nonce)` | |
| `Auth(address, signature)` | `Ready(generation, head)` | Signature over the relay's hostname and the nonce. Creates your mailbox if you have none. Proves nothing about content. |
| `Append(blob)` | `Appended(id, seq)` | The same blob twice returns the same `seq`. |
| `Delete(seq)` | `Deleted(seq)` | Leaves a gap. |
| `SetGrant(reader, blob)` | `GrantSet(reader)` | Approves a reader, or replaces their grant. A reader who is following gets the new grant pushed. |
| `RemoveGrant(reader)` | `GrantRemoved(reader)` | Revokes a reader. A reader who is following gets `Denied`. |
| `Follow(owner, cursor)` | `Following(generation, head, grant)`, then `Entries` for the backlog, then `Entries` as new ones arrive | Only if you are the owner or `grants` has a row for you. Otherwise `Denied`, the same answer as for a mailbox that doesn't exist. |

Any error (bad login, oversized blob, full mailbox, malformed message) gets
an `Error(reason)` and a closed connection.

The hostname is in the signed login so that a relay you log in to cannot
replay your signature to log in as you at a different relay.

**Sync is "everything after N".** One writer plus arrival numbers means no
fingerprints and no drift detection.

**Generation** is a random ID minted with the mailbox. If the relay loses
its disk, the generation changes; readers refetch from zero and the owner
re-uploads from their local copy. The owner's device is the truth and the
relay is a cache of it.

**Retention:** a mailbox lives while its owner keeps logging in. It is
purged after a long idle period (proposal: 180 days).

**Limits:** 64 KiB per blob, 64 MiB of entries and 1024 readers per mailbox.
Text only in v1; photos need their own design.

**What the relay learns:** who you are by key, who your contacts are by
key, and how much and how often you post. Never content.

## 6. The core

One struct, one entry point:

```rust
impl Core {
    fn handle(&mut self, input: Input, rng: &mut impl CryptoRng) -> Vec<Effect>;
}
```

It holds small state in memory (identity, contacts, keys, cursors) and no
claims. No storage handle, no socket, no clock, no hidden randomness.

**Inputs**

| Input | From |
|---|---|
| `Publish(body)`, `Retract(claim id)` | App |
| `AddContact(card, name)`, `RemoveContact(id)` | App |
| `RelayConnected`, `RelayMessage(msg)`, `RelayDisconnected` | Shell |

**Effects**

| Effect | Performed by |
|---|---|
| `Send(relay message)` | Shell, on the socket |
| `Save(row)` / `Remove(row)` | Shell, in SQLite |
| `Tell(event)` | App: "claim arrived", "claim retracted", "contact connected" |

On startup the shell reads the tables and hands the core a snapshot. Every
state change the core makes is also a `Save` effect, so memory and disk
never disagree by design.

Tests are tables of inputs and expected effects. Two cores wired through an
in-memory relay model give end-to-end tests with no I/O.

## 7. Local tables (client shell)

| Table | Holds |
|---|---|
| `contacts`, `contact_cards` | The address book |
| `content_keys(owner, epoch, key)` | Your epochs and your contacts' |
| `claims(id, author, seq, entry, body, retracted)` | The log. `seq` is null for your own claims not yet uploaded, which makes this table the outbox too. |
| `cursors(owner, generation, seq)` | How far you've read each mailbox |

The seed lives in the macOS Keychain, with an export for backup.

Tables derived by the fold (places, reviews, links) come later, sit beside
these, and can always be dropped and rebuilt from `claims`.

## 8. Crates

| Crate | Contents |
|---|---|
| `vouch-proto` | Relay message types and their encoding |
| `vouch-relay` | The server |
| `vouch-core` | The pure core |
| `vouch-client` | SQLite + WebSocket shell that drives the core |
| `src/` | The GPUI app, on gpui-kit |

## 9. Known and accepted

- A contact who can also write to your mailbox (relay collusion or break-in)
  can forge a claim in your name.
- Removal is not retroactive.
- A lost seed is a lost identity; contacts must re-add you.
- One device per identity in v1.
