//! The relay's disk: mailboxes, their entries, and their grants.
//!
//! Rows only. Who may call what is decided in [`crate::relay`].

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use vouch_proto::{Address, Entry, EntryId, Generation};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS mailboxes (
    owner      BLOB PRIMARY KEY,
    generation BLOB NOT NULL,
    -- Highest seq ever assigned. Kept here, not derived from entries, so
    -- deleting the newest entry never frees its number.
    head       INTEGER NOT NULL,
    bytes      INTEGER NOT NULL,
    last_seen  INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS entries (
    owner BLOB NOT NULL,
    seq   INTEGER NOT NULL,
    id    BLOB NOT NULL,
    blob  BLOB NOT NULL,
    PRIMARY KEY (owner, seq)
) WITHOUT ROWID;

CREATE UNIQUE INDEX IF NOT EXISTS entries_by_id ON entries (owner, id);

CREATE TABLE IF NOT EXISTS grants (
    owner  BLOB NOT NULL,
    reader BLOB NOT NULL,
    blob   BLOB NOT NULL,
    PRIMARY KEY (owner, reader)
) WITHOUT ROWID;
";

pub type Result<T> = rusqlite::Result<T>;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Total entry bytes one mailbox may hold.
    pub mailbox_bytes: u64,
    /// Readers one mailbox may grant.
    pub grants: u64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            mailbox_bytes: 64 * 1024 * 1024,
            grants: 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mailbox {
    pub generation: Generation,
    pub head: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Appended {
    New(u64),
    AlreadyThere(u64),
    OverQuota,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GrantSet {
    Stored,
    TooMany,
}

pub struct Store {
    db: Connection,
    limits: Limits,
}

impl Store {
    pub fn open(path: &Path, limits: Limits) -> Result<Store> {
        Store::new(Connection::open(path)?, limits)
    }

    pub fn in_memory(limits: Limits) -> Result<Store> {
        Store::new(Connection::open_in_memory()?, limits)
    }

    fn new(db: Connection, limits: Limits) -> Result<Store> {
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(SCHEMA)?;
        Ok(Store { db, limits })
    }

    /// Record that `owner` logged in, creating their mailbox with
    /// `fresh` as its generation if they have none.
    pub fn open_mailbox(&self, owner: &Address, fresh: Generation, now: i64) -> Result<Mailbox> {
        self.db.query_row(
            "INSERT INTO mailboxes (owner, generation, head, bytes, last_seen)
             VALUES (?1, ?2, 0, 0, ?3)
             ON CONFLICT (owner) DO UPDATE SET last_seen = ?3
             RETURNING generation, head",
            params![owner.0, fresh.0, now],
            read_mailbox,
        )
    }

    pub fn mailbox(&self, owner: &Address) -> Result<Option<Mailbox>> {
        self.db
            .query_row(
                "SELECT generation, head FROM mailboxes WHERE owner = ?1",
                params![owner.0],
                read_mailbox,
            )
            .optional()
    }

    pub fn append(&mut self, owner: &Address, id: &EntryId, blob: &[u8]) -> Result<Appended> {
        let tx = self.db.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT seq FROM entries WHERE owner = ?1 AND id = ?2",
                params![owner.0, id.0],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(seq) = existing {
            return Ok(Appended::AlreadyThere(seq as u64));
        }
        let seq: Option<i64> = tx
            .query_row(
                "UPDATE mailboxes SET head = head + 1, bytes = bytes + ?2
                 WHERE owner = ?1 AND bytes + ?2 <= ?3
                 RETURNING head",
                params![owner.0, blob.len() as i64, self.limits.mailbox_bytes as i64],
                |row| row.get(0),
            )
            .optional()?;
        let Some(seq) = seq else {
            return Ok(Appended::OverQuota);
        };
        tx.execute(
            "INSERT INTO entries (owner, seq, id, blob) VALUES (?1, ?2, ?3, ?4)",
            params![owner.0, seq, id.0, blob],
        )?;
        tx.commit()?;
        Ok(Appended::New(seq as u64))
    }

    pub fn delete(&mut self, owner: &Address, seq: u64) -> Result<()> {
        let tx = self.db.transaction()?;
        let freed: Option<i64> = tx
            .query_row(
                "DELETE FROM entries WHERE owner = ?1 AND seq = ?2 RETURNING length(blob)",
                params![owner.0, seq as i64],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(freed) = freed {
            tx.execute(
                "UPDATE mailboxes SET bytes = bytes - ?2 WHERE owner = ?1",
                params![owner.0, freed],
            )?;
        }
        tx.commit()
    }

    /// Entries after `after`, ascending, stopping once `max_bytes` of blobs
    /// have been collected. Returns at least one entry if any remain.
    pub fn entries_after(
        &self,
        owner: &Address,
        after: u64,
        max_bytes: usize,
    ) -> Result<Vec<Entry>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT seq, blob FROM entries WHERE owner = ?1 AND seq > ?2 ORDER BY seq",
        )?;
        let mut rows = stmt.query(params![owner.0, after as i64])?;
        let mut entries = Vec::new();
        let mut bytes = 0;
        while bytes < max_bytes
            && let Some(row) = rows.next()?
        {
            let blob: Vec<u8> = row.get(1)?;
            bytes += blob.len();
            entries.push(Entry {
                seq: row.get::<_, i64>(0)? as u64,
                blob,
            });
        }
        Ok(entries)
    }

    pub fn set_grant(
        &mut self,
        owner: &Address,
        reader: &Address,
        blob: &[u8],
    ) -> Result<GrantSet> {
        let tx = self.db.transaction()?;
        let replaced = tx.execute(
            "UPDATE grants SET blob = ?3 WHERE owner = ?1 AND reader = ?2",
            params![owner.0, reader.0, blob],
        )?;
        if replaced == 0 {
            let count: i64 = tx.query_row(
                "SELECT count(*) FROM grants WHERE owner = ?1",
                params![owner.0],
                |row| row.get(0),
            )?;
            if count as u64 >= self.limits.grants {
                return Ok(GrantSet::TooMany);
            }
            tx.execute(
                "INSERT INTO grants (owner, reader, blob) VALUES (?1, ?2, ?3)",
                params![owner.0, reader.0, blob],
            )?;
        }
        tx.commit()?;
        Ok(GrantSet::Stored)
    }

    pub fn remove_grant(&self, owner: &Address, reader: &Address) -> Result<()> {
        self.db.execute(
            "DELETE FROM grants WHERE owner = ?1 AND reader = ?2",
            params![owner.0, reader.0],
        )?;
        Ok(())
    }

    pub fn grant(&self, owner: &Address, reader: &Address) -> Result<Option<Vec<u8>>> {
        self.db
            .query_row(
                "SELECT blob FROM grants WHERE owner = ?1 AND reader = ?2",
                params![owner.0, reader.0],
                |row| row.get(0),
            )
            .optional()
    }

    /// Drop every mailbox whose owner last logged in before `cutoff`, with
    /// its entries and the grants it issued. Returns how many were dropped.
    pub fn purge_idle(&mut self, cutoff: i64) -> Result<usize> {
        const IDLE: &str = "(SELECT owner FROM mailboxes WHERE last_seen < ?1)";
        let tx = self.db.transaction()?;
        tx.execute(
            &format!("DELETE FROM entries WHERE owner IN {IDLE}"),
            params![cutoff],
        )?;
        tx.execute(
            &format!("DELETE FROM grants WHERE owner IN {IDLE}"),
            params![cutoff],
        )?;
        let purged = tx.execute(
            "DELETE FROM mailboxes WHERE last_seen < ?1",
            params![cutoff],
        )?;
        tx.commit()?;
        Ok(purged)
    }
}

fn read_mailbox(row: &rusqlite::Row<'_>) -> Result<Mailbox> {
    Ok(Mailbox {
        generation: Generation(row.get(0)?),
        head: row.get::<_, i64>(1)? as u64,
    })
}
