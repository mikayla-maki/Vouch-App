//! The relay's rules, with no sockets: messages in, addressed messages out.
//!
//! [`Relay::handle`] takes one message from one connection and returns
//! what to send to whom. The WebSocket layer in [`crate::server`] only
//! moves bytes, so everything here is testable without a network.
//!
//! The rules:
//! - A connection is nobody until it signs the challenge.
//! - You write only to your own mailbox.
//! - You may follow a mailbox if you own it or its owner granted you.
//! - Any error closes the connection.

use std::collections::{BTreeSet, HashMap};

use ed25519_dalek::{Signature, VerifyingKey};
use vouch_proto::{
    Address, ClientMsg, Entry, ErrorReason, Generation, MAX_BLOB_LEN, Nonce, ServerMsg,
    auth_payload, entry_id,
};

use crate::store::{Appended, GrantSet, Store};

/// Blob bytes per backlog [`ServerMsg::Entries`] message, roughly.
const BACKLOG_BATCH_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct ConnId(u64);

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Output {
    Send(ConnId, ServerMsg),
    Close(ConnId),
}

enum Conn {
    Challenged(Nonce),
    Ready {
        address: Address,
        following: BTreeSet<Address>,
    },
}

pub struct Relay {
    /// The name clients dial; part of what they sign to log in.
    host: String,
    store: Store,
    next_conn: u64,
    conns: HashMap<ConnId, Conn>,
    /// Mailbox → the connections that get its new entries pushed.
    followers: HashMap<Address, BTreeSet<ConnId>>,
}

type Fallible<T> = Result<T, ErrorReason>;

impl Relay {
    pub fn new(host: impl Into<String>, store: Store) -> Relay {
        Relay {
            host: host.into(),
            store,
            next_conn: 0,
            conns: HashMap::new(),
            followers: HashMap::new(),
        }
    }

    /// A socket opened. Returns its id and the challenge to send it.
    pub fn connect(&mut self) -> (ConnId, ServerMsg) {
        let conn = ConnId(self.next_conn);
        self.next_conn += 1;
        let nonce = Nonce(random());
        self.conns.insert(conn, Conn::Challenged(nonce));
        (conn, ServerMsg::Challenge { nonce })
    }

    /// A socket closed. Safe to call twice.
    pub fn disconnect(&mut self, conn: ConnId) {
        if let Some(Conn::Ready { following, .. }) = self.conns.remove(&conn) {
            for owner in following {
                self.unfollow(&owner, conn);
            }
        }
    }

    /// `now` is Unix seconds.
    pub fn handle(&mut self, conn: ConnId, msg: ClientMsg, now: i64) -> Vec<Output> {
        let mut out = Vec::new();
        if let Err(reason) = self.dispatch(conn, msg, now, &mut out) {
            self.disconnect(conn);
            out.push(Output::Send(conn, ServerMsg::Error { reason }));
            out.push(Output::Close(conn));
        }
        out
    }

    /// Drop mailboxes whose owners last logged in before `cutoff`.
    pub fn purge_idle(&mut self, cutoff: i64) -> usize {
        self.store.purge_idle(cutoff).unwrap_or_else(|e| {
            eprintln!("purge failed: {e}");
            0
        })
    }

    fn dispatch(
        &mut self,
        conn: ConnId,
        msg: ClientMsg,
        now: i64,
        out: &mut Vec<Output>,
    ) -> Fallible<()> {
        let me = match (self.conns.get(&conn), &msg) {
            (None, _) => return Err(ErrorReason::NotAuthenticated),
            (Some(Conn::Challenged(nonce)), ClientMsg::Auth { address, signature }) => {
                let payload = auth_payload(&self.host, nonce);
                let valid = VerifyingKey::from_bytes(&address.0).is_ok_and(|key| {
                    key.verify_strict(&payload, &Signature::from_bytes(&signature.0))
                        .is_ok()
                });
                if !valid {
                    return Err(ErrorReason::BadSignature);
                }
                let mailbox = self
                    .store
                    .open_mailbox(address, Generation(random()), now)
                    .map_err(internal)?;
                self.conns.insert(
                    conn,
                    Conn::Ready {
                        address: *address,
                        following: BTreeSet::new(),
                    },
                );
                out.push(Output::Send(
                    conn,
                    ServerMsg::Ready {
                        generation: mailbox.generation,
                        head: mailbox.head,
                    },
                ));
                return Ok(());
            }
            (Some(Conn::Challenged(_)), _) => return Err(ErrorReason::NotAuthenticated),
            (Some(Conn::Ready { .. }), ClientMsg::Auth { .. }) => {
                return Err(ErrorReason::AlreadyAuthenticated);
            }
            (Some(Conn::Ready { address, .. }), _) => *address,
        };

        match msg {
            ClientMsg::Auth { .. } => unreachable!("handled above"),

            ClientMsg::Append { blob } => {
                check_len(&blob)?;
                let id = entry_id(&me, &blob);
                let seq = match self.store.append(&me, &id, &blob).map_err(internal)? {
                    Appended::OverQuota => return Err(ErrorReason::QuotaExceeded),
                    Appended::AlreadyThere(seq) => seq,
                    Appended::New(seq) => {
                        let push = ServerMsg::Entries {
                            owner: me,
                            entries: vec![Entry { seq, blob }],
                        };
                        for follower in self.followers_of(&me, None) {
                            out.push(Output::Send(follower, push.clone()));
                        }
                        seq
                    }
                };
                out.push(Output::Send(conn, ServerMsg::Appended { id, seq }));
            }

            ClientMsg::Delete { seq } => {
                self.store.delete(&me, seq).map_err(internal)?;
                out.push(Output::Send(conn, ServerMsg::Deleted { seq }));
            }

            ClientMsg::SetGrant { reader, blob } => {
                check_len(&blob)?;
                match self
                    .store
                    .set_grant(&me, &reader, &blob)
                    .map_err(internal)?
                {
                    GrantSet::TooMany => return Err(ErrorReason::QuotaExceeded),
                    GrantSet::Stored => {}
                }
                let push = ServerMsg::Grant { owner: me, blob };
                for follower in self.followers_of(&me, Some(&reader)) {
                    out.push(Output::Send(follower, push.clone()));
                }
                out.push(Output::Send(conn, ServerMsg::GrantSet { reader }));
            }

            ClientMsg::RemoveGrant { reader } => {
                self.store.remove_grant(&me, &reader).map_err(internal)?;
                // The owner needs no grant to follow their own mailbox.
                if reader != me {
                    for follower in self.followers_of(&me, Some(&reader)) {
                        self.unfollow(&me, follower);
                        if let Some(Conn::Ready { following, .. }) = self.conns.get_mut(&follower) {
                            following.remove(&me);
                        }
                        out.push(Output::Send(follower, ServerMsg::Denied { owner: me }));
                    }
                }
                out.push(Output::Send(conn, ServerMsg::GrantRemoved { reader }));
            }

            ClientMsg::Follow { owner, cursor } => {
                let grant = self.store.grant(&owner, &me).map_err(internal)?;
                let mailbox = self.store.mailbox(&owner).map_err(internal)?;
                let allowed = owner == me || grant.is_some();
                let Some(mailbox) = mailbox.filter(|_| allowed) else {
                    out.push(Output::Send(conn, ServerMsg::Denied { owner }));
                    return Ok(());
                };

                // Subscribing and reading the backlog happen inside one
                // `handle` call, so no append can fall between them.
                self.followers.entry(owner).or_default().insert(conn);
                if let Some(Conn::Ready { following, .. }) = self.conns.get_mut(&conn) {
                    following.insert(owner);
                }
                out.push(Output::Send(
                    conn,
                    ServerMsg::Following {
                        owner,
                        generation: mailbox.generation,
                        head: mailbox.head,
                        grant,
                    },
                ));

                let mut after = cursor
                    .filter(|c| c.generation == mailbox.generation)
                    .map_or(0, |c| c.seq);
                loop {
                    let entries = self
                        .store
                        .entries_after(&owner, after, BACKLOG_BATCH_BYTES)
                        .map_err(internal)?;
                    let Some(last) = entries.last() else { break };
                    after = last.seq;
                    out.push(Output::Send(conn, ServerMsg::Entries { owner, entries }));
                }
            }
        }
        Ok(())
    }

    /// Connections following `owner`; with `only`, just those logged in as
    /// that address.
    fn followers_of(&self, owner: &Address, only: Option<&Address>) -> Vec<ConnId> {
        let Some(conns) = self.followers.get(owner) else {
            return Vec::new();
        };
        conns
            .iter()
            .copied()
            .filter(|conn| match (only, self.conns.get(conn)) {
                (None, _) => true,
                (Some(only), Some(Conn::Ready { address, .. })) => address == only,
                (Some(_), _) => false,
            })
            .collect()
    }

    fn unfollow(&mut self, owner: &Address, conn: ConnId) {
        if let Some(conns) = self.followers.get_mut(owner) {
            conns.remove(&conn);
            if conns.is_empty() {
                self.followers.remove(owner);
            }
        }
    }
}

fn check_len(blob: &[u8]) -> Fallible<()> {
    if blob.len() > MAX_BLOB_LEN {
        return Err(ErrorReason::BlobTooLarge);
    }
    Ok(())
}

fn internal(e: rusqlite::Error) -> ErrorReason {
    eprintln!("storage error: {e}");
    ErrorReason::Internal
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the OS random source is unavailable");
    bytes
}
