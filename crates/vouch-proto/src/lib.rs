//! The relay wire protocol: every message a client and a relay exchange.
//!
//! One WebSocket binary frame carries one message, encoded as CBOR. The
//! relay never looks inside a blob; everything it needs to route and gate
//! is in these types.
//!
//! A connection goes: relay sends [`ServerMsg::Challenge`], client answers
//! with [`ClientMsg::Auth`], relay sends [`ServerMsg::Ready`]. After that
//! the client may write to its own mailbox and follow others'.
//!
//! Writes have no "owner" field. The mailbox written to is always the one
//! the connection authenticated as, so writing to someone else's mailbox
//! is not expressible.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Largest entry or grant blob a relay accepts.
pub const MAX_BLOB_LEN: usize = 64 * 1024;

/// A mailbox address: the owner's Ed25519 public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Address(#[serde(with = "serde_bytes")] pub [u8; 32]);

/// Names one entry: BLAKE3(owner address ‖ blob). See [`entry_id`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EntryId(#[serde(with = "serde_bytes")] pub [u8; 32]);

/// Random ID minted with a mailbox. A cursor is only meaningful within the
/// generation it was taken in: if the relay loses a mailbox and it is
/// recreated, sequence numbers restart and the generation changes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Generation(#[serde(with = "serde_bytes")] pub [u8; 16]);

/// The relay's login challenge.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Nonce(#[serde(with = "serde_bytes")] pub [u8; 32]);

/// An Ed25519 signature over [`auth_payload`].
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Signature(#[serde(with = "serde_bytes")] pub [u8; 64]);

/// One stored blob and its arrival number within its mailbox. Numbers start
/// at 1, only go up, and are never reused; a deleted entry leaves a gap.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub seq: u64,
    #[serde(with = "serde_bytes")]
    pub blob: Vec<u8>,
}

/// How far a reader has read one mailbox.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Cursor {
    pub generation: Generation,
    pub seq: u64,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ClientMsg {
    /// Answer to the challenge. Must be the first message.
    Auth {
        address: Address,
        signature: Signature,
    },
    /// Add a blob to your mailbox. Appending a blob already there is not
    /// an error: the relay answers with its existing number.
    Append {
        #[serde(with = "serde_bytes")]
        blob: Vec<u8>,
    },
    /// Drop one of your entries. Idempotent.
    Delete { seq: u64 },
    /// Let `reader` follow your mailbox, and store the blob the relay
    /// hands them when they do. Replaces any earlier grant for `reader`.
    SetGrant {
        reader: Address,
        #[serde(with = "serde_bytes")]
        blob: Vec<u8>,
    },
    /// Stop `reader` following your mailbox. Idempotent.
    RemoveGrant { reader: Address },
    /// Ask for `owner`'s entries after the cursor, and then new ones as
    /// they arrive. No cursor, or a cursor from another generation, means
    /// everything.
    Follow {
        owner: Address,
        cursor: Option<Cursor>,
    },
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ServerMsg {
    /// Sent once, on connect.
    Challenge {
        nonce: Nonce,
    },
    /// Login accepted. Describes your own mailbox; `head` is the highest
    /// number it has ever assigned.
    Ready {
        generation: Generation,
        head: u64,
    },
    Appended {
        id: EntryId,
        seq: u64,
    },
    Deleted {
        seq: u64,
    },
    GrantSet {
        reader: Address,
    },
    GrantRemoved {
        reader: Address,
    },
    /// A follow was accepted. Backlog [`ServerMsg::Entries`] come next; the
    /// reader is caught up once it has seen `head`. `grant` is absent only
    /// when you follow your own mailbox without having granted yourself.
    Following {
        owner: Address,
        generation: Generation,
        head: u64,
        #[serde(with = "serde_bytes")]
        grant: Option<Vec<u8>>,
    },
    /// The owner replaced your grant while you were following.
    Grant {
        owner: Address,
        #[serde(with = "serde_bytes")]
        blob: Vec<u8>,
    },
    /// Entries of a mailbox you follow, in ascending order.
    Entries {
        owner: Address,
        entries: Vec<Entry>,
    },
    /// You may not follow `owner`. Also sent to a live follower whose grant
    /// was removed. A mailbox that doesn't exist gets the same answer.
    Denied {
        owner: Address,
    },
    /// The relay is closing this connection.
    Error {
        reason: ErrorReason,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ErrorReason {
    Malformed,
    NotAuthenticated,
    AlreadyAuthenticated,
    BadSignature,
    BlobTooLarge,
    QuotaExceeded,
    Internal,
}

/// The bytes a client signs to log in.
///
/// `relay_host` is the host the client dialed. Binding it stops one relay
/// from replaying another relay's challenge to log in there as the client.
pub fn auth_payload(relay_host: &str, nonce: &Nonce) -> Vec<u8> {
    const DOMAIN: &[u8] = b"vouch relay auth v1\0";
    let mut out = Vec::with_capacity(DOMAIN.len() + relay_host.len() + nonce.0.len());
    out.extend_from_slice(DOMAIN);
    out.extend_from_slice(relay_host.as_bytes());
    out.extend_from_slice(&nonce.0);
    out
}

pub fn entry_id(owner: &Address, blob: &[u8]) -> EntryId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&owner.0);
    hasher.update(blob);
    EntryId(*hasher.finalize().as_bytes())
}

pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(msg, &mut out).expect("encoding into a Vec cannot fail");
    out
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, DecodeError> {
    ciborium::from_reader(bytes).map_err(|e| DecodeError(e.to_string()))
}

#[derive(Debug)]
pub struct DecodeError(String);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed message: {}", self.0)
    }
}

impl std::error::Error for DecodeError {}

fn short_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for b in &bytes[..4] {
        write!(f, "{b:02x}")?;
    }
    f.write_str("…")
}

macro_rules! debug_as_hex {
    ($($name:ident),*) => {$(
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "("))?;
                short_hex(&self.0, f)?;
                f.write_str(")")
            }
        }
    )*};
}

debug_as_hex!(Address, EntryId, Generation, Nonce, Signature);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_a_round_trip() {
        let owner = Address([7; 32]);
        let msgs = vec![
            ServerMsg::Following {
                owner,
                generation: Generation([1; 16]),
                head: 9,
                grant: Some(vec![1, 2, 3]),
            },
            ServerMsg::Following {
                owner,
                generation: Generation([1; 16]),
                head: 0,
                grant: None,
            },
            ServerMsg::Entries {
                owner,
                entries: vec![Entry {
                    seq: 1,
                    blob: vec![0; 100],
                }],
            },
        ];
        for msg in msgs {
            assert_eq!(decode::<ServerMsg>(&encode(&msg)).unwrap(), msg);
        }
        let auth = ClientMsg::Auth {
            address: owner,
            signature: Signature([9; 64]),
        };
        assert_eq!(decode::<ClientMsg>(&encode(&auth)).unwrap(), auth);
    }

    #[test]
    fn keys_and_blobs_are_encoded_as_byte_strings() {
        let msg = ClientMsg::Append {
            blob: vec![0xAB; 1000],
        };
        // An array of integers would take about twice the blob's size.
        assert!(encode(&msg).len() < 1030);
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(decode::<ClientMsg>(b"not cbor").is_err());
    }

    #[test]
    fn the_same_blob_in_two_mailboxes_has_two_ids() {
        assert_ne!(
            entry_id(&Address([1; 32]), b"hi"),
            entry_id(&Address([2; 32]), b"hi")
        );
    }
}
