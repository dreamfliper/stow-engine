//! Storage (`docs/spec.md` §13.5): SQLite in WAL mode, plus an in-memory index of the change
//! headers (`cid`, `device`, `dseq`, `prev`, size) loaded at start. The index answers summaries and the
//! `prev`-closure of a pull without touching bodies; SQLite holds the envelopes.
//!
//! One process writes (the server). The `pair` CLI may write pairing codes concurrently (WAL plus
//! `busy_timeout`); it never touches `changes`, so the index cannot go stale.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use stow_engine::causal::{Summary, covered_by};
use stow_engine::change::{Cid, Envelope};
use stow_engine::hlc::DeviceId;
use rusqlite::{Connection, OptionalExtension, params};

use crate::util::{hex, instant, new_pairing_code, new_token, normalize_code, now_ms, random_bytes, sha256};

pub const SCHEMA_VERSION: i64 = 2;

/// Schema 1 as the first relay created it; schema 2 is this plus `MIGRATE_1_TO_2`.
pub const SCHEMA_1: &str = "
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT, created_at TEXT NOT NULL);
CREATE TABLE tokens (id INTEGER PRIMARY KEY, token_sha256 BLOB NOT NULL UNIQUE,
  account_id INTEGER NOT NULL REFERENCES accounts(id), device_id TEXT NOT NULL, name TEXT NOT NULL,
  client_version TEXT, created_at TEXT NOT NULL, last_seen_at TEXT, revoked_at TEXT);
CREATE TABLE pairing_codes (code_sha256 BLOB PRIMARY KEY, account_id INTEGER NOT NULL REFERENCES accounts(id),
  expires_at TEXT NOT NULL);
CREATE TABLE changes (account_id INTEGER NOT NULL, cid TEXT NOT NULL, device_id TEXT NOT NULL,
  dseq INTEGER NOT NULL, prev TEXT, envelope BLOB NOT NULL, received_at TEXT NOT NULL,
  PRIMARY KEY (account_id, cid));
CREATE INDEX changes_by_chain ON changes (account_id, device_id, dseq);
CREATE TABLE snapshots (id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL, uploaded_by TEXT NOT NULL,
  covers TEXT NOT NULL, enc TEXT NOT NULL, body BLOB NOT NULL, sha256 BLOB NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE state_hashes (account_id INTEGER, device_id TEXT, covers_sha256 BLOB, state_sha256 BLOB, at TEXT,
  PRIMARY KEY (account_id, device_id));
";

/// Compaction: the headers of changes whose envelopes were dropped because a snapshot covers them (`POST /v1/compact`).
/// They keep the summary and the pull's `prev`-closure exact; the body is gone.
const MIGRATE_1_TO_2: &str = "
CREATE TABLE pruned_changes (account_id INTEGER NOT NULL, cid TEXT NOT NULL, device_id TEXT NOT NULL,
  dseq INTEGER NOT NULL, prev TEXT, snapshot_id INTEGER NOT NULL, pruned_at TEXT NOT NULL,
  PRIMARY KEY (account_id, cid));
UPDATE meta SET value = '2' WHERE key = 'schema_version';
PRAGMA user_version = 2;
";

/// The personal phase has one account (§13.3); every row is still scoped by `account_id`.
pub const PERSONAL_ACCOUNT: i64 = 1;

fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(rusqlite::Error::InvalidQuery);
    }
    // temp_store=MEMORY: the container's root file system is read-only.
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")
}

/// Opens (creating when needed) the database with its schema, the relay id and the personal account.
pub fn open_connection(path: &Path) -> rusqlite::Result<Connection> {
    // Envelopes are stored in clear and token hashes are secrets too: the file (and so its WAL) is 0600.
    crate::util::private_file(path).map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
    let mut conn = Connection::open(path)?;
    configure(&conn)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 0 {
        tx.execute_batch(SCHEMA_1)?;
        tx.execute("INSERT INTO meta (key, value) VALUES ('relay_id', ?1)", [hex(&random_bytes::<8>())])?;
        tx.execute("INSERT INTO meta (key, value) VALUES ('schema_version', '1')", [])?;
        tx.execute(
            "INSERT INTO accounts (id, name, created_at) VALUES (?1, 'personal', ?2)",
            params![PERSONAL_ACCOUNT, instant(now_ms())],
        )?;
        tx.execute_batch(MIGRATE_1_TO_2)?;
    } else if version == 1 {
        // A relay from before compaction: the new table, in the same transaction.
        tx.execute_batch(MIGRATE_1_TO_2)?;
    } else if version > SCHEMA_VERSION {
        return Err(rusqlite::Error::ToSqlConversionFailure(format!("database schema {version} is newer than this relay ({SCHEMA_VERSION})").into()));
    }
    tx.commit()?;
    Ok(conn)
}

/// Inserts a one-time pairing code; returns the code and its expiry instant.
pub fn create_pairing_code(conn: &Connection, account: i64, ttl: Duration) -> rusqlite::Result<(String, String)> {
    let code = new_pairing_code();
    let expires = instant(now_ms() + ttl.as_millis() as i64);
    conn.execute("DELETE FROM pairing_codes WHERE expires_at <= ?1", [instant(now_ms())])?;
    conn.execute(
        "INSERT INTO pairing_codes (code_sha256, account_id, expires_at) VALUES (?1, ?2, ?3)",
        params![sha256(code.as_bytes()).to_vec(), account, expires],
    )?;
    Ok((code, expires))
}

/// `VACUUM INTO` a timestamped file under `dir`, then keep the newest `keep` backups. Uses its own connection.
pub fn backup(db_path: &Path, dir: &Path, keep: usize) -> Result<std::path::PathBuf, String> {
    crate::util::private_dir(dir)?;
    let stamp = instant(now_ms()).replace(['-', ':'], "").replace('.', "-");
    let dest = dir.join(format!("relay-{stamp}.sqlite"));
    let conn = open_connection(db_path).map_err(|e| e.to_string())?;
    // Pre-created 0600 and empty: `VACUUM INTO` writes into it and keeps the mode.
    crate::util::private_file(&dest)?;
    if let Err(e) = conn.execute("VACUUM INTO ?1", [dest.to_string_lossy().as_ref()]) {
        // Never leave a partial file that pruning would count as a backup.
        let _ = std::fs::remove_file(&dest);
        return Err(e.to_string());
    }
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("relay-") && n.ends_with(".sqlite")))
        .collect();
    names.sort();
    let excess = names.len().saturating_sub(keep.max(1));
    for old in &names[..excess] {
        let _ = std::fs::remove_file(old);
    }
    Ok(dest)
}

#[derive(Debug, Clone, Copy)]
struct ChangeRef {
    dseq: u64,
    prev: Option<Cid>,
    size: usize,
    /// The envelope was dropped (a snapshot covers it); only the header is kept.
    pruned: bool,
}

/// What one `compact` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Compaction {
    pub pruned: usize,
    pub pruned_bytes: u64,
    pub snapshots_dropped: usize,
}

/// A device token, as authenticated.
#[derive(Debug, Clone)]
pub struct TokenRow {
    pub id: i64,
    pub account_id: i64,
    pub device_id: String,
}

#[derive(Debug, Clone)]
pub struct SnapshotRow {
    pub id: i64,
    pub covers: String,
    pub enc: String,
    pub body: Option<String>,
    pub sha256: String,
    pub size: i64,
    pub by: String,
    pub created_at: String,
}

/// A snapshot row's `covers` (stored as the JSON text it was given).
fn parse_covers(text: &str) -> Option<Summary> {
    stow_engine::causal::summary_from_json(&serde_json::from_str(text).ok()?)
}

/// The pull cursor: the last `(device, dseq, cid)` returned (paging only, §13.2).
pub type PageKey = (DeviceId, u64, Cid);

pub fn page_to_string(k: &PageKey) -> String {
    format!("{}:{}:{}", k.0, k.1, k.2)
}

pub fn page_from_string(s: &str) -> Option<PageKey> {
    let mut it = s.split(':');
    let k = (DeviceId::parse(it.next()?)?, it.next()?.parse().ok()?, Cid::parse(it.next()?)?);
    it.next().is_none().then_some(k)
}

pub enum Redeem {
    Ok { token: String, token_id: i64, account_id: i64 },
    Invalid,
}

pub struct Db {
    conn: Connection,
    pub relay_id: String,
    by_cid: HashMap<Cid, ChangeRef>,
    order: BTreeSet<PageKey>,
    change_bytes: u64,
    /// The `covers` tips of the stored snapshots, by snapshot id (compaction: they anchor the summary, see `summary`).
    anchors: std::collections::BTreeMap<i64, Summary>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Db, String> {
        let conn = open_connection(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let relay_id: String =
            conn.query_row("SELECT value FROM meta WHERE key = 'relay_id'", [], |r| r.get(0)).map_err(|e| e.to_string())?;
        let mut db = Db { conn, relay_id, by_cid: HashMap::new(), order: BTreeSet::new(), change_bytes: 0, anchors: Default::default() };
        db.load_index().map_err(|e| e.to_string())?;
        Ok(db)
    }

    fn load_index(&mut self) -> rusqlite::Result<()> {
        let mut st = self
            .conn
            .prepare("SELECT cid, device_id, dseq, prev, length(envelope) FROM changes WHERE account_id = ?1")?;
        let rows = st.query_map([PERSONAL_ACCOUNT], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, i64>(4)?))
        })?;
        for row in rows {
            let (cid, dev, dseq, prev, size) = row?;
            let (Some(cid), Some(dev)) = (Cid::parse(&cid), DeviceId::parse(&dev)) else { continue };
            let r = ChangeRef { dseq: dseq as u64, prev: prev.as_deref().and_then(Cid::parse), size: size as usize, pruned: false };
            self.order.insert((dev, r.dseq, cid));
            self.change_bytes += size as u64;
            self.by_cid.insert(cid, r);
        }
        let mut st = self.conn.prepare("SELECT cid, device_id, dseq, prev FROM pruned_changes WHERE account_id = ?1")?;
        let rows = st.query_map([PERSONAL_ACCOUNT], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?)))?;
        for row in rows {
            let (cid, dev, dseq, prev) = row?;
            let (Some(cid), Some(dev)) = (Cid::parse(&cid), DeviceId::parse(&dev)) else { continue };
            self.order.insert((dev, dseq as u64, cid));
            self.by_cid.insert(cid, ChangeRef { dseq: dseq as u64, prev: prev.as_deref().and_then(Cid::parse), size: 0, pruned: true });
        }
        drop(st);
        for s in self.list_snapshots()? {
            if let Some(c) = parse_covers(&s.covers) {
                self.anchors.insert(s.id, c);
            }
        }
        Ok(())
    }

    pub fn ping(&self) -> bool {
        self.conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0)).is_ok()
    }

    /// Changes known (stored and pruned).
    pub fn change_count(&self) -> usize {
        self.by_cid.len()
    }

    /// Changes whose envelope is stored.
    pub fn stored_count(&self) -> usize {
        self.by_cid.values().filter(|r| !r.pruned).count()
    }

    pub fn create_pairing_code(&self, ttl: Duration) -> rusqlite::Result<(String, String)> {
        create_pairing_code(&self.conn, PERSONAL_ACCOUNT, ttl)
    }

    /// Consumes a valid, unexpired code and issues a token for the claimed device.
    pub fn redeem(&mut self, code: &str, device_id: &str, name: &str, client_version: Option<&str>) -> rusqlite::Result<Redeem> {
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let code_hash = sha256(normalize_code(code).as_bytes()).to_vec();
        let now = instant(now_ms());
        let account: Option<i64> = tx
            .query_row("SELECT account_id FROM pairing_codes WHERE code_sha256 = ?1 AND expires_at > ?2", params![code_hash, now], |r| r.get(0))
            .optional()?;
        let Some(account_id) = account else {
            return Ok(Redeem::Invalid);
        };
        tx.execute("DELETE FROM pairing_codes WHERE code_sha256 = ?1", [&code_hash])?;
        let token = new_token();
        tx.execute(
            "INSERT INTO tokens (token_sha256, account_id, device_id, name, client_version, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![sha256(token.as_bytes()).to_vec(), account_id, device_id, name, client_version, now],
        )?;
        let token_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Redeem::Ok { token, token_id, account_id })
    }

    pub fn authenticate(&self, token: &str) -> rusqlite::Result<Option<TokenRow>> {
        self.conn
            .query_row(
                "SELECT id, account_id, device_id FROM tokens WHERE token_sha256 = ?1 AND revoked_at IS NULL",
                [sha256(token.as_bytes()).to_vec()],
                |r| Ok(TokenRow { id: r.get(0)?, account_id: r.get(1)?, device_id: r.get(2)? }),
            )
            .optional()
    }

    /// Whether the token exists and is not revoked.
    pub fn token_active(&self, token_id: i64) -> rusqlite::Result<bool> {
        self.conn
            .query_row("SELECT 1 FROM tokens WHERE id = ?1 AND revoked_at IS NULL", [token_id], |_| Ok(()))
            .optional()
            .map(|r| r.is_some())
    }

    pub fn touch(&self, token_id: i64) -> rusqlite::Result<()> {
        self.conn.execute("UPDATE tokens SET last_seen_at = ?1 WHERE id = ?2", params![instant(now_ms()), token_id]).map(|_| ())
    }

    /// Stores each envelope unless its `cid` is held; returns `true` for the ones stored. One transaction.
    pub fn push(&mut self, envs: &[Envelope]) -> rusqlite::Result<Vec<bool>> {
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = instant(now_ms());
        let mut out = Vec::with_capacity(envs.len());
        let mut added = Vec::new();
        {
            let mut ins = tx.prepare_cached(
                "INSERT OR IGNORE INTO changes (account_id, cid, device_id, dseq, prev, envelope, received_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for e in envs {
                if self.by_cid.contains_key(&e.cid) || added.iter().any(|(c, _, _)| *c == e.cid) {
                    out.push(false);
                    continue;
                }
                let line = e.to_line();
                let n = ins.execute(params![
                    PERSONAL_ACCOUNT,
                    e.cid.to_string(),
                    e.device.to_string(),
                    e.dseq as i64,
                    e.prev.map(|c| c.to_string()),
                    line.as_bytes(),
                    now
                ])?;
                out.push(n == 1);
                if n == 1 {
                    added.push((e.cid, (e.device, e.dseq), ChangeRef { dseq: e.dseq, prev: e.prev, size: line.len(), pruned: false }));
                }
            }
        }
        tx.commit()?;
        for (cid, (dev, dseq), r) in added {
            self.order.insert((dev, dseq, cid));
            self.change_bytes += r.size as u64;
            self.by_cid.insert(cid, r);
        }
        Ok(out)
    }

    /// The tips of the stored chains, counting only changes whose whole `prev` chain is stored (§12.4) or covered by a
    /// stored snapshot (compaction). A snapshot's `covers` tips anchor a chain: what lies below them reaches a peer through
    /// the snapshot (the exchange joins the snapshots it lacks before it pulls), so it is not a gap. Without this, a
    /// device whose first changes were pruned before it ever paired (only a snapshot carries them) would never have
    /// its chain advertised, and no device could see the relay holding it.
    pub fn summary(&self) -> Summary {
        let mut closed: BTreeSet<Cid> = self.anchors.values().flat_map(|s| s.values().flatten().map(|(_, c)| *c)).collect();
        // `order` is sorted by (device, dseq), so a predecessor is always visited before its successors.
        for (_, _, c) in &self.order {
            let r = self.by_cid[c];
            if r.prev.is_none_or(|p| closed.contains(&p)) {
                closed.insert(*c);
            }
        }
        let has_child: BTreeSet<Cid> = closed.iter().filter_map(|c| self.by_cid.get(c).and_then(|r| r.prev)).collect();
        let mut out = Summary::new();
        for (d, n, c) in &self.order {
            if closed.contains(c) && !has_child.contains(c) {
                out.entry(*d).or_default().insert((*n, *c));
            }
        }
        // Anchors the relay holds no header of: the snapshot is all it has of that chain's top. (Two anchors on one
        // chain give two tips; a `prev`-closure of both is the same set, so peers read it correctly.)
        for (d, tips) in self.anchors.values().flatten() {
            for (n, c) in tips {
                if !self.by_cid.contains_key(c) && !has_child.contains(c) {
                    out.entry(*d).or_default().insert((*n, *c));
                }
            }
        }
        out
    }

    /// The stored changes not in the `prev`-closure of `have`, after `after`, in `(device, dseq, cid)` order:
    /// at most `limit` changes and `max_bytes` bytes of envelopes (always at least one). Returns the envelope
    /// lines and the page key to continue from, if more remain.
    pub fn pull(&self, have: &Summary, after: Option<PageKey>, limit: usize, max_bytes: usize) -> rusqlite::Result<(Vec<String>, Option<PageKey>)> {
        let covered = covered_by(have, |c| self.by_cid.get(c).map(|r| (r.dseq, r.prev)));
        let mut picked: Vec<PageKey> = Vec::new();
        let mut bytes = 0usize;
        let mut more = false;
        let range: Box<dyn Iterator<Item = &PageKey>> = match after {
            Some(k) => Box::new(self.order.range((std::ops::Bound::Excluded(k), std::ops::Bound::Unbounded))),
            None => Box::new(self.order.iter()),
        };
        for k in range {
            // A pruned change reaches the caller through the snapshot that covers it (the exchange joins the
            // snapshots it lacks before it pulls, §15.2).
            if covered.contains(&k.2) || self.by_cid[&k.2].pruned {
                continue;
            }
            let size = self.by_cid[&k.2].size;
            if picked.len() >= limit || (!picked.is_empty() && bytes + size > max_bytes) {
                more = true;
                break;
            }
            bytes += size;
            picked.push(*k);
        }
        let mut st = self.conn.prepare_cached("SELECT envelope FROM changes WHERE account_id = ?1 AND cid = ?2")?;
        let mut lines = Vec::with_capacity(picked.len());
        for k in &picked {
            let blob: Vec<u8> = st.query_row(params![PERSONAL_ACCOUNT, k.2.to_string()], |r| r.get(0))?;
            lines.push(String::from_utf8(blob).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, Box::new(e)))?);
        }
        Ok((lines, if more { picked.last().copied() } else { None }))
    }

    pub fn usage_bytes(&self) -> rusqlite::Result<u64> {
        let snaps: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(length(body)), 0) FROM snapshots WHERE account_id = ?1",
            [PERSONAL_ACCOUNT],
            |r| r.get(0),
        )?;
        Ok(self.change_bytes + snaps as u64)
    }

    /// Stores a snapshot, or returns the id of an identical one (same covers and hash). `(id, stored)`.
    pub fn put_snapshot(&mut self, by: &str, covers: &str, enc: &str, body: &str, sha: &[u8; 32]) -> rusqlite::Result<(i64, bool)> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM snapshots WHERE account_id = ?1 AND sha256 = ?2 AND covers = ?3",
                params![PERSONAL_ACCOUNT, sha.to_vec(), covers],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok((id, false));
        }
        self.conn.execute(
            "INSERT INTO snapshots (account_id, uploaded_by, covers, enc, body, sha256, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![PERSONAL_ACCOUNT, by, covers, enc, body.as_bytes(), sha.to_vec(), instant(now_ms())],
        )?;
        let id = self.conn.last_insert_rowid();
        if let Some(c) = parse_covers(covers) {
            self.anchors.insert(id, c);
        }
        Ok((id, true))
    }

    fn snapshot_row(r: &rusqlite::Row<'_>, with_body: bool) -> rusqlite::Result<SnapshotRow> {
        let sha: Vec<u8> = r.get(4)?;
        Ok(SnapshotRow {
            id: r.get(0)?,
            covers: r.get(1)?,
            enc: r.get(2)?,
            size: r.get(3)?,
            sha256: hex(&sha),
            by: r.get(5)?,
            created_at: r.get(6)?,
            body: if with_body { Some(String::from_utf8_lossy(&r.get::<_, Vec<u8>>(7)?).into_owned()) } else { None },
        })
    }

    pub fn list_snapshots(&self) -> rusqlite::Result<Vec<SnapshotRow>> {
        let mut st = self.conn.prepare(
            "SELECT id, covers, enc, length(body), sha256, uploaded_by, created_at FROM snapshots WHERE account_id = ?1 ORDER BY id",
        )?;
        st.query_map([PERSONAL_ACCOUNT], |r| Db::snapshot_row(r, false))?.collect()
    }

    pub fn get_snapshot(&self, id: i64) -> rusqlite::Result<Option<SnapshotRow>> {
        self.conn
            .query_row(
                "SELECT id, covers, enc, length(body), sha256, uploaded_by, created_at, body FROM snapshots WHERE account_id = ?1 AND id = ?2",
                params![PERSONAL_ACCOUNT, id],
                |r| Db::snapshot_row(r, true),
            )
            .optional()
    }

    /// Compaction (§12.8, §13.5): a device says the changes under `upto` (its stable frontier) are covered by snapshot `id`.
    /// Drops the envelopes of the changes in both `prev`-closures (keeping their headers), and the other snapshots
    /// whose every tip that snapshot covers. `None` when there is no such snapshot. One transaction.
    /// `supersedes`: snapshots the caller says its snapshot covers (it holds every header; the relay may not, for
    /// changes a device pruned before it ever pushed them). Ids that do not exist, and `id` itself, are ignored.
    pub fn compact(&mut self, id: i64, upto: &Summary, supersedes: &[i64]) -> rusqlite::Result<Option<Compaction>> {
        let Some(snap) = self.get_snapshot_meta(id)? else { return Ok(None) };
        let Some(covers) = parse_covers(&snap) else { return Ok(None) };
        let look = |c: &Cid| self.by_cid.get(c).map(|r| (r.dseq, r.prev));
        let in_snap = covered_by(&covers, look);
        let under = covered_by(upto, look);
        let mut go: Vec<Cid> = in_snap.intersection(&under).filter(|c| !self.by_cid[*c].pruned).copied().collect();
        go.sort();
        let others = self.list_snapshots()?;
        let dropped: Vec<i64> = others
            .iter()
            .filter(|s| s.id != id)
            .filter(|s| {
                supersedes.contains(&s.id)
                    || parse_covers(&s.covers).is_some_and(|c| c.values().flatten().all(|(_, cid)| in_snap.contains(cid) || covers.values().flatten().any(|x| x.1 == *cid)))
            })
            .map(|s| s.id)
            .collect();
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = instant(now_ms());
        {
            let mut mv = tx.prepare_cached(
                "INSERT OR IGNORE INTO pruned_changes (account_id, cid, device_id, dseq, prev, snapshot_id, pruned_at)
                 SELECT account_id, cid, device_id, dseq, prev, ?3, ?4 FROM changes WHERE account_id = ?1 AND cid = ?2",
            )?;
            let mut del = tx.prepare_cached("DELETE FROM changes WHERE account_id = ?1 AND cid = ?2")?;
            for c in &go {
                mv.execute(params![PERSONAL_ACCOUNT, c.to_string(), id, now])?;
                del.execute(params![PERSONAL_ACCOUNT, c.to_string()])?;
            }
            let mut drop_snap = tx.prepare_cached("DELETE FROM snapshots WHERE account_id = ?1 AND id = ?2")?;
            let mut repoint = tx.prepare_cached("UPDATE pruned_changes SET snapshot_id = ?2 WHERE account_id = ?1 AND snapshot_id = ?3")?;
            for d in &dropped {
                drop_snap.execute(params![PERSONAL_ACCOUNT, d])?;
                repoint.execute(params![PERSONAL_ACCOUNT, id, d])?;
            }
        }
        tx.commit()?;
        for d in &dropped {
            self.anchors.remove(d);
        }
        let mut out = Compaction { pruned: go.len(), snapshots_dropped: dropped.len(), pruned_bytes: 0 };
        for c in go {
            let r = self.by_cid.get_mut(&c).expect("known");
            out.pruned_bytes += r.size as u64;
            self.change_bytes -= r.size as u64;
            r.size = 0;
            r.pruned = true;
        }
        Ok(Some(out))
    }

    fn get_snapshot_meta(&self, id: i64) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row("SELECT covers FROM snapshots WHERE account_id = ?1 AND id = ?2", params![PERSONAL_ACCOUNT, id], |r| r.get(0))
            .optional()
    }

    /// Records this device's state hash and reports whether another device posted a different state for the
    /// same covers.
    pub fn state_hash(&self, device_id: &str, covers: &[u8; 32], state: &[u8; 32]) -> rusqlite::Result<bool> {
        self.conn.execute(
            "INSERT INTO state_hashes (account_id, device_id, covers_sha256, state_sha256, at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (account_id, device_id) DO UPDATE SET covers_sha256 = excluded.covers_sha256,
               state_sha256 = excluded.state_sha256, at = excluded.at",
            params![PERSONAL_ACCOUNT, device_id, covers.to_vec(), state.to_vec(), instant(now_ms())],
        )?;
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM state_hashes WHERE account_id = ?1 AND device_id <> ?2 AND covers_sha256 = ?3 AND state_sha256 <> ?4",
            params![PERSONAL_ACCOUNT, device_id, covers.to_vec(), state.to_vec()],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn list_devices(&self, account: i64) -> rusqlite::Result<Vec<serde_json::Value>> {
        let mut st = self.conn.prepare(
            "SELECT id, device_id, name, client_version, created_at, last_seen_at, revoked_at FROM tokens WHERE account_id = ?1 ORDER BY id",
        )?;
        st.query_map([account], |r| {
            Ok(serde_json::json!({
                "token_id": r.get::<_, i64>(0)?,
                "device_id": r.get::<_, String>(1)?,
                "name": r.get::<_, String>(2)?,
                "client_version": r.get::<_, Option<String>>(3)?,
                "created_at": r.get::<_, String>(4)?,
                "last_seen_at": r.get::<_, Option<String>>(5)?,
                "revoked_at": r.get::<_, Option<String>>(6)?,
            }))
        })?
        .collect()
    }

    /// Revokes a token of `account`. `None` when there is no such token; `Some(false)` when it was revoked already.
    pub fn revoke(&self, account: i64, token_id: i64) -> rusqlite::Result<Option<bool>> {
        let row: Option<Option<String>> = self
            .conn
            .query_row("SELECT revoked_at FROM tokens WHERE id = ?1 AND account_id = ?2", params![token_id, account], |r| r.get(0))
            .optional()?;
        match row {
            None => Ok(None),
            Some(Some(_)) => Ok(Some(false)),
            Some(None) => {
                self.conn.execute("UPDATE tokens SET revoked_at = ?1 WHERE id = ?2", params![instant(now_ms()), token_id])?;
                Ok(Some(true))
            }
        }
    }

    /// Folds the WAL into the main file (on shutdown).
    pub fn checkpoint(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_keys_round_trip() {
        let k = (DeviceId::parse("9f3e1a2b3c4d5e6f").unwrap(), 42, Cid::parse("5d41402abc4b2a76b9719d911017c592").unwrap());
        assert_eq!(page_from_string(&page_to_string(&k)), Some(k));
        assert_eq!(page_from_string("x"), None);
        assert_eq!(page_from_string(&(page_to_string(&k) + ":1")), None);
    }
}
