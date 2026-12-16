//! The print journal's database, `print_journal.db`, and its files under
//! `print-journal/`: plate thumbnails at `thumbs/<entry-id>.png` and photos
//! in `photos/<entry-id>/`. Synchronous (rusqlite): call it from a blocking
//! thread. Nothing here prunes; only `delete` removes an entry.
//!
//! Errors are plain sentences for the page. The SQLite or OS detail is
//! logged here and never returned.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Datelike, TimeZone};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use super::photos::MAX_THUMBNAIL_BYTES;
use super::types::{
    EntryUpdate, FilterKind, JournalFilter, LinkCandidates, MonthSummary, NewPrint, OpenEntry,
    Outcome, Photo, PrintEnd, PrintEntry, PrintPurpose, SliceSnapshot, TrayUse, Verdict,
};
use super::JournalPaths;

/// `PRAGMA user_version` of the schema below.
pub const SCHEMA_VERSION: i64 = 3;

pub const READ_FAILED: &str = "The print journal couldn't be read.";
pub const SAVE_FAILED: &str = "The print journal couldn't be saved.";
pub const NEWER_SCHEMA: &str =
    "This print journal was made by a newer BambuMate. Update BambuMate to open it.";
pub const PHOTO_FAILED: &str = "The photo couldn't be saved.";
pub const GONE: &str = "That print isn't in the journal any more.";

/// Version 1's tables. It runs inside `migrate_to_v1`'s transaction, and
/// `IF NOT EXISTS` keeps it harmless on a journal that has them.
const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS prints (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_key TEXT NOT NULL,
    name TEXT NOT NULL,
    gcode_file TEXT,
    plate INTEGER,
    printer_model TEXT,
    started_at INTEGER NOT NULL,
    start_approx INTEGER NOT NULL DEFAULT 0,
    ended_at INTEGER,
    outcome TEXT NOT NULL DEFAULT 'printing',
    error_code INTEGER,
    hms_json TEXT NOT NULL DEFAULT '[]',
    verdict TEXT,
    tags_json TEXT NOT NULL DEFAULT '[]',
    notes TEXT NOT NULL DEFAULT '',
    slice_json TEXT,
    last_percent INTEGER,
    last_layer INTEGER,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_prints_started ON prints(started_at DESC);
CREATE INDEX IF NOT EXISTS idx_prints_outcome ON prints(outcome);
CREATE TABLE IF NOT EXISTS print_trays (
    print_id INTEGER NOT NULL REFERENCES prints(id) ON DELETE CASCADE,
    ams_id INTEGER NOT NULL,
    tray_id INTEGER NOT NULL,
    label TEXT NOT NULL,
    tray_type TEXT NOT NULL,
    color TEXT NOT NULL,
    brand TEXT NOT NULL,
    seen_order INTEGER NOT NULL,
    PRIMARY KEY (print_id, ams_id, tray_id)
);
CREATE TABLE IF NOT EXISTS print_photos (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    print_id INTEGER NOT NULL REFERENCES prints(id) ON DELETE CASCADE,
    file_name TEXT NOT NULL,
    added_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_photos_print ON print_photos(print_id);
-- session_id is a refinement_sessions id in refinement_history.db.
CREATE TABLE IF NOT EXISTS print_analyses (
    print_id INTEGER NOT NULL REFERENCES prints(id) ON DELETE CASCADE,
    session_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (print_id, session_id)
);
";

/// Creates version 1 in an immediate transaction that reads the version
/// again, so a connection that lost a race to create the journal never
/// lowers a version another one has already raised.
fn migrate_to_v1(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(save_err)?;
    let version: i64 = tx
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(read_err)?;
    if version < 1 {
        tx.execute_batch(SCHEMA_V1).map_err(save_err)?;
        tx.execute_batch("PRAGMA user_version = 1;")
            .map_err(save_err)?;
    }
    tx.commit().map_err(save_err)
}

/// Version 2 adds `purpose_json`. It runs in an immediate transaction that
/// reads the version again, so two connections can't both alter the table.
/// It also skips the `ALTER` when the column is already there, so a journal
/// left at version 1 with the column still opens and moves to version 2.
fn migrate_to_v2(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(save_err)?;
    let version: i64 = tx
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(read_err)?;
    if version < 2 {
        let has_column: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('prints') \
                 WHERE name = 'purpose_json')",
                [],
                |r| r.get(0),
            )
            .map_err(read_err)?;
        if !has_column {
            tx.execute_batch("ALTER TABLE prints ADD COLUMN purpose_json TEXT;")
                .map_err(save_err)?;
        }
        tx.execute_batch("PRAGMA user_version = 2;")
            .map_err(save_err)?;
    }
    tx.commit().map_err(save_err)
}

/// Version 3 adds `print_photos.label` (the moment a camera snapshot was
/// taken at) and `prints.snapshots_json` (a [`SnapshotLog`]). Like
/// `migrate_to_v2`, it reads the version again inside an immediate
/// transaction and adds only the columns that aren't there.
fn migrate_to_v3(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(save_err)?;
    let version: i64 = tx
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(read_err)?;
    if version < 3 {
        for (table, column) in [("print_photos", "label"), ("prints", "snapshots_json")] {
            let has_column: bool = tx
                .query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') \
                         WHERE name = '{column}')"
                    ),
                    [],
                    |r| r.get(0),
                )
                .map_err(read_err)?;
            if !has_column {
                tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT;"))
                    .map_err(save_err)?;
            }
        }
        tx.execute_batch("PRAGMA user_version = 3;")
            .map_err(save_err)?;
    }
    tx.commit().map_err(save_err)
}

/// `snapshots_json`: the moments already taken (or being taken) for the
/// entry, by `Moment::key`, and why the last one wasn't.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SnapshotLog {
    taken: Vec<String>,
    missed: Option<String>,
}

impl SnapshotLog {
    /// Unreadable JSON reads as an empty log.
    fn parse(json: Option<&str>) -> Self {
        json.and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default()
    }
}

const COLUMNS: &str = "id, job_key, name, gcode_file, plate, printer_model, started_at, \
     start_approx, ended_at, outcome, error_code, hms_json, verdict, tags_json, notes, \
     slice_json, updated_at, purpose_json, snapshots_json";

/// `?1` is a lower-cased `%…%` pattern with `\` escapes.
const SEARCH: &str = " AND (lower(p.name) LIKE ?1 ESCAPE '\\' \
     OR lower(coalesce(p.gcode_file, '')) LIKE ?1 ESCAPE '\\' \
     OR lower(p.notes) LIKE ?1 ESCAPE '\\' \
     OR EXISTS (SELECT 1 FROM print_trays t WHERE t.print_id = p.id \
         AND (lower(t.tray_type) LIKE ?1 ESCAPE '\\' OR lower(t.brand) LIKE ?1 ESCAPE '\\')))";

fn read_err(e: impl std::fmt::Display) -> String {
    tracing::warn!("print journal read failed: {e}");
    READ_FAILED.to_string()
}

fn save_err(e: impl std::fmt::Display) -> String {
    tracing::warn!("print journal write failed: {e}");
    SAVE_FAILED.to_string()
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn json_list(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

fn entry_row(r: &Row) -> rusqlite::Result<PrintEntry> {
    Ok(PrintEntry {
        id: r.get(0)?,
        job_key: r.get(1)?,
        name: r.get(2)?,
        gcode_file: r.get(3)?,
        plate: r.get(4)?,
        printer_model: r.get(5)?,
        started_at: r.get(6)?,
        start_approx: r.get(7)?,
        ended_at: r.get(8)?,
        outcome: Outcome::from_key(&r.get::<_, String>(9)?),
        error_code: r.get(10)?,
        hms: json_list(&r.get::<_, String>(11)?),
        verdict: r
            .get::<_, Option<String>>(12)?
            .as_deref()
            .and_then(Verdict::from_key),
        tags: json_list(&r.get::<_, String>(13)?),
        notes: r.get(14)?,
        slice: r
            .get::<_, Option<String>>(15)?
            .and_then(|s| serde_json::from_str(&s).ok()),
        updated_at: r.get(16)?,
        trays: Vec::new(),
        photos: Vec::new(),
        analyses: Vec::new(),
        purpose: r
            .get::<_, Option<String>>(17)?
            .and_then(|s| serde_json::from_str(&s).ok()),
        snapshot_note: SnapshotLog::parse(r.get::<_, Option<String>>(18)?.as_deref()).missed,
    })
}

/// A stored photo file name: one plain path component. Separators, `:` (a
/// drive prefix on Windows), NUL and a leading dot are all refused, so a
/// joined name can never leave the entry's folder.
pub(crate) fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':', '\0'])
        && Path::new(name).components().count() == 1
}

fn remove_file_quietly(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("print journal: could not remove {}: {e}", path.display()),
    }
}

fn remove_dir_quietly(path: &Path) {
    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("print journal: could not remove {}: {e}", path.display()),
    }
}

/// `[start of this month, start of next month)` in `now`'s time zone, as
/// Unix seconds.
pub fn month_bounds<Tz: TimeZone>(now: &DateTime<Tz>) -> (i64, i64) {
    let tz = now.timezone();
    let (year, month) = (now.year(), now.month());
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first = |y: i32, m: u32| {
        tz.with_ymd_and_hms(y, m, 1, 0, 0, 0)
            .earliest()
            .map(|t| t.timestamp())
    };
    // A local midnight that doesn't exist (a DST gap at 00:00) falls back to
    // `now`, which is rare and only narrows the month's start.
    (
        first(year, month).unwrap_or_else(|| now.timestamp()),
        first(next_year, next_month).unwrap_or(i64::MAX),
    )
}

/// What [`JournalStore::link_purpose`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Linked {
    /// The print isn't in the journal: nothing changed.
    Gone,
    /// The print now names the result. `displaced` is the other result it
    /// named before, which no longer has this print.
    Linked { displaced: Option<i64> },
}

pub struct JournalStore {
    conn: Connection,
    root: PathBuf,
}

impl JournalStore {
    /// Opens or creates the database, and refuses one made by a newer
    /// BambuMate.
    pub fn open(paths: &JournalPaths) -> Result<Self, String> {
        if let Some(parent) = paths.db.parent() {
            std::fs::create_dir_all(parent).map_err(read_err)?;
        }
        let mut conn = Connection::open(&paths.db).map_err(read_err)?;
        conn.busy_timeout(Duration::from_secs(2))
            .map_err(read_err)?;
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(read_err)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(read_err)?;
        match version {
            0 => {
                migrate_to_v1(&mut conn)?;
                migrate_to_v2(&mut conn)?;
                migrate_to_v3(&mut conn)?;
            }
            1 => {
                migrate_to_v2(&mut conn)?;
                migrate_to_v3(&mut conn)?;
            }
            2 => migrate_to_v3(&mut conn)?,
            SCHEMA_VERSION => {}
            v if v > SCHEMA_VERSION => {
                tracing::warn!("print journal schema {v} is newer than {SCHEMA_VERSION}");
                return Err(NEWER_SCHEMA.to_string());
            }
            v => return Err(read_err(format!("unexpected schema version {v}"))),
        }
        // WAL lets the recorder thread's writes and the command handlers'
        // reads proceed without blocking each other. Set after the version
        // check so a newer journal is refused without being touched.
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(read_err)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(read_err)?;
        Ok(Self {
            conn,
            root: paths.root.clone(),
        })
    }

    fn photo_dir(&self, id: i64) -> PathBuf {
        self.root.join("photos").join(id.to_string())
    }

    /// Where the entry's plate thumbnail is kept.
    pub fn thumbnail_path(&self, id: i64) -> PathBuf {
        self.root.join("thumbs").join(format!("{id}.png"))
    }

    fn exists(&self, id: i64) -> Result<bool, String> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM prints WHERE id = ?1)",
                [id],
                |r| r.get(0),
            )
            .map_err(read_err)
    }

    fn touch(&self, id: i64, now: i64) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE prints SET updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .map_err(save_err)?;
        Ok(())
    }

    pub fn start(&self, new: &NewPrint, now: i64) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO prints (job_key, name, gcode_file, plate, printer_model, \
                 started_at, start_approx, outcome, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'printing', ?8)",
                params![
                    new.job_key,
                    new.name,
                    new.gcode_file,
                    new.plate,
                    new.printer_model,
                    new.started_at,
                    new.start_approx,
                    now
                ],
            )
            .map_err(save_err)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Gives an open entry the identity the printer now reports for the
    /// same job (a `task_id` arrived, or the file name caught up). An empty
    /// `name` keeps the one known. `false` when the entry isn't open.
    pub fn rekey(
        &self,
        id: i64,
        job_key: &str,
        name: &str,
        gcode_file: Option<&str>,
        plate: Option<u32>,
        now: i64,
    ) -> Result<bool, String> {
        let changed = self
            .conn
            .execute(
                "UPDATE prints SET job_key = ?2, \
                 name = CASE WHEN trim(?3) = '' THEN name ELSE ?3 END, \
                 gcode_file = ?4, plate = ?5, updated_at = ?6 \
                 WHERE id = ?1 AND outcome = 'printing'",
                params![id, job_key, name, gcode_file, plate, now],
            )
            .map_err(save_err)?;
        Ok(changed > 0)
    }

    /// Remembers how far an open print had got, so a restart can tell the
    /// same run from a reprint. Not a user edit: `updated_at` is untouched.
    /// `layer` is `None` while the print's own layer isn't known.
    pub fn set_progress(&self, id: i64, percent: u32, layer: Option<u32>) -> Result<(), String> {
        let changed = self
            .conn
            .execute(
                "UPDATE prints SET last_percent = ?2, last_layer = ?3 WHERE id = ?1",
                params![id, percent, layer],
            )
            .map_err(save_err)?;
        if changed == 0 {
            return Err(GONE.to_string());
        }
        Ok(())
    }

    /// Records a tray once; `false` when it was already recorded. An entry
    /// that isn't there (any more) gets [`GONE`].
    pub fn add_tray(&self, id: i64, tray: &TrayUse, now: i64) -> Result<bool, String> {
        // Immediate: this reads before it writes, and a deferred transaction
        // fails at once, without the busy timeout, when another connection
        // commits in between. The watcher reports each tray only once.
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(save_err)?;
        if !self.exists(id)? {
            return Err(GONE.to_string());
        }
        let added = tx
            .execute(
                "INSERT OR IGNORE INTO print_trays \
                 (print_id, ams_id, tray_id, label, tray_type, color, brand, seen_order) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, \
                 (SELECT count(*) FROM print_trays WHERE print_id = ?1))",
                params![
                    id,
                    tray.ams_id,
                    tray.tray_id,
                    tray.label,
                    tray.tray_type,
                    tray.color,
                    tray.brand
                ],
            )
            .map_err(save_err)?;
        if added > 0 {
            self.touch(id, now)?;
        }
        tx.commit().map_err(save_err)?;
        Ok(added > 0)
    }

    /// Closes an open entry; `false` when it was not open. `Printing` is not
    /// an end: it is refused (also `false`) and nothing is written.
    pub fn end(&self, id: i64, end: &PrintEnd, now: i64) -> Result<bool, String> {
        if end.outcome == Outcome::Printing {
            tracing::warn!("print journal: refused to end entry {id} as still printing");
            return Ok(false);
        }
        let hms = serde_json::to_string(&end.hms).map_err(save_err)?;
        let changed = self
            .conn
            .execute(
                "UPDATE prints SET outcome = ?2, ended_at = ?3, error_code = ?4, \
                 hms_json = ?5, updated_at = ?6 WHERE id = ?1 AND outcome = 'printing'",
                params![
                    id,
                    end.outcome.key(),
                    end.ended_at,
                    end.error_code,
                    hms,
                    now
                ],
            )
            .map_err(save_err)?;
        Ok(changed > 0)
    }

    /// Saves the slice snapshot, and the plate thumbnail as a file when
    /// there is one, replacing any snapshot and thumbnail saved before. A
    /// thumbnail that can't be written, or is over
    /// [`MAX_THUMBNAIL_BYTES`](super::photos::MAX_THUMBNAIL_BYTES), only
    /// loses the thumbnail. An entry that isn't there (any more) gets
    /// [`GONE`] and no thumbnail file.
    ///
    /// The new thumbnail is written to a temporary file in `thumbs/` and
    /// renamed over the old one only once the row is updated, so a failed
    /// update keeps the old snapshot and its thumbnail together.
    pub fn set_slice(
        &self,
        id: i64,
        slice: &SliceSnapshot,
        thumbnail_png: Option<&[u8]>,
        now: i64,
    ) -> Result<(), String> {
        if !self.exists(id)? {
            return Err(GONE.to_string());
        }
        let mut slice = slice.clone();
        let staged = thumbnail_png.and_then(|png| self.stage_thumbnail(png));
        slice.has_thumbnail = staged.is_some();
        let changed = serde_json::to_string(&slice)
            .map_err(save_err)
            .and_then(|json| {
                self.conn
                    .execute(
                        "UPDATE prints SET slice_json = ?2, updated_at = ?3 WHERE id = ?1",
                        params![id, json, now],
                    )
                    .map_err(save_err)
            })?;
        // A staged file that isn't kept is removed when it is dropped.
        if changed == 0 {
            return Err(GONE.to_string());
        }
        let path = self.thumbnail_path(id);
        match staged {
            None => remove_file_quietly(&path),
            Some(file) => {
                if let Err(e) = file.persist(&path) {
                    tracing::warn!("print journal: thumbnail not saved: {}", e.error);
                    remove_file_quietly(&path);
                    slice.has_thumbnail = false;
                    if let Ok(json) = serde_json::to_string(&slice) {
                        if let Err(e) = self.conn.execute(
                            "UPDATE prints SET slice_json = ?2 WHERE id = ?1",
                            params![id, json],
                        ) {
                            tracing::warn!("print journal: thumbnail flag not cleared: {e}");
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// `png` in a temporary file next to the thumbnails, or `None` when it
    /// is too large or can't be written.
    fn stage_thumbnail(&self, png: &[u8]) -> Option<tempfile::NamedTempFile> {
        if png.len() as u64 > MAX_THUMBNAIL_BYTES {
            tracing::warn!(
                "print journal: thumbnail not saved: {} bytes is over the limit",
                png.len()
            );
            return None;
        }
        let dir = self.root.join("thumbs");
        let staged = std::fs::create_dir_all(&dir)
            .and_then(|()| tempfile::Builder::new().suffix(".tmp").tempfile_in(&dir))
            .and_then(|mut file| {
                use std::io::Write;
                file.write_all(png)?;
                Ok(file)
            });
        match staged {
            Ok(file) => Some(file),
            Err(e) => {
                tracing::warn!("print journal: thumbnail not saved: {e}");
                None
            }
        }
    }

    /// Unlinks the entry's slice: its snapshot and its thumbnail file go.
    /// `false` when it had none. An entry that isn't there (any more) gets
    /// [`GONE`].
    pub fn clear_slice(&self, id: i64, now: i64) -> Result<bool, String> {
        let changed = self
            .conn
            .execute(
                "UPDATE prints SET slice_json = NULL, updated_at = ?2 \
                 WHERE id = ?1 AND slice_json IS NOT NULL",
                params![id, now],
            )
            .map_err(save_err)?;
        if changed == 0 && !self.exists(id)? {
            return Err(GONE.to_string());
        }
        remove_file_quietly(&self.thumbnail_path(id));
        Ok(changed > 0)
    }

    /// Entries still printing, newest first.
    pub fn open_entries(&self) -> Result<Vec<OpenEntry>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, job_key, started_at, last_percent, last_layer FROM prints WHERE outcome = 'printing' ORDER BY id DESC")
            .map_err(read_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(OpenEntry {
                    id: r.get(0)?,
                    job_key: r.get(1)?,
                    started_at: r.get(2)?,
                    last_percent: r.get(3)?,
                    last_layer: r.get(4)?,
                })
            })
            .map_err(read_err)?;
        rows.collect::<Result<_, _>>().map_err(read_err)
    }

    fn fill(&self, mut e: PrintEntry) -> Result<PrintEntry, String> {
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT ams_id, tray_id, label, tray_type, color, brand FROM print_trays \
                     WHERE print_id = ?1 ORDER BY seen_order",
                )
                .map_err(read_err)?;
            let rows = stmt
                .query_map([e.id], |r| {
                    Ok(TrayUse {
                        ams_id: r.get(0)?,
                        tray_id: r.get(1)?,
                        label: r.get(2)?,
                        tray_type: r.get(3)?,
                        color: r.get(4)?,
                        brand: r.get(5)?,
                    })
                })
                .map_err(read_err)?;
            e.trays = rows.collect::<Result<_, _>>().map_err(read_err)?;
        }
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, file_name, added_at, label FROM print_photos \
                     WHERE print_id = ?1 ORDER BY id",
                )
                .map_err(read_err)?;
            let rows = stmt
                .query_map([e.id], |r| {
                    Ok(Photo {
                        id: r.get(0)?,
                        file_name: r.get(1)?,
                        added_at: r.get(2)?,
                        label: r.get(3)?,
                    })
                })
                .map_err(read_err)?;
            e.photos = rows.collect::<Result<_, _>>().map_err(read_err)?;
        }
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT session_id FROM print_analyses WHERE print_id = ?1 \
                     ORDER BY created_at, session_id",
                )
                .map_err(read_err)?;
            let rows = stmt.query_map([e.id], |r| r.get(0)).map_err(read_err)?;
            e.analyses = rows.collect::<Result<_, _>>().map_err(read_err)?;
        }
        Ok(e)
    }

    pub fn get(&self, id: i64) -> Result<Option<PrintEntry>, String> {
        let entry = self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM prints WHERE id = ?1"),
                [id],
                entry_row,
            )
            .optional()
            .map_err(read_err)?;
        entry.map(|e| self.fill(e)).transpose()
    }

    /// Newest first. Nothing is left out for age: the journal is never
    /// trimmed.
    pub fn list(&self, filter: &JournalFilter) -> Result<Vec<PrintEntry>, String> {
        let mut sql = format!("SELECT {COLUMNS} FROM prints p WHERE 1 = 1");
        sql.push_str(match filter.kind {
            FilterKind::All => "",
            FilterKind::NeedsVerdict => " AND p.verdict IS NULL AND p.outcome <> 'printing'",
            FilterKind::Failed => {
                " AND (p.verdict = 'failed' OR (p.verdict IS NULL AND p.outcome = 'failed'))"
            }
        });
        let query = filter.query.trim().to_lowercase();
        let pattern = format!("%{}%", escape_like(&query));
        if !query.is_empty() {
            sql.push_str(SEARCH);
        }
        sql.push_str(" ORDER BY p.started_at DESC, p.id DESC");
        let entries: Vec<PrintEntry> = {
            let mut stmt = self.conn.prepare(&sql).map_err(read_err)?;
            let rows = if query.is_empty() {
                stmt.query_map([], entry_row)
            } else {
                stmt.query_map([&pattern], entry_row)
            }
            .map_err(read_err)?;
            rows.collect::<Result<_, _>>().map_err(read_err)?
        };
        entries.into_iter().map(|e| self.fill(e)).collect()
    }

    /// Applies an annotation change; `None` when the entry is gone. A change
    /// that alters nothing writes nothing and leaves `updated_at` alone.
    pub fn update(
        &self,
        id: i64,
        update: &EntryUpdate,
        now: i64,
    ) -> Result<Option<PrintEntry>, String> {
        let Some(current) = self.get(id)? else {
            return Ok(None);
        };
        let verdict_changes = update
            .verdict
            .is_some_and(|choice| choice.verdict() != current.verdict);
        let tags_change = update.tags.as_ref().is_some_and(|t| *t != current.tags);
        let notes_change = update.notes.as_ref().is_some_and(|n| *n != current.notes);
        if !(verdict_changes || tags_change || notes_change) {
            return Ok(Some(current));
        }
        let tx = self.conn.unchecked_transaction().map_err(save_err)?;
        let found = tx
            .execute(
                "UPDATE prints SET updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .map_err(save_err)?;
        if found == 0 {
            return Ok(None);
        }
        if let Some(choice) = update.verdict {
            tx.execute(
                "UPDATE prints SET verdict = ?2 WHERE id = ?1",
                params![id, choice.verdict().map(Verdict::key)],
            )
            .map_err(save_err)?;
        }
        if let Some(tags) = &update.tags {
            let json = serde_json::to_string(tags).map_err(save_err)?;
            tx.execute(
                "UPDATE prints SET tags_json = ?2 WHERE id = ?1",
                params![id, json],
            )
            .map_err(save_err)?;
        }
        if let Some(notes) = &update.notes {
            tx.execute(
                "UPDATE prints SET notes = ?2 WHERE id = ?1",
                params![id, notes],
            )
            .map_err(save_err)?;
        }
        tx.commit().map_err(save_err)?;
        self.get(id)
    }

    /// The tally for entries started in `[from, to)`. An entry with a
    /// verdict counts by its verdict; one without counts by its known
    /// outcome (finished or failed). Unknown and printing entries count
    /// only towards `prints`. Hours sum the entries with a known end.
    pub fn month_summary(&self, from: i64, to: i64) -> Result<MonthSummary, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT verdict, outcome, started_at, ended_at FROM prints \
                 WHERE started_at >= ?1 AND started_at < ?2",
            )
            .map_err(read_err)?;
        let rows = stmt
            .query_map([from, to], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })
            .map_err(read_err)?;
        let mut s = MonthSummary::default();
        for row in rows {
            let (verdict, outcome, started, ended) = row.map_err(read_err)?;
            s.prints += 1;
            match (
                verdict.as_deref().and_then(Verdict::from_key),
                Outcome::from_key(&outcome),
            ) {
                (Some(Verdict::Good), _) => s.good += 1,
                (Some(Verdict::Usable), _) => s.usable += 1,
                (Some(Verdict::Failed), _) | (None, Outcome::Failed) => s.failed += 1,
                (None, Outcome::Finished) => s.finished += 1,
                (None, _) => {}
            }
            if let Some(end) = ended {
                s.printing_seconds += (end - started).max(0);
            }
        }
        Ok(s)
    }

    /// The newest entry that has ended, however it ended.
    pub fn last(&self) -> Result<Option<PrintEntry>, String> {
        let entry = self
            .conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM prints WHERE outcome <> 'printing' \
                     ORDER BY started_at DESC, id DESC LIMIT 1"
                ),
                [],
                entry_row,
            )
            .optional()
            .map_err(read_err)?;
        entry.map(|e| self.fill(e)).transpose()
    }

    /// Saves an already re-encoded JPEG as a new photo of the entry.
    pub fn add_photo(&self, id: i64, jpeg: &[u8], now: i64) -> Result<Photo, String> {
        self.insert_photo(id, jpeg, None, now)
    }

    /// `add_photo` with a label: a camera snapshot taken at that moment.
    pub fn add_snapshot(
        &self,
        id: i64,
        jpeg: &[u8],
        label: &str,
        now: i64,
    ) -> Result<Photo, String> {
        self.insert_photo(id, jpeg, Some(label), now)
    }

    /// Records that `moment` (a `Moment::key`) is being taken for entry
    /// `id`: false if it was already. A calibration print is photographed
    /// like any other. [`GONE`] if the entry is gone. Not a user edit:
    /// `updated_at` is untouched.
    pub fn claim_snapshot(&self, id: i64, moment: &str) -> Result<bool, String> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(save_err)?;
        let log: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT snapshots_json FROM prints WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(read_err)?;
        let Some(log) = log else {
            return Err(GONE.to_string());
        };
        let mut log = SnapshotLog::parse(log.as_deref());
        if log.taken.iter().any(|k| k == moment) {
            return Ok(false);
        }
        log.taken.push(moment.to_string());
        self.write_snapshot_log(id, &log)?;
        tx.commit().map_err(save_err)?;
        Ok(true)
    }

    /// The reason the entry's last snapshot wasn't taken.
    pub fn note_snapshot_miss(&self, id: i64, reason: &str, now: i64) -> Result<(), String> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(save_err)?;
        let log: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT snapshots_json FROM prints WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(read_err)?;
        let Some(log) = log else {
            return Err(GONE.to_string());
        };
        let mut log = SnapshotLog::parse(log.as_deref());
        log.missed = Some(reason.to_string());
        self.write_snapshot_log(id, &log)?;
        self.touch(id, now)?;
        tx.commit().map_err(save_err)
    }

    fn write_snapshot_log(&self, id: i64, log: &SnapshotLog) -> Result<(), String> {
        let json = serde_json::to_string(log).map_err(save_err)?;
        self.conn
            .execute(
                "UPDATE prints SET snapshots_json = ?2 WHERE id = ?1",
                params![id, json],
            )
            .map_err(save_err)?;
        Ok(())
    }

    fn insert_photo(
        &self,
        id: i64,
        jpeg: &[u8],
        label: Option<&str>,
        now: i64,
    ) -> Result<Photo, String> {
        if !self.exists(id)? {
            return Err(GONE.to_string());
        }
        let dir = self.photo_dir(id);
        let file_name = format!("{}.jpg", uuid::Uuid::new_v4().simple());
        let path = dir.join(&file_name);
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&path, jpeg))
            .map_err(|e| {
                tracing::warn!("print journal: photo not written: {e}");
                PHOTO_FAILED.to_string()
            })?;
        let saved = (|| {
            let tx = self.conn.unchecked_transaction().map_err(save_err)?;
            tx.execute(
                "INSERT INTO print_photos (print_id, file_name, added_at, label) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, file_name, now, label],
            )
            .map_err(save_err)?;
            let photo_id = tx.last_insert_rowid();
            self.touch(id, now)?;
            tx.commit().map_err(save_err)?;
            Ok(photo_id)
        })();
        match saved {
            Ok(photo_id) => Ok(Photo {
                id: photo_id,
                file_name,
                added_at: now,
                label: label.map(str::to_string),
            }),
            Err(e) => {
                remove_file_quietly(&path);
                Err(e)
            }
        }
    }

    /// The file of photo `photo_id` of entry `id`; `None` when it isn't
    /// that entry's photo.
    pub fn photo_path(&self, id: i64, photo_id: i64) -> Result<Option<PathBuf>, String> {
        let name: Option<String> = self
            .conn
            .query_row(
                "SELECT file_name FROM print_photos WHERE id = ?1 AND print_id = ?2",
                [photo_id, id],
                |r| r.get(0),
            )
            .optional()
            .map_err(read_err)?;
        Ok(name
            .filter(|n| is_plain_name(n))
            .map(|n| self.photo_dir(id).join(n)))
    }

    pub fn remove_photo(&self, id: i64, photo_id: i64, now: i64) -> Result<bool, String> {
        let path = self.photo_path(id, photo_id)?;
        let tx = self.conn.unchecked_transaction().map_err(save_err)?;
        let removed = tx
            .execute(
                "DELETE FROM print_photos WHERE id = ?1 AND print_id = ?2",
                [photo_id, id],
            )
            .map_err(save_err)?;
        if removed > 0 {
            self.touch(id, now)?;
        }
        tx.commit().map_err(save_err)?;
        if removed > 0 {
            if let Some(p) = path {
                remove_file_quietly(&p);
            }
        }
        Ok(removed > 0)
    }

    /// Removes the entry, its trays, photos and analysis links, and its
    /// photo and thumbnail files. The row goes first and its deletion stands
    /// even if a file can't be removed afterwards: that is logged as a
    /// warning, and `true` is still returned.
    pub fn delete(&self, id: i64) -> Result<bool, String> {
        let removed = self
            .conn
            .execute("DELETE FROM prints WHERE id = ?1", [id])
            .map_err(save_err)?;
        remove_dir_quietly(&self.photo_dir(id));
        remove_file_quietly(&self.thumbnail_path(id));
        Ok(removed > 0)
    }

    pub fn link_analysis(&self, id: i64, session_id: i64, now: i64) -> Result<(), String> {
        if !self.exists(id)? {
            return Err(GONE.to_string());
        }
        let tx = self.conn.unchecked_transaction().map_err(save_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO print_analyses (print_id, session_id, created_at) \
             VALUES (?1, ?2, ?3)",
            params![id, session_id, now],
        )
        .map_err(save_err)?;
        self.touch(id, now)?;
        tx.commit().map_err(save_err)
    }

    /// Sets what the print was for, or clears it. `false` when the entry is
    /// gone.
    pub fn set_purpose(
        &self,
        id: i64,
        purpose: Option<&PrintPurpose>,
        now: i64,
    ) -> Result<bool, String> {
        let json = purpose
            .map(serde_json::to_string)
            .transpose()
            .map_err(save_err)?;
        let n = self
            .conn
            .execute(
                "UPDATE prints SET purpose_json = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, json, now],
            )
            .map_err(save_err)?;
        Ok(n > 0)
    }

    /// Clears the purpose only if it still points at `result_id`, in one
    /// statement, so a purpose set since by another link is left alone.
    /// `false` when the entry is gone or points elsewhere.
    pub fn clear_purpose_if(&self, id: i64, result_id: i64, now: i64) -> Result<bool, String> {
        let n = self
            .conn
            .execute(
                "UPDATE prints SET purpose_json = NULL, updated_at = ?3 \
                 WHERE id = ?1 AND purpose_json IS NOT NULL \
                 AND json_extract(purpose_json, '$.calibration_result_id') = ?2",
                params![id, result_id, now],
            )
            .map_err(save_err)?;
        Ok(n > 0)
    }

    /// Links print `id` to a calibration result, and in the same immediate
    /// transaction clears `previous`'s purpose while it still points at that
    /// result ([`Self::clear_purpose_if`]), so no reader sees the result on
    /// both prints or on neither. A `previous` whose purpose can't be read
    /// keeps it (logged) and the new link still stands. A print belongs to
    /// one result: the result `id` pointed at before, when another, comes
    /// back as `displaced` for the caller to unlink. [`Linked::Gone`], with
    /// nothing changed, when `id` is gone.
    pub fn link_purpose(
        &self,
        id: i64,
        purpose: &PrintPurpose,
        previous: Option<i64>,
        now: i64,
    ) -> Result<Linked, String> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(save_err)?;
        let current: Option<Option<i64>> = match self
            .conn
            .query_row(
                "SELECT json_extract(purpose_json, '$.calibration_result_id') \
                 FROM prints WHERE id = ?1",
                [id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
        {
            Ok(found) => found,
            // A purpose that can't be read names no result to unlink.
            Err(e) => {
                tracing::warn!("journal: print {id}'s old purpose can't be read: {e}");
                self.exists(id)?.then_some(None)
            }
        };
        let Some(current) = current else {
            return Ok(Linked::Gone);
        };
        if let Some(previous) = previous.filter(|p| *p != id) {
            if let Err(e) = self.clear_purpose_if(previous, purpose.calibration_result_id, now) {
                tracing::warn!("journal: print {previous} keeps its old calibration link: {e}");
            }
        }
        if !self.set_purpose(id, Some(purpose), now)? {
            // Dropping the transaction un-does the clear.
            return Ok(Linked::Gone);
        }
        tx.commit().map_err(save_err)?;
        Ok(Linked::Linked {
            displaced: current.filter(|r| *r != purpose.calibration_result_id),
        })
    }

    /// The prints a calibration step opened at `since` may be linked to.
    /// The first is the newest print that ended since then. The four ended
    /// before it follow. With none since, the five newest ended prints come
    /// back and there is no suggestion. "Ended" means any outcome but
    /// printing: a max-speed test is often stopped on purpose.
    pub fn link_candidates(&self, since: i64) -> Result<LinkCandidates, String> {
        let suggested: Option<PrintEntry> = self
            .conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM prints WHERE outcome <> 'printing' \
                     AND COALESCE(ended_at, started_at) >= ?1 \
                     ORDER BY started_at DESC, id DESC LIMIT 1"
                ),
                [since],
                entry_row,
            )
            .optional()
            .map_err(read_err)?;
        let limit_sql = match &suggested {
            Some(_) => {
                "AND (started_at < ?1 OR (started_at = ?1 AND id < ?2)) \
                        ORDER BY started_at DESC, id DESC LIMIT 4"
            }
            None => "ORDER BY started_at DESC, id DESC LIMIT 5",
        };
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM prints WHERE outcome <> 'printing' {limit_sql}"
            ))
            .map_err(read_err)?;
        let rest: Vec<PrintEntry> = match &suggested {
            Some(first) => stmt.query_map(params![first.started_at, first.id], entry_row),
            None => stmt.query_map(params![], entry_row),
        }
        .map_err(read_err)?
        .collect::<Result<_, _>>()
        .map_err(read_err)?;
        let entries: Vec<PrintEntry> = suggested.clone().into_iter().chain(rest).collect();
        Ok(LinkCandidates {
            suggested: suggested.map(|e| e.id),
            entries: entries
                .into_iter()
                .map(|e| self.fill(e))
                .collect::<Result<_, _>>()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::types::{LinkCandidates, PrintPurpose, SliceFilament, VerdictChoice};

    fn open(dir: &tempfile::TempDir) -> JournalStore {
        JournalStore::open(&JournalPaths::in_dir(dir.path())).unwrap()
    }

    fn new_print(key: &str, name: &str, started_at: i64) -> NewPrint {
        NewPrint {
            job_key: key.into(),
            name: name.into(),
            gcode_file: Some("/data/Metadata/plate_1.gcode".into()),
            plate: Some(1),
            printer_model: Some("H2D".into()),
            started_at,
            start_approx: false,
        }
    }

    fn tray(ams_id: u32, tray_id: u32, label: &str, tray_type: &str, brand: &str) -> TrayUse {
        TrayUse {
            ams_id,
            tray_id,
            label: label.into(),
            tray_type: tray_type.into(),
            color: "FFFFFFFF".into(),
            brand: brand.into(),
        }
    }

    fn ended(outcome: Outcome, at: i64) -> PrintEnd {
        PrintEnd {
            outcome,
            ended_at: Some(at),
            error_code: None,
            hms: Vec::new(),
        }
    }

    fn verdict(s: &JournalStore, id: i64, choice: VerdictChoice) {
        let update = EntryUpdate {
            verdict: Some(choice),
            ..Default::default()
        };
        s.update(id, &update, 1).unwrap();
    }

    fn slice() -> SliceSnapshot {
        SliceSnapshot {
            model_name: "cube.stl".into(),
            model_path: "/m/cube.stl".into(),
            printer: "Bambu Lab H2D 0.4 nozzle".into(),
            process: "0.20mm Standard @BBL H2D".into(),
            filament: "Bambu PLA Basic @BBL H2D".into(),
            plate: 1,
            time_seconds: 843,
            weight_g: 3.69,
            filaments: vec![SliceFilament {
                slot: 1,
                filament_type: "PLA".into(),
                color: "#00AE42".into(),
                used_g: 3.69,
            }],
            has_thumbnail: false,
        }
    }

    fn names(s: &JournalStore, kind: FilterKind, query: &str) -> Vec<String> {
        s.list(&JournalFilter {
            kind,
            query: query.into(),
        })
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect()
    }

    #[test]
    fn progress_is_kept_on_the_open_entry_without_touching_it() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s
            .start(&new_print("local:cube|f", "cube", 1_000), 1_000)
            .unwrap();
        let before = s.get(id).unwrap().unwrap().updated_at;
        s.set_progress(id, 2, None).unwrap();
        let open_now = s.open_entries().unwrap();
        assert_eq!(
            (open_now[0].last_percent, open_now[0].last_layer),
            (Some(2), None),
            "a layer not known yet stays unknown"
        );
        s.set_progress(id, 42, Some(120)).unwrap();
        s.set_progress(id, 43, Some(125)).unwrap();
        let open_now = s.open_entries().unwrap();
        assert_eq!(
            (open_now[0].last_percent, open_now[0].last_layer),
            (Some(43), Some(125))
        );
        assert_eq!(
            s.get(id).unwrap().unwrap().updated_at,
            before,
            "not an edit"
        );
        assert_eq!(
            s.set_progress(id + 99, 1, Some(1)),
            Err("That print isn't in the journal any more.".to_string())
        );
        // A closed entry is no longer open, whatever progress it kept.
        s.end(
            id,
            &PrintEnd {
                outcome: Outcome::Finished,
                ended_at: Some(2_000),
                error_code: None,
                hms: Vec::new(),
            },
            2_000,
        )
        .unwrap();
        assert!(s.open_entries().unwrap().is_empty());
    }

    #[test]
    fn a_rekeyed_entry_keeps_its_id_and_takes_the_new_identity() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s
            .start(
                &new_print("local:|/data/Metadata/plate_1.gcode", "", 1_000),
                1_000,
            )
            .unwrap();
        assert!(s
            .rekey(
                id,
                "task:42",
                "Cube",
                Some("/data/Metadata/plate_2.gcode"),
                Some(2),
                1_100
            )
            .unwrap());
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.job_key, "task:42");
        assert_eq!(e.name, "Cube");
        assert_eq!(
            e.gcode_file.as_deref(),
            Some("/data/Metadata/plate_2.gcode")
        );
        assert_eq!(e.plate, Some(2));
        assert_eq!((e.started_at, e.outcome), (1_000, Outcome::Printing));
        assert_eq!(e.updated_at, 1_100);
        assert_eq!(s.open_entries().unwrap()[0].job_key, "task:42");

        assert!(s.rekey(id, "task:42", "", None, None, 1_200).unwrap());
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.name, "Cube", "an empty name keeps the one known");
        assert_eq!((e.gcode_file, e.plate), (None, None));

        s.end(id, &ended(Outcome::Finished, 2_000), 2_000).unwrap();
        assert!(
            !s.rekey(id, "task:43", "Gear", None, None, 2_100).unwrap(),
            "a closed entry keeps its identity"
        );
        assert_eq!(s.get(id).unwrap().unwrap().job_key, "task:42");
        assert!(!s.rekey(id + 99, "task:44", "x", None, None, 2_100).unwrap());
    }

    #[test]
    fn a_print_is_recorded_from_start_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s
            .start(&new_print("local:cube|f", "cube", 1_000), 1_000)
            .unwrap();
        assert_eq!(
            s.open_entries().unwrap(),
            vec![OpenEntry {
                id,
                job_key: "local:cube|f".into(),
                started_at: 1_000,
                last_percent: None,
                last_layer: None,
            }]
        );
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(
            (e.outcome, e.ended_at, e.start_approx),
            (Outcome::Printing, None, false)
        );
        assert_eq!(e.printer_model.as_deref(), Some("H2D"));
        let failed = PrintEnd {
            outcome: Outcome::Failed,
            ended_at: Some(2_000),
            error_code: Some(0x0300_400C),
            hms: vec!["0300_0100_0001_0007".into()],
        };
        assert!(s.end(id, &failed, 2_000).unwrap());
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.outcome, Outcome::Failed);
        assert_eq!(e.ended_at, Some(2_000));
        assert_eq!(e.error_code, Some(0x0300_400C));
        assert_eq!(e.hms, vec!["0300_0100_0001_0007".to_string()]);
        assert!(s.open_entries().unwrap().is_empty());
        assert!(
            !s.end(id, &ended(Outcome::Finished, 3_000), 3_000).unwrap(),
            "an ended entry is never ended again"
        );
        assert_eq!(s.get(id).unwrap().unwrap().outcome, Outcome::Failed);
        assert_eq!(s.get(999).unwrap(), None);
    }

    #[test]
    fn trays_are_kept_once_in_the_order_seen() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("k", "cube", 1), 1).unwrap();
        assert!(s.add_tray(id, &tray(1, 2, "B3", "PETG", ""), 1).unwrap());
        assert!(s
            .add_tray(id, &tray(0, 1, "A2", "PLA", "PLA Basic"), 2)
            .unwrap());
        assert!(!s.add_tray(id, &tray(1, 2, "B3", "PETG", ""), 3).unwrap());
        let labels: Vec<String> = s
            .get(id)
            .unwrap()
            .unwrap()
            .trays
            .into_iter()
            .map(|t| t.label)
            .collect();
        assert_eq!(labels, ["B3", "A2"]);
    }

    #[test]
    fn verdict_tags_and_notes_update_independently() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("k", "cube", 1), 1).unwrap();
        let e = s
            .update(
                id,
                &EntryUpdate {
                    verdict: Some(VerdictChoice::Usable),
                    ..Default::default()
                },
                5,
            )
            .unwrap()
            .unwrap();
        assert_eq!(e.verdict, Some(Verdict::Usable));
        assert_eq!(e.updated_at, 5);
        let e = s
            .update(
                id,
                &EntryUpdate {
                    tags: Some(vec!["stringing".into()]),
                    notes: Some("Cancelled at layer 40".into()),
                    ..Default::default()
                },
                6,
            )
            .unwrap()
            .unwrap();
        assert_eq!(e.verdict, Some(Verdict::Usable));
        assert_eq!(e.tags, vec!["stringing".to_string()]);
        assert_eq!(e.notes, "Cancelled at layer 40");
        verdict(&s, id, VerdictChoice::Clear);
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.verdict, None);
        assert_eq!(e.tags, vec!["stringing".to_string()]);
        assert_eq!(s.update(999, &EntryUpdate::default(), 8).unwrap(), None);
    }

    #[test]
    fn the_list_is_newest_first_and_filters_and_searches() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let a = s.start(&new_print("a", "Benchy", 100), 100).unwrap();
        s.end(a, &ended(Outcome::Finished, 150), 150).unwrap();
        let b = s.start(&new_print("b", "Bracket", 200), 200).unwrap();
        s.add_tray(b, &tray(1, 2, "B3", "PETG", "Overture"), 200)
            .unwrap();
        s.end(b, &ended(Outcome::Failed, 250), 250).unwrap();
        let c = s.start(&new_print("c", "Gear", 300), 300).unwrap();
        s.end(c, &ended(Outcome::Finished, 350), 350).unwrap();
        verdict(&s, c, VerdictChoice::Failed);
        s.update(
            c,
            &EntryUpdate {
                notes: Some("Lifted at the corner".into()),
                ..Default::default()
            },
            351,
        )
        .unwrap();
        s.start(&new_print("d", "Hook", 400), 400).unwrap();

        assert_eq!(
            names(&s, FilterKind::All, ""),
            ["Hook", "Gear", "Bracket", "Benchy"]
        );
        assert_eq!(
            names(&s, FilterKind::NeedsVerdict, ""),
            ["Bracket", "Benchy"]
        );
        assert_eq!(names(&s, FilterKind::Failed, ""), ["Gear", "Bracket"]);
        assert_eq!(names(&s, FilterKind::All, "petg"), ["Bracket"]);
        assert_eq!(names(&s, FilterKind::All, "OVERTURE"), ["Bracket"]);
        assert_eq!(names(&s, FilterKind::All, "corner"), ["Gear"]);
        assert_eq!(names(&s, FilterKind::All, " bench "), ["Benchy"]);
        assert!(names(&s, FilterKind::All, "50%").is_empty(), "% is literal");
        assert!(names(&s, FilterKind::Failed, "benchy").is_empty());
    }

    #[test]
    fn deleting_an_entry_removes_its_photos_and_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        let s = JournalStore::open(&paths).unwrap();
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        let keep = s.start(&new_print("b", "gear", 2), 2).unwrap();
        s.set_slice(id, &slice(), Some(b"\x89PNG\r\n\x1a\nthumb"), 2)
            .unwrap();
        assert!(s.get(id).unwrap().unwrap().slice.unwrap().has_thumbnail);
        let thumb = s.thumbnail_path(id);
        assert!(thumb.is_file());
        let photo = s.add_photo(id, b"\xFF\xD8\xFFjpeg", 3).unwrap();
        let other = s.add_photo(keep, b"\xFF\xD8\xFFjpeg", 3).unwrap();
        let path = s.photo_path(id, photo.id).unwrap().unwrap();
        assert!(path.is_file());
        let entry_dir = paths.root.join("photos").join(id.to_string());
        assert!(path.starts_with(&entry_dir));

        assert!(s.delete(id).unwrap());
        assert_eq!(s.get(id).unwrap(), None);
        assert!(!path.exists());
        assert!(!entry_dir.exists());
        assert!(!thumb.exists());
        assert!(
            s.photo_path(keep, other.id).unwrap().unwrap().is_file(),
            "another entry's photo stays"
        );
        assert!(!s.delete(id).unwrap());
    }

    #[test]
    fn photos_list_on_their_entry_and_can_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        let other = s.start(&new_print("b", "gear", 1), 1).unwrap();
        let first = s.add_photo(id, b"\xFF\xD8\xFFone", 10).unwrap();
        let second = s.add_photo(id, b"\xFF\xD8\xFFtwo", 11).unwrap();
        assert!(first.file_name.ends_with(".jpg"));
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.photos, vec![first.clone(), second.clone()]);
        assert_eq!(e.updated_at, 11);
        let path = s.photo_path(id, first.id).unwrap().unwrap();
        assert!(s.remove_photo(id, first.id, 12).unwrap());
        assert!(!path.exists());
        assert_eq!(s.get(id).unwrap().unwrap().photos, vec![second.clone()]);
        assert!(!s.remove_photo(id, first.id, 13).unwrap());
        assert_eq!(
            s.photo_path(other, second.id).unwrap(),
            None,
            "not that entry's photo"
        );
        assert_eq!(s.add_photo(999, b"x", 1).err().as_deref(), Some(GONE));
    }

    #[test]
    fn a_newer_schema_is_refused_and_the_current_one_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        drop(JournalStore::open(&paths).unwrap());
        let raw = Connection::open(&paths.db).unwrap();
        let version: i64 = raw
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(
            JournalStore::open(&paths).is_ok(),
            "the current version reopens"
        );
        raw.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert_eq!(
            JournalStore::open(&paths).err().as_deref(),
            Some(NEWER_SCHEMA)
        );
    }

    #[test]
    fn the_month_summary_counts_verdicts_then_known_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let add = |key: &str, start: i64, end: Option<(Outcome, i64)>| {
            let id = s.start(&new_print(key, key, start), start).unwrap();
            if let Some((outcome, at)) = end {
                s.end(id, &ended(outcome, at), at).unwrap();
            }
            id
        };
        let good = add("good", 1_000, Some((Outcome::Finished, 1_600)));
        let usable = add("usable", 2_000, Some((Outcome::Finished, 2_600)));
        let judged_failed = add("judged", 3_000, Some((Outcome::Finished, 3_300)));
        add("failed", 4_000, Some((Outcome::Failed, 4_100)));
        add("unrated", 5_000, Some((Outcome::Finished, 8_600)));
        let lost = add("lost", 6_000, None);
        s.end(lost, &PrintEnd::unknown(), 6_500).unwrap();
        add("printing", 7_000, None);
        add("next month", 20_000, Some((Outcome::Finished, 21_000)));
        verdict(&s, good, VerdictChoice::Good);
        verdict(&s, usable, VerdictChoice::Usable);
        verdict(&s, judged_failed, VerdictChoice::Failed);

        assert_eq!(
            s.month_summary(1_000, 10_000).unwrap(),
            MonthSummary {
                prints: 7,
                good: 1,
                usable: 1,
                finished: 1,
                failed: 2,
                printing_seconds: 600 + 600 + 300 + 100 + 3_600,
            }
        );
    }

    #[test]
    fn month_bounds_follow_the_local_calendar() {
        let pdt = chrono::FixedOffset::west_opt(7 * 3600).unwrap();
        let now = pdt.with_ymd_and_hms(2026, 10, 24, 7, 5, 0).unwrap();
        assert_eq!(month_bounds(&now), (1_790_838_000, 1_793_516_400));
        let december = pdt.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap();
        assert_eq!(month_bounds(&december), (1_796_108_400, 1_798_786_800));
    }

    #[test]
    fn last_is_the_newest_entry_that_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        assert_eq!(s.last().unwrap(), None);
        let a = s.start(&new_print("a", "Benchy", 100), 100).unwrap();
        s.end(a, &ended(Outcome::Finished, 200), 200).unwrap();
        s.start(&new_print("b", "Gear", 300), 300).unwrap();
        assert_eq!(s.last().unwrap().map(|e| e.name), Some("Benchy".into()));
        let c = s.start(&new_print("c", "Hook", 400), 400).unwrap();
        s.end(c, &PrintEnd::unknown(), 500).unwrap();
        assert_eq!(s.last().unwrap().map(|e| e.name), Some("Hook".into()));
    }

    #[test]
    fn analyses_link_once_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        s.link_analysis(id, 41, 2).unwrap();
        s.link_analysis(id, 41, 3).unwrap();
        s.link_analysis(id, 42, 4).unwrap();
        assert_eq!(s.get(id).unwrap().unwrap().analyses, vec![41, 42]);
        assert_eq!(s.link_analysis(999, 1, 5).err().as_deref(), Some(GONE));
    }
    fn count(paths: &JournalPaths, table: &str) -> i64 {
        Connection::open(&paths.db)
            .unwrap()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_slice_for_a_missing_entry_is_refused_and_leaves_no_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        let s = JournalStore::open(&paths).unwrap();
        let png = Some(&b"\x89PNG\r\n\x1a\nthumb"[..]);
        assert_eq!(
            s.set_slice(999, &slice(), png, 1).err().as_deref(),
            Some(GONE)
        );
        assert!(!s.thumbnail_path(999).exists());
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        s.delete(id).unwrap();
        assert_eq!(
            s.set_slice(id, &slice(), png, 2).err().as_deref(),
            Some(GONE)
        );
        assert!(
            !s.thumbnail_path(id).exists(),
            "a deleted entry gets no thumbnail"
        );
        assert!(!paths.root.join("thumbs").join(format!("{id}.png")).exists());
    }

    const THUMB: &[u8] = b"\x89PNG\r\n\x1a\nthumb";

    /// No file is left in `thumbs/` but the entries' own thumbnails.
    fn thumbs_dir(s: &JournalStore) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(s.root.join("thumbs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn clearing_a_slice_removes_the_snapshot_and_the_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        let other = s.start(&new_print("b", "gear", 1), 1).unwrap();
        s.set_slice(id, &slice(), Some(THUMB), 2).unwrap();
        s.set_slice(other, &slice(), Some(THUMB), 2).unwrap();
        assert!(s.clear_slice(id, 3).unwrap());
        let e = s.get(id).unwrap().unwrap();
        assert_eq!((e.slice, e.updated_at), (None, 3));
        assert!(!s.thumbnail_path(id).exists());
        assert!(
            s.thumbnail_path(other).exists(),
            "only the entry's own thumbnail goes"
        );
        assert!(s.get(other).unwrap().unwrap().slice.is_some());
        assert!(!s.clear_slice(id, 4).unwrap(), "nothing left to clear");
        assert_eq!(s.get(id).unwrap().unwrap().updated_at, 3);
        s.delete(id).unwrap();
        assert_eq!(s.clear_slice(id, 5).err().as_deref(), Some(GONE));
    }

    #[test]
    fn a_new_slice_replaces_the_old_snapshot_and_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        s.set_slice(id, &slice(), Some(THUMB), 2).unwrap();
        let mut gear = slice();
        gear.model_name = "gear.stl".into();
        let gear_png = b"\x89PNG\r\n\x1a\ngear";
        s.set_slice(id, &gear, Some(gear_png), 3).unwrap();
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.slice.as_ref().unwrap().model_name, "gear.stl");
        assert!(e.slice.unwrap().has_thumbnail);
        assert_eq!(std::fs::read(s.thumbnail_path(id)).unwrap(), gear_png);
        assert_eq!(
            thumbs_dir(&s),
            vec![format!("{id}.png")],
            "no temporary file"
        );
        // A slice without a thumbnail doesn't keep the old one.
        s.set_slice(id, &slice(), None, 4).unwrap();
        assert!(!s.get(id).unwrap().unwrap().slice.unwrap().has_thumbnail);
        assert!(!s.thumbnail_path(id).exists());
    }

    #[test]
    fn a_failed_slice_update_keeps_the_old_snapshot_and_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        s.set_slice(id, &slice(), Some(THUMB), 2).unwrap();
        s.conn
            .execute_batch(
                "CREATE TEMP TRIGGER refuse_slice BEFORE UPDATE OF slice_json ON prints \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let mut gear = slice();
        gear.model_name = "gear.stl".into();
        assert_eq!(
            s.set_slice(id, &gear, Some(b"\x89PNG\r\n\x1a\ngear"), 3)
                .err()
                .as_deref(),
            Some(SAVE_FAILED)
        );
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.slice.as_ref().unwrap().model_name, "cube.stl");
        assert!(e.slice.unwrap().has_thumbnail);
        assert_eq!(
            std::fs::read(s.thumbnail_path(id)).unwrap(),
            THUMB,
            "the old thumbnail stays with the old snapshot"
        );
        assert_eq!(
            thumbs_dir(&s),
            vec![format!("{id}.png")],
            "no temporary file"
        );
        assert_eq!(s.clear_slice(id, 4).err().as_deref(), Some(SAVE_FAILED));
        assert!(s.thumbnail_path(id).exists());
    }

    #[test]
    fn a_thumbnail_over_the_limit_is_refused_when_saved() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        let mut big = THUMB.to_vec();
        big.resize(MAX_THUMBNAIL_BYTES as usize + 1, 0);
        s.set_slice(id, &slice(), Some(&big), 2).unwrap();
        let e = s.get(id).unwrap().unwrap();
        assert!(!e.slice.unwrap().has_thumbnail, "the estimates are kept");
        assert!(!s.thumbnail_path(id).exists());
        big.truncate(MAX_THUMBNAIL_BYTES as usize);
        s.set_slice(id, &slice(), Some(&big), 3).unwrap();
        assert!(s.get(id).unwrap().unwrap().slice.unwrap().has_thumbnail);
        assert_eq!(
            std::fs::metadata(s.thumbnail_path(id)).unwrap().len(),
            MAX_THUMBNAIL_BYTES
        );
    }

    #[test]
    fn the_search_treats_percent_underscore_and_backslash_literally() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        for (i, name) in [
            "Plate 50% infill",
            "Plate 50 infill",
            "snake_case",
            "snakeXcase",
            "back\\slash",
            "backXslash",
        ]
        .iter()
        .enumerate()
        {
            // No file name: the default one contains an underscore.
            let new = NewPrint {
                gcode_file: None,
                ..new_print(name, name, i as i64)
            };
            s.start(&new, i as i64).unwrap();
        }
        assert_eq!(names(&s, FilterKind::All, "50%"), ["Plate 50% infill"]);
        assert_eq!(names(&s, FilterKind::All, "%"), ["Plate 50% infill"]);
        assert_eq!(names(&s, FilterKind::All, "snake_case"), ["snake_case"]);
        assert_eq!(names(&s, FilterKind::All, "_"), ["snake_case"]);
        assert_eq!(names(&s, FilterKind::All, "k\\s"), ["back\\slash"]);
        assert_eq!(names(&s, FilterKind::All, "\\"), ["back\\slash"]);
    }

    #[test]
    fn foreign_keys_are_on_and_deleting_a_print_cascades() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        let s = JournalStore::open(&paths).unwrap();
        let on: i64 = s
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(on, 1, "foreign keys are enforced on the connection");
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        let keep = s.start(&new_print("b", "gear", 2), 2).unwrap();
        for who in [id, keep] {
            s.add_tray(who, &tray(0, 1, "A2", "PLA", "Basic"), 3)
                .unwrap();
            s.add_photo(who, b"\xFF\xD8\xFFjpeg", 3).unwrap();
            s.link_analysis(who, 7, 3).unwrap();
        }
        for table in ["print_trays", "print_photos", "print_analyses"] {
            assert_eq!(count(&paths, table), 2, "{table} before");
        }
        assert!(s.delete(id).unwrap());
        for table in ["print_trays", "print_photos", "print_analyses"] {
            assert_eq!(
                count(&paths, table),
                1,
                "{table} keeps only the other entry's rows"
            );
        }
        assert_eq!(
            s.add_tray(id, &tray(0, 1, "A2", "PLA", ""), 4),
            Err(GONE.to_string()),
            "no orphan rows"
        );
        assert_eq!(count(&paths, "print_trays"), 1);
    }

    #[test]
    fn printing_is_not_an_end() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        assert!(!s.end(id, &ended(Outcome::Printing, 5), 5).unwrap());
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(
            (e.outcome, e.ended_at, e.updated_at),
            (Outcome::Printing, None, 1)
        );
        assert_eq!(s.open_entries().unwrap().len(), 1);
    }

    #[test]
    fn photo_names_must_be_one_plain_component() {
        for ok in ["0123abcd.jpg", "a b.jpg"] {
            assert!(is_plain_name(ok), "{ok}");
        }
        for bad in [
            "", ".hidden", "..", "a/b.jpg", "a\\b.jpg", "C:x.jpg", "x:y", "a\0b.jpg",
        ] {
            assert!(!is_plain_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn an_update_that_changes_nothing_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        let same = |now| {
            s.update(id, &EntryUpdate::default(), now)
                .unwrap()
                .unwrap()
                .updated_at
        };
        assert_eq!(same(5), 1, "an empty update");
        let set = EntryUpdate {
            verdict: Some(VerdictChoice::Good),
            tags: Some(vec!["warping".into()]),
            notes: Some("n".into()),
        };
        assert_eq!(s.update(id, &set, 6).unwrap().unwrap().updated_at, 6);
        assert_eq!(
            s.update(id, &set, 7).unwrap().unwrap().updated_at,
            6,
            "the same values"
        );
        let clear = EntryUpdate {
            verdict: Some(VerdictChoice::Clear),
            ..Default::default()
        };
        assert_eq!(s.update(id, &clear, 8).unwrap().unwrap().updated_at, 8);
        assert_eq!(
            s.update(id, &clear, 9).unwrap().unwrap().updated_at,
            8,
            "already clear"
        );
    }

    #[test]
    fn two_connections_can_write_in_wal_mode() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        let first = JournalStore::open(&paths).unwrap();
        let mode: String = first
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        first.start(&new_print("a", "one", 1), 1).unwrap();
        let writer_paths = paths.clone();
        let writer = std::thread::spawn(move || {
            let second = JournalStore::open(&writer_paths).unwrap();
            for i in 0..20 {
                second
                    .start(
                        &new_print(&format!("w{i}"), "from the thread", 10 + i),
                        10 + i,
                    )
                    .unwrap();
            }
        });
        for i in 0..20 {
            first
                .start(
                    &new_print(&format!("m{i}"), "from the main thread", 100 + i),
                    100 + i,
                )
                .unwrap();
            first.list(&JournalFilter::default()).unwrap();
        }
        writer.join().unwrap();
        assert_eq!(first.list(&JournalFilter::default()).unwrap().len(), 41);
    }

    #[test]
    fn a_version_1_journal_gains_a_purpose_column_and_keeps_its_prints() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        {
            let mut raw = Connection::open(&paths.db).unwrap();
            migrate_to_v1(&mut raw).unwrap();
            raw.execute(
                "INSERT INTO prints (job_key, name, started_at, updated_at) VALUES ('k', 'Old', 10, 10)",
                [],
            )
            .unwrap();
        }
        let s = JournalStore::open(&paths).unwrap();
        let version: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let old = s.list(&JournalFilter::default()).unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].purpose, None);
        drop(s);
        assert!(
            JournalStore::open(&paths).is_ok(),
            "the new version reopens"
        );
    }

    #[test]
    fn a_purpose_is_set_and_cleared_apart_from_the_tags() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("p", "Tower", 1_000), 1_000).unwrap();
        let purpose = PrintPurpose {
            calibration_result_id: 11,
            test: crate::calibration::tests::TestKind::Temperature,
        };
        assert!(s.set_purpose(id, Some(&purpose), 1_100).unwrap());
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.purpose, Some(purpose.clone()));
        assert!(e.tags.is_empty(), "the purpose is not a defect tag");
        assert_eq!(e.updated_at, 1_100);
        assert_eq!(
            serde_json::to_value(&e.purpose).unwrap(),
            serde_json::json!({"calibration_result_id":11,"test":"temperature"})
        );
        assert!(s.set_purpose(id, None, 1_200).unwrap());
        assert_eq!(s.get(id).unwrap().unwrap().purpose, None);
        assert!(!s.set_purpose(999, Some(&purpose), 1_200).unwrap());
    }

    #[test]
    fn link_candidates_suggest_the_newest_print_ended_since_the_step_opened() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let add = |key: &str, start: i64, end: Option<(Outcome, i64)>| {
            let id = s.start(&new_print(key, key, start), start).unwrap();
            if let Some((outcome, at)) = end {
                s.end(id, &ended(outcome, at), at).unwrap();
            }
            id
        };
        add("g", 100, Some((Outcome::Finished, 200)));
        let f = add("f", 500, Some((Outcome::Finished, 900)));
        let a = add("a", 1_000, Some((Outcome::Finished, 1_600)));
        let b = add("b", 2_000, Some((Outcome::Failed, 2_600)));
        let c = add("c", 3_000, Some((Outcome::Finished, 3_300)));
        add("d", 4_000, None);
        let e = add("e", 5_000, Some((Outcome::Finished, 5_600)));
        let ids = |l: &LinkCandidates| l.entries.iter().map(|x| x.id).collect::<Vec<_>>();

        let since = s.link_candidates(2_500).unwrap();
        assert_eq!(since.suggested, Some(e));
        assert_eq!(
            ids(&since),
            vec![e, c, b, a, f],
            "the suggestion, then four before it"
        );

        let none = s.link_candidates(9_000).unwrap();
        assert_eq!(none.suggested, None);
        assert_eq!(
            ids(&none),
            vec![e, c, b, a, f],
            "the five newest ended prints"
        );
    }

    #[test]
    fn the_version_2_migration_keeps_a_users_whole_history_and_is_safe_to_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        {
            let mut raw = Connection::open(&paths.db).unwrap();
            migrate_to_v1(&mut raw).unwrap();
            raw.execute(
                "INSERT INTO prints (job_key, name, started_at, ended_at, outcome, verdict, \
                 tags_json, notes, updated_at) \
                 VALUES ('a', 'Benchy', 10, 90, 'finished', 'great', '[\"stringing\"]', 'ok', 90)",
                [],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO prints (job_key, name, started_at, updated_at) VALUES ('b', 'Open', 100, 100)",
                [],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO print_trays (print_id, ams_id, tray_id, label, tray_type, color, brand, \
                 seen_order) VALUES (1, 0, 0, 'A1', 'PLA', 'FFFFFFFF', 'Bambu', 0)",
                [],
            )
            .unwrap();
        }
        let before = {
            let s = JournalStore::open(&JournalPaths::in_dir(dir.path())).unwrap();
            s.list(&JournalFilter::default()).unwrap()
        };
        assert_eq!(before.len(), 2);
        let benchy = before.iter().find(|e| e.name == "Benchy").unwrap();
        assert_eq!(benchy.tags, vec!["stringing".to_string()]);
        assert_eq!(benchy.notes, "ok");
        assert_eq!(benchy.trays.len(), 1);
        assert!(before.iter().all(|e| e.purpose.is_none()));
        // A second connection that read version 1 before the first migrated
        // finds version 2 once it holds the lock, and changes nothing.
        let mut raw = Connection::open(&paths.db).unwrap();
        migrate_to_v2(&mut raw).unwrap();
        migrate_to_v2(&mut raw).unwrap();
        drop(raw);
        let s = JournalStore::open(&paths).unwrap();
        assert_eq!(s.list(&JournalFilter::default()).unwrap(), before);
    }

    /// A journal as the build before the fix could leave it: the column is
    /// there, but a lost race reset the version to 1.
    #[test]
    fn a_version_1_journal_that_already_has_the_column_opens_at_the_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        {
            let mut raw = Connection::open(&paths.db).unwrap();
            migrate_to_v1(&mut raw).unwrap();
            raw.execute_batch("ALTER TABLE prints ADD COLUMN purpose_json TEXT;")
                .unwrap();
            raw.execute(
                "INSERT INTO prints (job_key, name, started_at, updated_at) VALUES ('k', 'Old', 10, 10)",
                [],
            )
            .unwrap();
        }
        let s = JournalStore::open(&paths).unwrap();
        let version: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(s.list(&JournalFilter::default()).unwrap().len(), 1);
        assert!(s.set_purpose(1, None, 11).unwrap());
    }

    #[test]
    fn a_connection_that_lost_the_race_to_create_the_journal_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        // Both connections read version 0. The first creates version 2.
        let mut a = Connection::open(&paths.db).unwrap();
        let mut b = Connection::open(&paths.db).unwrap();
        migrate_to_v1(&mut a).unwrap();
        migrate_to_v2(&mut a).unwrap();
        // The second then runs the same steps.
        migrate_to_v1(&mut b).unwrap();
        let after_v1: i64 = b
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after_v1, 2, "creating version 1 again does not lower it");
        migrate_to_v2(&mut b).unwrap();
        let version: i64 = b
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 2, "the version is not lowered");
        drop((a, b));
        let s = JournalStore::open(&paths).unwrap();
        assert!(s.list(&JournalFilter::default()).unwrap().is_empty());
        assert!(!s.set_purpose(1, None, 1).unwrap());
    }

    /// Adds a print that ended; `None` leaves `ended_at` empty, as an
    /// unknown outcome does.
    fn add_ended(
        s: &JournalStore,
        key: &str,
        start: i64,
        outcome: Outcome,
        end: Option<i64>,
    ) -> i64 {
        let id = s.start(&new_print(key, key, start), start).unwrap();
        let end = PrintEnd {
            outcome,
            ended_at: end,
            error_code: None,
            hms: Vec::new(),
        };
        s.end(id, &end, end.ended_at.unwrap_or(start)).unwrap();
        id
    }

    #[test]
    fn a_print_that_ended_exactly_when_the_step_opened_is_suggested() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        add_ended(&s, "before", 100, Outcome::Finished, Some(999));
        let on = add_ended(&s, "on", 200, Outcome::Finished, Some(1_000));
        let got = s.link_candidates(1_000).unwrap();
        assert_eq!(got.suggested, Some(on), "ended_at >= since, not >");
    }

    #[test]
    fn a_print_started_before_the_step_but_ended_after_it_is_suggested() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        add_ended(&s, "old", 100, Outcome::Finished, Some(200));
        let long = add_ended(&s, "long", 500, Outcome::Finished, Some(1_500));
        let got = s.link_candidates(1_000).unwrap();
        assert_eq!(got.suggested, Some(long), "the end counts, not the start");
    }

    #[test]
    fn a_print_with_no_end_time_counts_from_when_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let early = add_ended(&s, "early", 900, Outcome::Unknown, None);
        assert_eq!(s.link_candidates(1_000).unwrap().suggested, None);
        let late = add_ended(&s, "late", 1_100, Outcome::Unknown, None);
        let got = s.link_candidates(1_000).unwrap();
        assert_eq!(got.suggested, Some(late));
        assert_eq!(
            got.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![late, early]
        );
    }

    #[test]
    fn prints_that_started_together_are_all_listed_newest_id_first() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let old = add_ended(&s, "old", 1_000, Outcome::Finished, Some(1_100));
        let one = add_ended(&s, "one", 2_000, Outcome::Finished, Some(2_100));
        let two = add_ended(&s, "two", 2_000, Outcome::Finished, Some(2_200));
        let got = s.link_candidates(1_500).unwrap();
        assert_eq!(got.suggested, Some(two));
        assert_eq!(
            got.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![two, one, old],
            "the equal start is not dropped from the tail"
        );
    }

    #[test]
    fn a_purpose_is_cleared_only_while_it_still_points_at_that_result() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("p", "Tower", 1_000), 1_000).unwrap();
        let other = s.start(&new_print("q", "Other", 1_000), 1_000).unwrap();
        let purpose = |n| PrintPurpose {
            calibration_result_id: n,
            test: crate::calibration::tests::TestKind::Temperature,
        };
        // No purpose yet, or one for another result: nothing changes.
        assert!(!s.clear_purpose_if(id, 11, 1_100).unwrap());
        s.set_purpose(id, Some(&purpose(12)), 1_200).unwrap();
        assert!(!s.clear_purpose_if(id, 11, 1_300).unwrap());
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.purpose, Some(purpose(12)));
        assert_eq!(e.updated_at, 1_200, "a refused clear does not touch it");
        // The right result clears it, and only on that entry.
        s.set_purpose(other, Some(&purpose(12)), 1_200).unwrap();
        assert!(s.clear_purpose_if(id, 12, 1_400).unwrap());
        let e = s.get(id).unwrap().unwrap();
        assert_eq!((e.purpose, e.updated_at), (None, 1_400));
        assert_eq!(s.get(other).unwrap().unwrap().purpose, Some(purpose(12)));
        assert!(!s.clear_purpose_if(999, 12, 1_400).unwrap());
    }

    #[test]
    fn a_purpose_moves_to_another_print_in_one_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let a = s.start(&new_print("a", "Tower", 1_000), 1_000).unwrap();
        let b = s.start(&new_print("b", "Tower 2", 1_100), 1_100).unwrap();
        let purpose = |n| PrintPurpose {
            calibration_result_id: n,
            test: crate::calibration::tests::TestKind::Temperature,
        };
        let linked = |displaced| Linked::Linked { displaced };
        assert_eq!(
            s.link_purpose(a, &purpose(11), None, 1_200).unwrap(),
            linked(None)
        );
        assert_eq!(
            s.link_purpose(b, &purpose(11), Some(a), 1_300).unwrap(),
            linked(None)
        );
        assert_eq!(s.get(a).unwrap().unwrap().purpose, None, "moved");
        assert_eq!(s.get(b).unwrap().unwrap().purpose, Some(purpose(11)));
        // A print that is gone takes nothing: the old link stays where it was.
        assert_eq!(
            s.link_purpose(999, &purpose(11), Some(b), 1_400).unwrap(),
            Linked::Gone
        );
        let e = s.get(b).unwrap().unwrap();
        assert_eq!((e.purpose, e.updated_at), (Some(purpose(11)), 1_300));
        // An old print whose purpose can't be read keeps it; the new link stands.
        s.conn
            .execute(
                "UPDATE prints SET purpose_json = '{not json' WHERE id = ?1",
                [b],
            )
            .unwrap();
        assert_eq!(
            s.link_purpose(a, &purpose(11), Some(b), 1_500).unwrap(),
            linked(None)
        );
        assert_eq!(s.get(a).unwrap().unwrap().purpose, Some(purpose(11)));
        let kept: Option<String> = s
            .conn
            .query_row("SELECT purpose_json FROM prints WHERE id = ?1", [b], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kept.as_deref(), Some("{not json"));
        // Relinking the same print clears nothing and displaces nothing.
        assert_eq!(
            s.link_purpose(a, &purpose(11), Some(a), 1_600).unwrap(),
            linked(None)
        );
        assert_eq!(s.get(a).unwrap().unwrap().purpose, Some(purpose(11)));
        // A print that named another result now names this one, and says so.
        assert_eq!(
            s.link_purpose(a, &purpose(12), None, 1_700).unwrap(),
            linked(Some(11))
        );
        assert_eq!(s.get(a).unwrap().unwrap().purpose, Some(purpose(12)));
        // A corrupt purpose on the target itself names no one.
        assert_eq!(
            s.link_purpose(b, &purpose(12), Some(a), 1_800).unwrap(),
            linked(None)
        );
        assert_eq!(s.get(b).unwrap().unwrap().purpose, Some(purpose(12)));
    }

    #[test]
    fn snapshots_are_claimed_once_per_moment() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        assert!(s.claim_snapshot(id, "half").unwrap());
        assert!(!s.claim_snapshot(id, "half").unwrap(), "taken once");
        assert!(s.claim_snapshot(id, "finished").unwrap());
        assert_eq!(
            s.get(id).unwrap().unwrap().updated_at,
            1,
            "a claim is not an edit"
        );
    }

    #[test]
    fn a_calibration_print_is_photographed_like_any_other() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("p", "Tower", 1), 1).unwrap();
        let purpose = PrintPurpose {
            calibration_result_id: 11,
            test: crate::calibration::tests::TestKind::Temperature,
        };
        assert!(s.set_purpose(id, Some(&purpose), 2).unwrap());
        assert!(s.claim_snapshot(id, "finished").unwrap());
    }

    #[test]
    fn a_snapshot_keeps_its_label_and_a_miss_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        let shot = s.add_snapshot(id, b"\xFF\xD8\xFFhalf", "50 %", 10).unwrap();
        assert_eq!(shot.label.as_deref(), Some("50 %"));
        s.note_snapshot_miss(id, "This printer has no camera.", 11)
            .unwrap();
        let plain = s.add_photo(id, b"\xFF\xD8\xFFmine", 12).unwrap();
        let e = s.get(id).unwrap().unwrap();
        assert_eq!(e.photos, vec![shot, plain]);
        assert_eq!(e.photos[0].label.as_deref(), Some("50 %"));
        assert_eq!(e.photos[1].label, None, "a photo the user added");
        assert_eq!(
            e.snapshot_note.as_deref(),
            Some("This printer has no camera.")
        );
        assert_eq!(e.updated_at, 12);
        assert_eq!(
            s.note_snapshot_miss(999, "x", 1).err().as_deref(),
            Some(GONE)
        );
        assert_eq!(
            s.add_snapshot(999, b"x", "50 %", 1).err().as_deref(),
            Some(GONE)
        );
    }

    #[test]
    fn a_snapshot_of_a_deleted_entry_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(&dir);
        let id = s.start(&new_print("a", "cube", 1), 1).unwrap();
        assert!(s.delete(id).unwrap());
        assert_eq!(s.claim_snapshot(id, "half").err().as_deref(), Some(GONE));
    }

    fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
        conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1)"),
            [column],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn a_v2_journal_moves_to_v3_with_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        {
            let mut raw = Connection::open(&paths.db).unwrap();
            migrate_to_v1(&mut raw).unwrap();
            migrate_to_v2(&mut raw).unwrap();
            raw.execute(
                "INSERT INTO prints (job_key, name, started_at, updated_at) VALUES ('k', 'Old', 10, 10)",
                [],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO print_photos (print_id, file_name, added_at) VALUES (1, 'a.jpg', 20)",
                [],
            )
            .unwrap();
            assert!(!has_column(&raw, "print_photos", "label"));
            assert!(!has_column(&raw, "prints", "snapshots_json"));
        }
        let s = JournalStore::open(&paths).unwrap();
        let version: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 3);
        assert!(has_column(&s.conn, "print_photos", "label"));
        assert!(has_column(&s.conn, "prints", "snapshots_json"));
        let old = s.get(1).unwrap().unwrap();
        assert_eq!(old.name, "Old");
        assert_eq!(old.snapshot_note, None);
        assert_eq!(
            old.photos,
            vec![Photo {
                id: 1,
                file_name: "a.jpg".into(),
                added_at: 20,
                label: None,
            }]
        );
        assert!(s.claim_snapshot(1, "finished").unwrap());
        drop(s);
        let again = JournalStore::open(&paths).unwrap();
        let version: i64 = again
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 3, "version 3 reopens as it is");
        assert!(!again.claim_snapshot(1, "finished").unwrap());
        // A second connection that read version 2 changes nothing.
        let mut raw = Connection::open(&paths.db).unwrap();
        migrate_to_v3(&mut raw).unwrap();
        assert_eq!(again.get(1).unwrap().unwrap(), old);
    }

    /// A journal whose version 3 columns are there while the version still
    /// reads 2 (a lost race) opens at version 3 without altering again.
    #[test]
    fn a_version_2_journal_that_already_has_the_columns_opens_at_the_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let paths = JournalPaths::in_dir(dir.path());
        {
            let mut raw = Connection::open(&paths.db).unwrap();
            migrate_to_v1(&mut raw).unwrap();
            migrate_to_v2(&mut raw).unwrap();
            raw.execute_batch(
                "ALTER TABLE print_photos ADD COLUMN label TEXT; \
                 ALTER TABLE prints ADD COLUMN snapshots_json TEXT;",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO prints (job_key, name, started_at, updated_at) VALUES ('k', 'Old', 10, 10)",
                [],
            )
            .unwrap();
        }
        let s = JournalStore::open(&paths).unwrap();
        let version: i64 = s
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(s.list(&JournalFilter::default()).unwrap().len(), 1);
        assert!(s.claim_snapshot(1, "half").unwrap());
    }
}
