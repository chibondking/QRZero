//! Backups of the log database and restoring from them.
//!
//! Backups are made with `VACUUM INTO`, which gives a consistent, compact copy
//! even while QRZero is writing to the log. They go in the `backups` folder of
//! the data folder, or a folder the user chose ([`set_backup_dir`]), named by
//! local date and time: `qrzero-2026-10-08-153012-auto.db`.
//!
//! The chosen folder is kept in `backup-folder.txt` in the data folder rather
//! than in the log's settings: a restore needs it before the log is opened,
//! and restoring an older log shouldn't move where backups go.
//!
//! A restore is staged rather than done in place, because much of what QRZero
//! keeps in memory is built from the log: the file is checked and copied to
//! `restore-pending.db`, and the next start ([`apply_pending`]) first backs up
//! the current log, then swaps the staged file in before the log is opened.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::store::SCHEMA_VERSION;

/// The log database file in the data folder.
pub const DB_FILE: &str = "qrzero.db";
/// The default backups folder inside the data folder.
pub const BACKUP_DIR: &str = "backups";
/// Holds the path of a backups folder the user chose, if any.
const FOLDER_FILE: &str = "backup-folder.txt";
const PENDING_DB: &str = "restore-pending.db";
const PENDING_INFO: &str = "restore-pending.json";
const STAGING_WAL: &str = "restore-wal-save.tmp";
const STAGING: &str = "restore-staging.tmp";
const NAME_TIME: &str = "%Y-%m-%d-%H%M%S";
/// Tables every QRZero log has had since the first schema.
const REQUIRED_TABLES: &[&str] = &["logs", "station_callsigns", "locations", "qsos", "settings"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Made when QRZero starts, at most once a day.
    Auto,
    /// Made from Settings (or any other .db file put in the folder).
    Manual,
    /// The log as it was just before a restore replaced it.
    BeforeRestore,
    /// The log as it was just before an ADIF import.
    BeforeImport,
}

impl Kind {
    fn suffix(self) -> &'static str {
        match self {
            Kind::Auto => "auto",
            Kind::Manual => "manual",
            Kind::BeforeRestore => "before-restore",
            Kind::BeforeImport => "before-import",
        }
    }

    fn of(name: &str) -> Kind {
        let stem = name.strip_suffix(".db").unwrap_or(name);
        if stem.ends_with("-auto") {
            Kind::Auto
        } else if stem.ends_with("-before-restore") {
            Kind::BeforeRestore
        } else if stem.ends_with("-before-import") {
            Kind::BeforeImport
        } else {
            Kind::Manual
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Backup {
    /// File name inside the backups folder.
    pub name: String,
    pub size: u64,
    /// When it was made (unix seconds).
    pub created: i64,
    pub kind: Kind,
}

/// What a database file holds, from [`inspect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbSummary {
    pub schema: i32,
    pub logs: i64,
    pub qsos: i64,
}

/// A restore waiting for the next start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    /// The backup's name, or the uploaded file's name.
    pub source: String,
    /// When it was staged (unix seconds).
    pub staged_at: i64,
    pub summary: DbSummary,
}

pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DB_FILE)
}

/// The default backups folder, used unless the user chose another.
pub fn default_backup_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(BACKUP_DIR)
}

/// The backups folder: the one the user chose, or the default.
pub fn backup_dir(data_dir: &Path) -> PathBuf {
    custom_backup_dir(data_dir).unwrap_or_else(|| default_backup_dir(data_dir))
}

/// The folder the user chose, if they chose one.
pub fn custom_backup_dir(data_dir: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(data_dir.join(FOLDER_FILE)).ok()?;
    let path = text.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Sets where backups go: `folder`, or the default when it is `None`.
/// The folder must be an absolute path QRZero can write to, and not the data
/// folder itself (the live log would then show up as a backup). With
/// `move_existing`, the backups in the old folder are moved to the new one;
/// a file whose name is already taken there is left where it was. Returns the
/// number of backups moved.
pub fn set_backup_dir(data_dir: &Path, folder: Option<&Path>, move_existing: bool) -> Result<usize> {
    let old = backup_dir(data_dir);
    let new = match folder {
        Some(f) => {
            if !f.is_absolute() {
                return Err(Error::Invalid("give the backups folder as a full path, such as D:\\QRZero backups".into()));
            }
            fs::create_dir_all(f).map_err(|e| Error::Invalid(format!("can't use {}: {e}", f.display())))?;
            if same_dir(f, data_dir) {
                return Err(Error::Invalid("the backups folder can't be the folder the log itself is in".into()));
            }
            let probe = f.join(".qrzero-write-test.tmp");
            fs::write(&probe, b"").map_err(|e| Error::Invalid(format!("can't write to {}: {e}", f.display())))?;
            let _ = fs::remove_file(&probe);
            f.to_path_buf()
        }
        None => default_backup_dir(data_dir),
    };
    let moved = if move_existing && !same_dir(&old, &new) { move_backups(&old, &new)? } else { 0 };
    match folder {
        Some(_) if !same_dir(&new, &default_backup_dir(data_dir)) => {
            fs::write(data_dir.join(FOLDER_FILE), new.to_string_lossy().as_bytes())?
        }
        _ => remove_file_if_exists(&data_dir.join(FOLDER_FILE))?,
    }
    Ok(moved)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Moves backup files (and any -wal beside them) from `from` to `to`.
fn move_backups(from: &Path, to: &Path) -> Result<usize> {
    let entries = match fs::read_dir(from) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    fs::create_dir_all(to)?;
    let mut moved = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|t| t.is_file()) || !valid_name(&name) || to.join(&name).exists() {
            continue;
        }
        move_file(&from.join(&name), &to.join(&name))?;
        let wal = from.join(format!("{name}-wal"));
        if wal.is_file() {
            move_file(&wal, &to.join(format!("{name}-wal")))?;
        }
        moved += 1;
    }
    Ok(moved)
}

/// Renames, or copies then deletes when the folders are on different drives.
fn move_file(from: &Path, to: &Path) -> Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if let Err(e) = fs::copy(from, to) {
        let _ = fs::remove_file(to);
        return Err(e.into());
    }
    fs::remove_file(from)?;
    Ok(())
}

/// Copies the live log into the backups folder. Safe while QRZero is running:
/// it uses its own connection, so the log stays usable meanwhile.
pub fn create(data_dir: &Path, kind: Kind) -> Result<Backup> {
    create_at(data_dir, kind, Local::now().naive_local())
}

fn create_at(data_dir: &Path, kind: Kind, at: NaiveDateTime) -> Result<Backup> {
    let dir = backup_dir(data_dir);
    fs::create_dir_all(&dir)?;
    let name = free_name(&dir, kind, at);
    // Write under a temporary name so a half-written file is never listed.
    let tmp = dir.join(format!(".{name}.tmp"));
    let _ = fs::remove_file(&tmp);
    let result = (|| -> Result<()> {
        let src = Connection::open_with_flags(db_path(data_dir), OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        src.busy_timeout(std::time::Duration::from_secs(10))?;
        src.execute("VACUUM INTO ?1", [tmp.to_string_lossy()])?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, dir.join(&name))?;
    let size = fs::metadata(dir.join(&name))?.len();
    Ok(Backup { created: local_ts(at), name, size, kind })
}

/// A backup file name not yet used in `dir`.
fn free_name(dir: &Path, kind: Kind, at: NaiveDateTime) -> String {
    let stamp = at.format(NAME_TIME);
    let mut name = format!("qrzero-{stamp}-{}.db", kind.suffix());
    let mut n = 2;
    while dir.join(&name).exists() {
        name = format!("qrzero-{stamp}-{n}-{}.db", kind.suffix());
        n += 1;
    }
    name
}

/// Keeps the log as plain files (the database and its -wal) as a "before
/// restore" backup, for when SQLite can't read it to make a proper backup
/// because it is damaged. Returns the backup's name.
///
/// `saved_wal` is a copy of the -wal taken before the failed backup attempt:
/// SQLite may delete the original when it closes a connection to a file it
/// couldn't read.
fn copy_raw(data_dir: &Path, saved_wal: Option<&Path>) -> Result<String> {
    let dir = backup_dir(data_dir);
    fs::create_dir_all(&dir)?;
    let name = free_name(&dir, Kind::BeforeRestore, Local::now().naive_local());
    let target = dir.join(&name);
    let result = (|| -> Result<()> {
        fs::copy(db_path(data_dir), &target)?;
        let live = data_dir.join(format!("{DB_FILE}-wal"));
        match saved_wal {
            Some(wal) => {
                fs::copy(wal, dir.join(format!("{name}-wal")))?;
            }
            None if live.is_file() => {
                fs::copy(&live, dir.join(format!("{name}-wal")))?;
            }
            None => {}
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = remove_db_files(&target);
        return Err(e);
    }
    Ok(name)
}

fn local_ts(at: NaiveDateTime) -> i64 {
    Local.from_local_datetime(&at).earliest().map_or_else(|| at.and_utc().timestamp(), |t| t.timestamp())
}

/// The time in a backup's name, if it has one.
fn name_time(name: &str) -> Option<NaiveDateTime> {
    let stamp = name.strip_prefix("qrzero-")?.get(..17)?;
    NaiveDateTime::parse_from_str(stamp, NAME_TIME).ok()
}

/// Backups in the folder, newest first.
pub fn list(data_dir: &Path) -> Result<Vec<Backup>> {
    let dir = backup_dir(data_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // A backup being written is renamed into place; if it vanishes between listing and stat, skip it.
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if !meta.is_file() || !valid_name(&name) {
            continue;
        }
        let created = name_time(&name).map(local_ts).unwrap_or_else(|| {
            meta.modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64)
        });
        out.push(Backup { kind: Kind::of(&name), name, size: meta.len(), created });
    }
    out.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.name.cmp(&a.name)));
    Ok(out)
}

/// A plain .db file name: nothing that could reach outside the folder.
fn valid_name(name: &str) -> bool {
    name.len() <= 200
        && name.to_ascii_lowercase().ends_with(".db")
        && !name.starts_with('.')
        && !name.chars().any(|c| matches!(c, '/' | '\\' | ':' | '\0'))
}

/// The path of a listed backup.
pub fn file_path(data_dir: &Path, name: &str) -> Result<PathBuf> {
    if !valid_name(name) {
        return Err(Error::Invalid("not a backup file name".into()));
    }
    let path = backup_dir(data_dir).join(name);
    if !path.is_file() {
        return Err(Error::NotFound(format!("backup {name}")));
    }
    Ok(path)
}

pub fn delete(data_dir: &Path, name: &str) -> Result<()> {
    let path = file_path(data_dir, name)?;
    fs::remove_file(&path)?;
    // A raw copy of a damaged log keeps its -wal file beside it.
    let mut wal = path.into_os_string();
    wal.push("-wal");
    remove_file_if_exists(Path::new(&wal))
}

/// True when no automatic backup has been made on `today` (local date).
pub fn auto_due(data_dir: &Path, today: NaiveDate) -> Result<bool> {
    Ok(!list(data_dir)?
        .iter()
        .filter(|b| b.kind == Kind::Auto)
        .any(|b| name_time(&b.name).is_some_and(|t| t.date() == today)))
}

/// Deletes all but the newest `keep` automatic backups, and all but the
/// newest `keep` "before import" ones. Manual ones are kept.
pub fn prune(data_dir: &Path, keep: usize) -> Result<usize> {
    let all = list(data_dir)?;
    let mut removed = 0;
    for kind in [Kind::Auto, Kind::BeforeImport] {
        for b in all.iter().filter(|b| b.kind == kind).skip(keep) {
            fs::remove_file(backup_dir(data_dir).join(&b.name))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Checks that a file is a QRZero log this build can open, without changing it.
pub fn inspect(path: &Path) -> Result<DbSummary> {
    let bad = |e: rusqlite::Error| Error::Invalid(format!("this isn't a QRZero log ({e})"));
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(bad)?;
    let schema: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(bad)?;
    for table in REQUIRED_TABLES {
        let found: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [table], |r| r.get(0))
            .map_err(bad)?;
        if !found || schema < 1 {
            return Err(Error::Invalid("this isn't a QRZero log".into()));
        }
    }
    if schema > SCHEMA_VERSION {
        return Err(Error::Invalid(format!(
            "this log was made by a newer QRZero (schema {schema}, this one knows {SCHEMA_VERSION}); update QRZero first"
        )));
    }
    let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0)).map_err(bad)?;
    if check != "ok" {
        return Err(Error::Invalid(format!("this log file is damaged: {check}")));
    }
    let logs = conn.query_row("SELECT COUNT(*) FROM logs", [], |r| r.get(0)).map_err(bad)?;
    let qsos = conn.query_row("SELECT COUNT(*) FROM qsos", [], |r| r.get(0)).map_err(bad)?;
    Ok(DbSummary { schema, logs, qsos })
}

/// Stages a listed backup to be restored on the next start.
pub fn stage_backup(data_dir: &Path, name: &str) -> Result<Pending> {
    let src = file_path(data_dir, name)?;
    stage(data_dir, name, |tmp| {
        fs::copy(&src, tmp)?;
        Ok(())
    })
}

/// Stages an uploaded database file to be restored on the next start.
pub fn stage_file(data_dir: &Path, source: &str, bytes: &[u8]) -> Result<Pending> {
    stage(data_dir, source, |tmp| Ok(fs::write(tmp, bytes)?))
}

fn stage(data_dir: &Path, source: &str, fill: impl FnOnce(&Path) -> Result<()>) -> Result<Pending> {
    let tmp = data_dir.join(STAGING);
    remove_db_files(&tmp)?;
    let checked = fill(&tmp).and_then(|()| {
        // The copy may be in WAL mode (a log copied straight out of a data
        // folder). Switch it to a single self-contained file before the
        // read-only check, which would otherwise leave -wal/-shm files behind.
        let conn = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get::<_, String>(0))
            .map_err(|e| Error::Invalid(format!("this isn't a QRZero log ({e})")))?;
        drop(conn);
        inspect(&tmp)
    });
    let summary = match checked {
        Ok(s) => s,
        Err(e) => {
            let _ = remove_db_files(&tmp);
            return Err(e);
        }
    };
    let pending = Pending { source: source.to_string(), staged_at: chrono::Utc::now().timestamp(), summary };
    fs::rename(&tmp, data_dir.join(PENDING_DB))?;
    fs::write(data_dir.join(PENDING_INFO), serde_json::to_vec(&pending)?)?;
    Ok(pending)
}

/// The restore waiting for the next start, if any.
pub fn pending(data_dir: &Path) -> Option<Pending> {
    if !data_dir.join(PENDING_DB).is_file() {
        return None;
    }
    let info = fs::read(data_dir.join(PENDING_INFO)).ok().and_then(|b| serde_json::from_slice(&b).ok());
    Some(info.unwrap_or(Pending {
        source: "a backup".into(),
        staged_at: 0,
        summary: DbSummary { schema: 0, logs: 0, qsos: 0 },
    }))
}

/// Drops a staged restore.
pub fn cancel(data_dir: &Path) -> Result<()> {
    remove_db_files(&data_dir.join(PENDING_DB))?;
    remove_file_if_exists(&data_dir.join(PENDING_INFO))
}

/// Swaps a staged restore in. Call on startup before the log is opened.
///
/// The current log is first saved as a "before restore" backup. If SQLite
/// can't make one because the log is damaged (the usual reason to restore),
/// the log's files are copied as they are instead. If even that fails,
/// nothing is changed and the restore stays pending. The old log's -wal and
/// -shm files are removed so they can't be replayed into the restored file.
/// Returns what was restored.
pub fn apply_pending(data_dir: &Path) -> Result<Option<Pending>> {
    Ok(apply_pending_noted(data_dir)?.map(|(p, _)| p))
}

/// Like [`apply_pending`], and also returns the name of the raw copy of the
/// old log when it was too damaged for a normal backup.
pub fn apply_pending_noted(data_dir: &Path) -> Result<Option<(Pending, Option<String>)>> {
    let Some(pending) = pending(data_dir) else {
        return Ok(None);
    };
    let staged = data_dir.join(PENDING_DB);
    if let Err(e) = inspect(&staged) {
        cancel(data_dir)?;
        return Err(e);
    }
    let db = db_path(data_dir);
    let mut damaged_copy = None;
    if db.exists() {
        let live_wal = data_dir.join(format!("{DB_FILE}-wal"));
        let saved = data_dir.join(STAGING_WAL);
        let have_saved = live_wal.is_file() && fs::copy(&live_wal, &saved).is_ok();
        let made = create(data_dir, Kind::BeforeRestore);
        if let Err(e) = made {
            let raw = copy_raw(data_dir, have_saved.then_some(saved.as_path()));
            let _ = fs::remove_file(&saved);
            damaged_copy = Some(raw.map_err(|raw| {
                Error::Invalid(format!("the current log couldn't be backed up ({e}) or copied ({raw}), so nothing was changed"))
            })?);
        } else {
            let _ = fs::remove_file(&saved);
        }
    }
    remove_db_files(&db)?;
    fs::rename(&staged, &db)?;
    remove_file_if_exists(&data_dir.join(PENDING_INFO))?;
    Ok(Some((pending, damaged_copy)))
}

/// Puts back the newest "before restore" backup, for when a restored log
/// won't open. Returns its name.
pub fn roll_back(data_dir: &Path) -> Result<String> {
    let before = list(data_dir)?
        .into_iter()
        .find(|b| b.kind == Kind::BeforeRestore)
        .ok_or_else(|| Error::NotFound("a backup from before the restore".into()))?;
    let db = db_path(data_dir);
    // Copy aside first so a failure partway leaves the current log in place, not half a file.
    let tmp = data_dir.join(STAGING);
    remove_db_files(&tmp)?;
    if let Err(e) = fs::copy(backup_dir(data_dir).join(&before.name), &tmp) {
        let _ = remove_db_files(&tmp);
        return Err(e.into());
    }
    // A raw copy of a damaged log has its -wal file beside it.
    let wal = backup_dir(data_dir).join(format!("{}-wal", before.name));
    if wal.is_file() {
        let mut tmp_wal = tmp.clone().into_os_string();
        tmp_wal.push("-wal");
        if let Err(e) = fs::copy(&wal, &tmp_wal) {
            let _ = remove_db_files(&tmp);
            return Err(e.into());
        }
    }
    remove_db_files(&db)?;
    fs::rename(&tmp, &db)?;
    // The file is now the live log, so its -wal moves into place too.
    let mut tmp_wal = tmp.into_os_string();
    tmp_wal.push("-wal");
    if Path::new(&tmp_wal).is_file() {
        fs::rename(&tmp_wal, data_dir.join(format!("{DB_FILE}-wal")))?;
    }
    Ok(before.name)
}

/// Removes a database file and its -wal, -shm and -journal companions.
fn remove_db_files(path: &Path) -> Result<()> {
    for ext in ["", "-wal", "-shm", "-journal"] {
        let mut p = path.as_os_str().to_owned();
        p.push(ext);
        remove_file_if_exists(Path::new(&p))?;
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(Kind::of("qrzero-2026-10-08-153012-auto.db"), Kind::Auto);
        assert_eq!(Kind::of("qrzero-2026-10-08-153012-2-before-restore.db"), Kind::BeforeRestore);
        assert_eq!(Kind::of("mylog.db"), Kind::Manual);
        assert_eq!(Kind::of("qrzero-2026-10-08-153012-before-import.db"), Kind::BeforeImport);
        assert!(name_time("qrzero-2026-10-08-153012-2-auto.db").is_some());
        assert!(name_time("mylog.db").is_none());
        assert!(!valid_name("../qrzero.db"));
        assert!(!valid_name("a\\b.db"));
        assert!(!valid_name(".x.db.tmp"));
        assert!(valid_name("qrzero-2026-10-08-153012-auto.db"));
    }

    #[test]
    fn prune_keeps_newest_auto_backups() {
        let dir = tempfile::tempdir().unwrap();
        crate::Store::open(&db_path(dir.path())).unwrap();
        let day = |d: u32| NaiveDate::from_ymd_opt(2026, 10, d).unwrap().and_hms_opt(8, 0, 0).unwrap();
        for d in 1..=5 {
            create_at(dir.path(), Kind::Auto, day(d)).unwrap();
        }
        create_at(dir.path(), Kind::Manual, day(1)).unwrap();
        assert!(!auto_due(dir.path(), day(5).date()).unwrap());
        assert!(auto_due(dir.path(), day(6).date()).unwrap());
        assert_eq!(prune(dir.path(), 2).unwrap(), 3);
        let left: Vec<String> = list(dir.path()).unwrap().into_iter().map(|b| b.name).collect();
        assert_eq!(
            left,
            ["qrzero-2026-10-05-080000-auto.db", "qrzero-2026-10-04-080000-auto.db", "qrzero-2026-10-01-080000-manual.db"]
        );
        // Same second twice gets a different name.
        let b = create_at(dir.path(), Kind::Manual, day(1)).unwrap();
        assert_eq!(b.name, "qrzero-2026-10-01-080000-2-manual.db");

        // "Before import" backups are pruned on their own count.
        for d in 1..=3 {
            create_at(dir.path(), Kind::BeforeImport, day(d)).unwrap();
        }
        assert_eq!(prune(dir.path(), 2).unwrap(), 1);
        let imports = list(dir.path()).unwrap().into_iter().filter(|b| b.kind == Kind::BeforeImport).count();
        assert_eq!(imports, 2);
    }

    #[test]
    fn chosen_folder_moves_backups() {
        let data = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        crate::Store::open(&db_path(data.path())).unwrap();
        create(data.path(), Kind::Manual).unwrap();
        assert_eq!(backup_dir(data.path()), default_backup_dir(data.path()));

        // Not relative, and not the data folder itself.
        assert!(set_backup_dir(data.path(), Some(Path::new("relative")), true).is_err());
        assert!(set_backup_dir(data.path(), Some(data.path()), true).is_err());

        let target = elsewhere.path().join("QRZero backups");
        assert_eq!(set_backup_dir(data.path(), Some(&target), true).unwrap(), 1);
        assert_eq!(custom_backup_dir(data.path()).as_deref(), Some(target.as_path()));
        assert_eq!(list(data.path()).unwrap().len(), 1);
        assert_eq!(fs::read_dir(default_backup_dir(data.path())).unwrap().count(), 0);
        let b = create(data.path(), Kind::BeforeImport).unwrap();
        assert!(target.join(&b.name).is_file());

        // Back to the default, leaving the backups where they are.
        assert_eq!(set_backup_dir(data.path(), None, false).unwrap(), 0);
        assert!(custom_backup_dir(data.path()).is_none());
        assert!(list(data.path()).unwrap().is_empty());
    }
}
