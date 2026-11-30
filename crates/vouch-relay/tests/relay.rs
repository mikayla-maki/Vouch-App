//! The relay's rules, exercised without sockets.

use ed25519_dalek::{Signer, SigningKey};
use vouch_proto::{
    Address, ClientMsg, Cursor, Entry, ErrorReason, MAX_BLOB_LEN, ServerMsg, Signature,
    auth_payload, entry_id,
};
use vouch_relay::relay::{ConnId, Output, Relay};
use vouch_relay::store::{Limits, Store};

const HOST: &str = "relay.test";
const NOW: i64 = 1_000;

fn relay() -> Relay {
    relay_with(Limits::default())
}

fn relay_with(limits: Limits) -> Relay {
    Relay::new(HOST, Store::in_memory(limits).unwrap())
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn address(seed: u8) -> Address {
    Address(key(seed).verifying_key().to_bytes())
}

fn auth(seed: u8, host: &str, challenge: &ServerMsg) -> ClientMsg {
    let ServerMsg::Challenge { nonce } = challenge else {
        panic!("expected a challenge, got {challenge:?}");
    };
    ClientMsg::Auth {
        address: address(seed),
        signature: Signature(key(seed).sign(&auth_payload(host, nonce)).to_bytes()),
    }
}

/// Connect and log in as the identity derived from `seed`.
fn login(relay: &mut Relay, seed: u8) -> ConnId {
    login_at(relay, seed, NOW).0
}

fn login_at(relay: &mut Relay, seed: u8, now: i64) -> (ConnId, ServerMsg) {
    let (conn, challenge) = relay.connect();
    let mut replies = to(conn, relay.handle(conn, auth(seed, HOST, &challenge), now));
    let ready = replies.remove(0);
    assert!(matches!(ready, ServerMsg::Ready { .. }), "got {ready:?}");
    (conn, ready)
}

/// The messages `outputs` addresses to `conn`.
fn to(conn: ConnId, outputs: Vec<Output>) -> Vec<ServerMsg> {
    outputs
        .into_iter()
        .filter_map(|output| match output {
            Output::Send(c, msg) if c == conn => Some(msg),
            _ => None,
        })
        .collect()
}

fn append(relay: &mut Relay, conn: ConnId, blob: &[u8]) -> u64 {
    let replies = to(
        conn,
        relay.handle(conn, ClientMsg::Append { blob: blob.into() }, NOW),
    );
    match replies.last() {
        Some(ServerMsg::Appended { seq, .. }) => *seq,
        other => panic!("expected Appended, got {other:?}"),
    }
}

fn grant(relay: &mut Relay, conn: ConnId, reader: u8, blob: &[u8]) -> Vec<Output> {
    relay.handle(
        conn,
        ClientMsg::SetGrant {
            reader: address(reader),
            blob: blob.into(),
        },
        NOW,
    )
}

fn follow(relay: &mut Relay, conn: ConnId, owner: u8, cursor: Option<Cursor>) -> Vec<ServerMsg> {
    let msg = ClientMsg::Follow {
        owner: address(owner),
        cursor,
    };
    to(conn, relay.handle(conn, msg, NOW))
}

/// Every entry in `msgs`, flattened.
fn entries(msgs: &[ServerMsg]) -> Vec<(u64, Vec<u8>)> {
    msgs.iter()
        .filter_map(|msg| match msg {
            ServerMsg::Entries { entries, .. } => Some(entries),
            _ => None,
        })
        .flatten()
        .map(|Entry { seq, blob }| (*seq, blob.clone()))
        .collect()
}

fn closed_with(outputs: &[Output], conn: ConnId, reason: ErrorReason) -> bool {
    outputs
        == [
            Output::Send(conn, ServerMsg::Error { reason }),
            Output::Close(conn),
        ]
}

const ALICE: u8 = 1;
const BOB: u8 = 2;
const EVE: u8 = 3;

#[test]
fn a_connection_must_log_in_before_doing_anything() {
    let mut relay = relay();
    let (conn, _challenge) = relay.connect();
    let outputs = relay.handle(conn, ClientMsg::Append { blob: vec![1] }, NOW);
    assert!(closed_with(&outputs, conn, ErrorReason::NotAuthenticated));
}

#[test]
fn a_login_signed_with_the_wrong_key_is_rejected() {
    let mut relay = relay();
    let (conn, challenge) = relay.connect();
    let ClientMsg::Auth { signature, .. } = auth(EVE, HOST, &challenge) else {
        unreachable!()
    };
    let forged = ClientMsg::Auth {
        address: address(ALICE),
        signature,
    };
    let outputs = relay.handle(conn, forged, NOW);
    assert!(closed_with(&outputs, conn, ErrorReason::BadSignature));
}

#[test]
fn a_login_signed_for_another_relay_is_rejected() {
    let mut relay = relay();
    let (conn, challenge) = relay.connect();
    let outputs = relay.handle(conn, auth(ALICE, "evil.test", &challenge), NOW);
    assert!(closed_with(&outputs, conn, ErrorReason::BadSignature));
}

#[test]
fn a_challenge_cannot_be_answered_on_another_connection() {
    let mut relay = relay();
    let (_first, challenge) = relay.connect();
    let (second, _) = relay.connect();
    let outputs = relay.handle(second, auth(ALICE, HOST, &challenge), NOW);
    assert!(closed_with(&outputs, second, ErrorReason::BadSignature));
}

#[test]
fn an_owner_reads_back_their_own_mailbox_without_a_grant() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    assert_eq!(append(&mut relay, alice, b"one"), 1);
    assert_eq!(append(&mut relay, alice, b"two"), 2);

    let replies = follow(&mut relay, alice, ALICE, None);
    assert!(matches!(
        replies[0],
        ServerMsg::Following {
            head: 2,
            grant: None,
            ..
        }
    ));
    assert_eq!(
        entries(&replies),
        [(1, b"one".to_vec()), (2, b"two".to_vec())]
    );
}

#[test]
fn appending_the_same_blob_twice_stores_it_once() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    let msg = ClientMsg::Append {
        blob: b"one".to_vec(),
    };
    let first = to(alice, relay.handle(alice, msg.clone(), NOW));
    let second = to(alice, relay.handle(alice, msg, NOW));
    let expected = ServerMsg::Appended {
        id: entry_id(&address(ALICE), b"one"),
        seq: 1,
    };
    assert_eq!(first, std::slice::from_ref(&expected));
    assert_eq!(second, [expected]);
    assert_eq!(entries(&follow(&mut relay, alice, ALICE, None)).len(), 1);
}

#[test]
fn a_stranger_is_denied_and_cannot_tell_whether_the_mailbox_exists() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    append(&mut relay, alice, b"secret");
    let eve = login(&mut relay, EVE);

    let existing = follow(&mut relay, eve, ALICE, None);
    assert_eq!(
        existing,
        [ServerMsg::Denied {
            owner: address(ALICE)
        }]
    );
    let missing = follow(&mut relay, eve, 99, None);
    assert_eq!(missing, [ServerMsg::Denied { owner: address(99) }]);

    // Denied followers get no live pushes either.
    let outputs = relay.handle(alice, ClientMsg::Append { blob: vec![2] }, NOW);
    assert!(to(eve, outputs).is_empty());
}

#[test]
fn a_granted_reader_gets_the_grant_the_backlog_and_then_live_entries() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    append(&mut relay, alice, b"old");
    grant(&mut relay, alice, BOB, b"keys for bob");

    let bob = login(&mut relay, BOB);
    let replies = follow(&mut relay, bob, ALICE, None);
    assert!(matches!(
        &replies[0],
        ServerMsg::Following { head: 1, grant: Some(g), .. } if g == b"keys for bob"
    ));
    assert_eq!(entries(&replies), [(1, b"old".to_vec())]);

    let outputs = relay.handle(
        alice,
        ClientMsg::Append {
            blob: b"new".to_vec(),
        },
        NOW,
    );
    assert_eq!(entries(&to(bob, outputs)), [(2, b"new".to_vec())]);
}

#[test]
fn a_grant_lets_in_only_the_reader_it_names() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    grant(&mut relay, alice, BOB, b"keys for bob");
    let eve = login(&mut relay, EVE);
    assert!(matches!(
        follow(&mut relay, eve, ALICE, None)[..],
        [ServerMsg::Denied { .. }]
    ));
}

#[test]
fn a_cursor_skips_what_the_reader_already_has() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    for blob in [b"a", b"b", b"c"] {
        append(&mut relay, alice, blob);
    }
    let replies = follow(&mut relay, alice, ALICE, None);
    let ServerMsg::Following { generation, .. } = replies[0] else {
        panic!()
    };

    let cursor = Cursor { generation, seq: 2 };
    let replies = follow(&mut relay, alice, ALICE, Some(cursor));
    assert_eq!(entries(&replies), [(3, b"c".to_vec())]);
}

#[test]
fn a_cursor_from_another_generation_restarts_from_the_beginning() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    append(&mut relay, alice, b"a");
    append(&mut relay, alice, b"b");

    let stale = Cursor {
        generation: vouch_proto::Generation([0xEE; 16]),
        seq: 2,
    };
    let replies = follow(&mut relay, alice, ALICE, Some(stale));
    assert_eq!(entries(&replies).len(), 2);
}

#[test]
fn a_large_backlog_arrives_whole_and_in_order() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    let blobs: Vec<Vec<u8>> = (0..40u8).map(|i| vec![i; 30_000]).collect();
    for blob in &blobs {
        append(&mut relay, alice, blob);
    }
    let replies = follow(&mut relay, alice, ALICE, None);
    assert!(replies.len() > 2, "expected the backlog split into batches");
    let got = entries(&replies);
    assert_eq!(got.len(), 40);
    for (i, (seq, blob)) in got.iter().enumerate() {
        assert_eq!(*seq, i as u64 + 1);
        assert_eq!(blob, &blobs[i]);
    }
}

#[test]
fn removing_a_grant_cuts_off_a_live_reader() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    grant(&mut relay, alice, BOB, b"keys");
    let bob = login(&mut relay, BOB);
    follow(&mut relay, bob, ALICE, None);

    let outputs = relay.handle(
        alice,
        ClientMsg::RemoveGrant {
            reader: address(BOB),
        },
        NOW,
    );
    assert_eq!(
        to(bob, outputs),
        [ServerMsg::Denied {
            owner: address(ALICE)
        }]
    );

    let outputs = relay.handle(alice, ClientMsg::Append { blob: vec![1] }, NOW);
    assert!(to(bob, outputs).is_empty());
    assert!(matches!(
        follow(&mut relay, bob, ALICE, None)[..],
        [ServerMsg::Denied { .. }]
    ));
}

#[test]
fn replacing_a_grant_pushes_it_to_that_reader_only() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    grant(&mut relay, alice, BOB, b"epoch 0");
    grant(&mut relay, alice, EVE, b"epoch 0");
    let bob = login(&mut relay, BOB);
    let eve = login(&mut relay, EVE);
    follow(&mut relay, bob, ALICE, None);
    follow(&mut relay, eve, ALICE, None);

    let outputs = grant(&mut relay, alice, BOB, b"epochs 0 and 1");
    assert_eq!(
        to(bob, outputs.clone()),
        [ServerMsg::Grant {
            owner: address(ALICE),
            blob: b"epochs 0 and 1".to_vec()
        }]
    );
    assert!(to(eve, outputs).is_empty());
}

#[test]
fn a_deleted_entry_is_gone_and_its_number_is_never_reused() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    append(&mut relay, alice, b"keep");
    append(&mut relay, alice, b"regret");

    let delete = ClientMsg::Delete { seq: 2 };
    let replies = to(alice, relay.handle(alice, delete.clone(), NOW));
    assert_eq!(replies, [ServerMsg::Deleted { seq: 2 }]);
    // Deleting again is not an error.
    assert_eq!(to(alice, relay.handle(alice, delete, NOW)), replies);

    assert_eq!(append(&mut relay, alice, b"next"), 3);
    assert_eq!(
        entries(&follow(&mut relay, alice, ALICE, None)),
        [(1, b"keep".to_vec()), (3, b"next".to_vec())]
    );
}

#[test]
fn an_oversized_blob_is_refused() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    let blob = vec![0; MAX_BLOB_LEN + 1];
    let outputs = relay.handle(alice, ClientMsg::Append { blob }, NOW);
    assert!(closed_with(&outputs, alice, ErrorReason::BlobTooLarge));
}

#[test]
fn a_full_mailbox_refuses_appends_until_something_is_deleted() {
    let limits = Limits {
        mailbox_bytes: 100,
        ..Limits::default()
    };
    let mut relay = relay_with(limits);
    let alice = login(&mut relay, ALICE);
    append(&mut relay, alice, &[1; 60]);

    let blob = vec![2; 60];
    let outputs = relay.handle(alice, ClientMsg::Append { blob: blob.clone() }, NOW);
    assert!(closed_with(&outputs, alice, ErrorReason::QuotaExceeded));

    let alice = login(&mut relay, ALICE);
    relay.handle(alice, ClientMsg::Delete { seq: 1 }, NOW);
    assert_eq!(append(&mut relay, alice, &blob), 2);
}

#[test]
fn a_mailbox_can_grant_only_so_many_readers() {
    let limits = Limits {
        grants: 1,
        ..Limits::default()
    };
    let mut relay = relay_with(limits);
    let alice = login(&mut relay, ALICE);
    grant(&mut relay, alice, BOB, b"v1");
    // Replacing an existing grant doesn't count against the limit.
    let outputs = grant(&mut relay, alice, BOB, b"v2");
    assert!(matches!(
        to(alice, outputs)[..],
        [ServerMsg::GrantSet { .. }]
    ));
    let outputs = grant(&mut relay, alice, EVE, b"v1");
    assert!(closed_with(&outputs, alice, ErrorReason::QuotaExceeded));
}

#[test]
fn a_closed_connection_gets_no_more_pushes() {
    let mut relay = relay();
    let alice = login(&mut relay, ALICE);
    grant(&mut relay, alice, BOB, b"keys");
    let bob = login(&mut relay, BOB);
    follow(&mut relay, bob, ALICE, None);

    relay.disconnect(bob);
    relay.disconnect(bob);
    let outputs = relay.handle(alice, ClientMsg::Append { blob: vec![1] }, NOW);
    assert!(to(bob, outputs).is_empty());
}

#[test]
fn an_idle_mailbox_is_purged_and_returns_as_a_new_generation() {
    let mut relay = relay();
    let (alice, before) = login_at(&mut relay, ALICE, 100);
    append(&mut relay, alice, b"old");
    grant(&mut relay, alice, BOB, b"keys");
    login_at(&mut relay, BOB, 500);

    assert_eq!(relay.purge_idle(300), 1);

    let bob = login(&mut relay, BOB);
    assert!(matches!(
        follow(&mut relay, bob, ALICE, None)[..],
        [ServerMsg::Denied { .. }]
    ));

    let (alice, after) = login_at(&mut relay, ALICE, 600);
    let (
        ServerMsg::Ready {
            generation: old, ..
        },
        ServerMsg::Ready { generation, head },
    ) = (before, after)
    else {
        panic!()
    };
    assert_ne!(old, generation);
    assert_eq!(head, 0);
    assert!(entries(&follow(&mut relay, alice, ALICE, None)).is_empty());
}

#[test]
fn logging_in_again_keeps_the_mailbox() {
    let mut relay = relay();
    let (alice, first) = login_at(&mut relay, ALICE, 100);
    append(&mut relay, alice, b"one");
    relay.disconnect(alice);

    let (_, second) = login_at(&mut relay, ALICE, 200);
    let (
        ServerMsg::Ready { generation: a, .. },
        ServerMsg::Ready {
            generation: b,
            head,
        },
    ) = (first, second)
    else {
        panic!()
    };
    assert_eq!(a, b);
    assert_eq!(head, 1);
}
