//! Per-key lyrics cache with a bounded size.
//!
//! Each entry lives in `<data>/lyrics-cache.d/<sha256(key)>.json` as
//! `{"key": .., "entry": ..}`, so a get or put costs O(entry) instead of parsing and
//! rewriting the whole map. The legacy monolithic `lyrics-cache.json` (shared with the old
//! Tauri app) is never modified or deleted:
//!
//! * until [`migrate_legacy`] has copied it, lookups that miss the per-key directory fall
//!   back to the legacy file, so nothing is ever invisible;
//! * migration only creates entries that do not exist yet (per-key data is newer), then
//!   records the legacy file's size and mtime in a marker; if the old app later changes
//!   the legacy file, the next migration picks up the new keys;
//! * eviction ([`prune`]) is least-recently-used by file mtime (reads touch it) and never
//!   removes manual entries, which are user work rather than cache.

use crate::store::{Store, atomic_write, atomic_write_with, is_manual_lyrics_entry};
use crate::store::{mark_manual_edits, preserve_manual_lyrics};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CACHE_DIR: &str = "lyrics-cache.d";
const LEGACY_FILE: &str = "lyrics-cache.json";
const MARKER_FILE: &str = ".legacy-migrated.json";
/// Upper bound on cached entries (about 6–8 KB each on disk, so ~16 MB).
pub const DEFAULT_MAX_ENTRIES: usize = 2_000;
/// Run a prune scan once every this many saves.
const PRUNE_EVERY: usize = 32;

/// Serializes per-key read-modify-write, migration steps and evictions in this process.
/// Held for one key at a time, never across a whole scan.
static LOCK: Mutex<()> = Mutex::new(());
static SAVES: AtomicUsize = AtomicUsize::new(0);

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

#[derive(Serialize, Deserialize)]
struct EntryFile {
    key: String,
    entry: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Fingerprint {
    len: u64,
    mtime_ns: u128,
}

#[derive(Serialize, Deserialize)]
struct Marker {
    legacy: Fingerprint,
    entries: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MigrationReport {
    /// Entries copied from the legacy file.
    pub copied: usize,
    /// Legacy entries skipped because a per-key entry already existed.
    pub kept_newer: usize,
    /// `true` when nothing had to be done (no legacy file, or already migrated).
    pub up_to_date: bool,
}

pub fn cache_dir(store: &Store) -> PathBuf {
    store.directory().join(CACHE_DIR)
}

fn legacy_path(store: &Store) -> PathBuf {
    store.directory().join(LEGACY_FILE)
}

fn entry_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{:x}.json", Sha256::digest(key.as_bytes())))
}

fn is_entry_file(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "json")
        && path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(Fingerprint {
        len: meta.len(),
        mtime_ns,
    })
}

/// `true` when there is no legacy file or its current contents were already migrated.
fn legacy_migrated(store: &Store) -> bool {
    let Some(current) = fingerprint(&legacy_path(store)) else {
        return true;
    };
    let marker = cache_dir(store).join(MARKER_FILE);
    fs::read(marker)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Marker>(&bytes).ok())
        .is_some_and(|marker| marker.legacy == current)
}

/// Read one per-key file. A missing, unreadable or mismatched file counts as absent: the
/// writer only ever renames complete files into place, and the legacy file stays as a
/// fallback until it is migrated.
fn read_entry(path: &Path, key: &str) -> Option<Value> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return None,
        Err(err) => {
            log::warn!("lyrics cache read {}: {err}", path.display());
            return None;
        }
    };
    match serde_json::from_reader::<_, EntryFile>(BufReader::new(file)) {
        Ok(file) if file.key == key && !file.entry.is_null() => Some(file.entry),
        Ok(_) => None,
        Err(err) => {
            log::warn!("lyrics cache entry {} is corrupt: {err}", path.display());
            None
        }
    }
}

fn write_entry(path: &Path, key: &str, entry: &Value, durable: bool) -> Result<()> {
    atomic_write_with(path, durable, |file| {
        serde_json::to_writer(&mut *file, &json!({ "key": key, "entry": entry }))?;
        Ok(())
    })
}

fn touch(path: &Path) {
    if let Ok(file) = File::options().append(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn load_unlocked(store: &Store, key: &str) -> Result<Option<(Value, bool)>> {
    if let Some(entry) = read_entry(&entry_path(&cache_dir(store), key), key) {
        return Ok(Some((entry, true)));
    }
    if legacy_migrated(store) {
        return Ok(None);
    }
    // Not migrated yet: the old O(S) lookup keeps legacy entries visible.
    let mut legacy = read_legacy(store)?;
    Ok(legacy
        .remove(key)
        .filter(|entry| !entry.is_null())
        .map(|entry| (entry, false)))
}

/// The legacy monolithic map. A file that is not a JSON object (e.g. the old app crashed
/// mid-write) reads as empty, so it cannot block saves or migration; it is never modified,
/// and if the old app rewrites it the changed fingerprint triggers another migration.
fn read_legacy(store: &Store) -> Result<Map<String, Value>> {
    let path = legacy_path(store);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    match serde_json::from_slice::<Map<String, Value>>(&bytes) {
        Ok(map) => Ok(map),
        Err(err) => {
            log::warn!(
                "legacy lyrics cache {} is unreadable: {err}",
                path.display()
            );
            Ok(Map::new())
        }
    }
}

/// Raw cached entry for `key`, or `None`. Marks the entry as recently used.
pub fn load(store: &Store, key: &str) -> Result<Option<Value>> {
    let found = load_unlocked(store, key)?;
    if let Some((_, true)) = &found {
        touch(&entry_path(&cache_dir(store), key));
    }
    Ok(found.map(|(entry, _)| entry))
}

/// Store `entry` under `key` with the same manual-edit rules as the legacy store:
/// `manual = true` marks real edits as `source: "manual"`, `manual = false` never
/// overwrites a manual entry.
pub fn save(store: &Store, key: &str, entry: Value, manual: bool) -> Result<()> {
    if key.is_empty() {
        bail!("lyrics cache key is empty");
    }
    let dir = cache_dir(store);
    {
        let _guard = lock();
        let previous = load_unlocked(store, key)?
            .map(|(entry, _)| json!({ (key): entry }))
            .unwrap_or_else(|| json!({}));
        let incoming = json!({ (key): entry });
        let merged = if manual {
            mark_manual_edits(&previous, &incoming)
        } else {
            preserve_manual_lyrics(&previous, &incoming)
        };
        let Some(entry) = merged.get(key) else {
            // An automatic result never replaces a manual entry.
            return Ok(());
        };
        let path = entry_path(&dir, key);
        atomic_write(&path, |file| {
            serde_json::to_writer(&mut *file, &json!({ "key": key, "entry": entry }))?;
            Ok(())
        })
        .with_context(|| format!("write lyrics cache {}", path.display()))?;
    }
    if SAVES.fetch_add(1, Ordering::Relaxed) % PRUNE_EVERY == PRUNE_EVERY - 1 {
        prune(store, DEFAULT_MAX_ENTRIES)?;
    }
    Ok(())
}

/// Copy legacy entries that have no per-key file yet. Idempotent and crash-safe: the
/// legacy file is only read, copies are made durable before the marker is written, and an
/// interrupted run simply repeats.
pub fn migrate_legacy(store: &Store) -> Result<MigrationReport> {
    let legacy = legacy_path(store);
    let Some(before) = fingerprint(&legacy) else {
        return Ok(MigrationReport {
            up_to_date: true,
            ..Default::default()
        });
    };
    if legacy_migrated(store) {
        return Ok(MigrationReport {
            up_to_date: true,
            ..Default::default()
        });
    }
    let dir = cache_dir(store);
    fs::create_dir_all(&dir)?;
    remove_stale_temp_files(&dir);
    let legacy_entries = read_legacy(store)?;
    let entries = legacy_entries.len();
    let mut report = MigrationReport::default();
    let mut written = Vec::new();
    for (key, entry) in &legacy_entries {
        if key.is_empty() || entry.is_null() {
            continue;
        }
        let path = entry_path(&dir, key);
        let _guard = lock();
        if read_entry(&path, key).is_some() {
            report.kept_newer += 1;
            continue;
        }
        // Batch the fsyncs below instead of paying file + directory fsync per entry.
        write_entry(&path, key, entry, false)?;
        written.push(path);
        report.copied += 1;
    }
    for path in &written {
        // Windows requires write access for FlushFileBuffers. Never mark a
        // migration complete if reopening or syncing an entry failed.
        File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("sync migrated lyrics cache {}", path.display()))?;
    }
    #[cfg(unix)]
    File::open(&dir)?.sync_all()?;
    if fingerprint(&legacy) != Some(before) {
        // The old app rewrote the file while we copied; the next run picks up its changes.
        return Ok(report);
    }
    atomic_write(&dir.join(MARKER_FILE), |file| {
        serde_json::to_writer(
            &mut *file,
            &Marker {
                legacy: before,
                entries,
            },
        )?;
        Ok(())
    })?;
    Ok(report)
}

/// Temp files left behind when the process died mid-write (rename never happened).
/// Young ones may belong to a write in flight, so only those older than ten minutes go.
fn remove_stale_temp_files(dir: &Path) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now() - std::time::Duration::from_secs(600);
    for item in read_dir.flatten() {
        let name = item.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.')
            && name.ends_with(".part")
            && item
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| modified < cutoff)
        {
            let _ = fs::remove_file(item.path());
        }
    }
}

/// Evict least-recently-used non-manual entries once there are more than `max_entries`,
/// down to 90% of the cap so scans stay rare. Returns how many files were removed.
/// Does nothing until legacy migration finished, so evicted keys cannot resurface from
/// the legacy fallback.
pub fn prune(store: &Store, max_entries: usize) -> Result<usize> {
    if !legacy_migrated(store) {
        return Ok(0);
    }
    let files = scan_entries(&cache_dir(store))?;
    evict(files, max_entries)
}

/// Entry files with their mtimes, oldest first.
fn scan_entries(dir: &Path) -> Result<Vec<(SystemTime, PathBuf)>> {
    let read_dir = match fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut files = Vec::new();
    for item in read_dir {
        let item = item?;
        let path = item.path();
        if !is_entry_file(&path) {
            continue;
        }
        let Ok(meta) = item.metadata() else { continue };
        if meta.is_file() {
            files.push((meta.modified().unwrap_or(UNIX_EPOCH), path));
        }
    }
    files.sort_by_key(|(modified, _)| *modified);
    Ok(files)
}

/// Remove the oldest of `files` (a [`scan_entries`] snapshot) down to 90% of `max_entries`.
/// Each candidate is re-checked under the lock, so an entry saved or read after the scan
/// (newer mtime) or turned manual is kept.
fn evict(files: Vec<(SystemTime, PathBuf)>, max_entries: usize) -> Result<usize> {
    if files.len() <= max_entries {
        return Ok(0);
    }
    let target = max_entries * 9 / 10;
    let mut remaining = files.len();
    let mut removed = 0;
    for (scanned, path) in files {
        if remaining <= target {
            break;
        }
        let _guard = lock();
        let current = match fs::metadata(&path) {
            Ok(meta) => meta.modified().unwrap_or(UNIX_EPOCH),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                remaining -= 1;
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        if current > scanned {
            continue;
        }
        let manual = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<EntryFile>(&bytes).ok())
            .is_some_and(|file| is_manual_lyrics_entry(&file.entry));
        if manual {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                removed += 1;
                remaining -= 1;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => remaining -= 1,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(lyrics: &str, source: &str) -> Value {
        json!({ "lyrics": lyrics, "tLyrics": null, "rLyrics": null, "offset": 0.0, "source": source })
    }

    #[test]
    fn per_key_round_trip_and_manual_rules() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        save(&store, "BV:1", entry("auto", "auto"), false)?;
        assert_eq!(load(&store, "BV:1")?.unwrap()["lyrics"], "auto");
        assert!(load(&store, "BV:missing")?.is_none());
        // A real manual edit is marked manual and then survives automatic overwrites.
        save(&store, "BV:1", entry("edited", "auto"), true)?;
        assert_eq!(load(&store, "BV:1")?.unwrap()["source"], "manual");
        save(&store, "BV:1", entry("auto-again", "auto"), false)?;
        assert_eq!(load(&store, "BV:1")?.unwrap()["lyrics"], "edited");
        // One file per key, and no monolithic file is created.
        let files: Vec<_> = fs::read_dir(cache_dir(&store))?
            .filter_map(|e| e.ok())
            .filter(|e| is_entry_file(&e.path()))
            .collect();
        assert_eq!(files.len(), 1);
        assert!(!legacy_path(&store).exists());
        assert!(save(&store, "", entry("x", "auto"), false).is_err());
        Ok(())
    }

    #[test]
    fn corrupt_entry_reads_as_missing_and_is_rewritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let path = entry_path(&cache_dir(&store), "BV:c");
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"{\"key\":\"BV:c\",\"entry\":{\"lyr")?;
        assert!(load(&store, "BV:c")?.is_none());
        save(&store, "BV:c", entry("fixed", "auto"), false)?;
        assert_eq!(load(&store, "BV:c")?.unwrap()["lyrics"], "fixed");
        Ok(())
    }

    #[test]
    fn legacy_file_is_visible_before_and_after_migration_and_never_modified() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let legacy = json!({
            "BV:a": entry("legacy-a", "auto"),
            "BV:m": { "lyrics": "legacy-manual", "offset": -500, "source": "manual" },
            "BV:n": null,
        });
        let legacy_bytes = serde_json::to_vec_pretty(&legacy)?;
        fs::write(legacy_path(&store), &legacy_bytes)?;

        // Before migration: fallback lookups and manual protection both use the legacy data.
        assert_eq!(load(&store, "BV:a")?.unwrap()["lyrics"], "legacy-a");
        assert!(load(&store, "BV:n")?.is_none());
        save(&store, "BV:m", entry("auto", "auto"), false)?;
        assert_eq!(load(&store, "BV:m")?.unwrap()["lyrics"], "legacy-manual");
        // A newer per-key entry written before migration wins over the legacy copy.
        save(&store, "BV:a", entry("newer-a", "auto"), false)?;

        let report = migrate_legacy(&store)?;
        assert_eq!(report.copied, 1, "{report:?}"); // BV:m
        assert_eq!(report.kept_newer, 1); // BV:a
        assert!(legacy_migrated(&store));
        assert_eq!(load(&store, "BV:a")?.unwrap()["lyrics"], "newer-a");
        let manual = load(&store, "BV:m")?.unwrap();
        assert_eq!(manual["lyrics"], "legacy-manual");
        assert_eq!(manual["offset"], -500);

        // Idempotent, and the legacy file is byte-for-byte untouched.
        assert!(migrate_legacy(&store)?.up_to_date);
        assert_eq!(fs::read(legacy_path(&store))?, legacy_bytes);

        // If the old app adds a key later, the fingerprint changes and it is picked up.
        let mut updated = legacy.clone();
        updated["BV:new"] = entry("from-old-app", "auto");
        fs::write(legacy_path(&store), serde_json::to_vec_pretty(&updated)?)?;
        assert!(!legacy_migrated(&store));
        let report = migrate_legacy(&store)?;
        assert_eq!(report.copied, 1);
        assert_eq!(load(&store, "BV:new")?.unwrap()["lyrics"], "from-old-app");
        Ok(())
    }

    #[test]
    fn prune_evicts_least_recently_used_and_keeps_manual() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let base = SystemTime::now() - std::time::Duration::from_secs(10_000);
        let cache = cache_dir(&store);
        for i in 0..20 {
            let key = format!("BV:{i}");
            let source = if i == 0 { "manual" } else { "auto" };
            write_entry(&entry_path(&cache, &key), &key, &entry("x", source), false)?;
            File::options()
                .append(true)
                .open(entry_path(&cache, &key))?
                .set_modified(base + std::time::Duration::from_secs(i * 10))?;
        }
        // Reading BV:1 makes it the most recently used.
        assert!(load(&store, "BV:1")?.is_some());
        assert_eq!(prune(&store, 25)?, 0);
        let removed = prune(&store, 10)?;
        assert_eq!(removed, 11); // 20 → 9 (90% of 10)
        assert!(
            load(&store, "BV:0")?.is_some(),
            "manual entry is never evicted"
        );
        assert!(
            load(&store, "BV:1")?.is_some(),
            "recently read entry survives"
        );
        for i in 2..=12 {
            assert!(
                load(&store, &format!("BV:{i}"))?.is_none(),
                "BV:{i} is oldest"
            );
        }
        for i in 13..20 {
            assert!(load(&store, &format!("BV:{i}"))?.is_some());
        }
        Ok(())
    }

    #[test]
    fn prune_keeps_entries_used_after_its_scan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let cache = cache_dir(&store);
        let base = SystemTime::now() - std::time::Duration::from_secs(10_000);
        for i in 0..4u64 {
            let key = format!("BV:{i}");
            write_entry(&entry_path(&cache, &key), &key, &entry("x", "auto"), false)?;
            File::options()
                .append(true)
                .open(entry_path(&cache, &key))?
                .set_modified(base + std::time::Duration::from_secs(i))?;
        }
        let snapshot = scan_entries(&cache)?;
        // Between the scan and the eviction: BV:0 is played again, BV:1 is re-saved.
        assert!(load(&store, "BV:0")?.is_some());
        save(&store, "BV:1", entry("fresh", "auto"), false)?;
        assert_eq!(evict(snapshot, 2)?, 2); // 4 → target 1, stale BV:2 and BV:3 go
        assert_eq!(load(&store, "BV:0")?.unwrap()["lyrics"], "x");
        assert_eq!(load(&store, "BV:1")?.unwrap()["lyrics"], "fresh");
        assert!(load(&store, "BV:2")?.is_none());
        assert!(load(&store, "BV:3")?.is_none());
        Ok(())
    }

    #[test]
    fn prune_waits_for_migration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        fs::write(
            legacy_path(&store),
            r#"{"BV:x":{"lyrics":"l","source":"auto"}}"#,
        )?;
        for i in 0..5 {
            save(&store, &format!("BV:{i}"), entry("x", "auto"), false)?;
        }
        assert_eq!(prune(&store, 1)?, 0);
        migrate_legacy(&store)?;
        assert_eq!(prune(&store, 1)?, 6);
        Ok(())
    }

    #[test]
    fn migration_cleans_stale_temp_files_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        fs::write(
            legacy_path(&store),
            r#"{"BV:x":{"lyrics":"l","source":"auto"}}"#,
        )?;
        let cache = cache_dir(&store);
        fs::create_dir_all(&cache)?;
        let stale = cache.join(".dead.part");
        let fresh = cache.join(".inflight.part");
        fs::write(&stale, b"partial")?;
        fs::write(&fresh, b"partial")?;
        File::options()
            .append(true)
            .open(&stale)?
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(3_600))?;
        migrate_legacy(&store)?;
        assert!(!stale.exists());
        assert!(fresh.exists());
        Ok(())
    }

    #[test]
    fn corrupt_legacy_file_does_not_block_saves_migration_or_pruning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        // e.g. the old app crashed mid-write of its monolithic file.
        let corrupt = b"{\"BV:a\":{\"lyrics\":\"l\",\"sour";
        fs::write(legacy_path(&store), corrupt)?;
        assert!(load(&store, "BV:a")?.is_none());
        save(&store, "BV:b", entry("fresh", "auto"), false)?;
        assert_eq!(load(&store, "BV:b")?.unwrap()["lyrics"], "fresh");
        // Nothing salvageable: migration records the file so prune can bound the cache,
        // and the legacy bytes stay untouched for the old app.
        let report = migrate_legacy(&store)?;
        assert_eq!(report.copied, 0);
        assert!(legacy_migrated(&store));
        save(&store, "BV:c", entry("x", "auto"), false)?;
        assert_eq!(prune(&store, 1)?, 2); // BV:b, BV:c → 0 (90% of 1)
        assert_eq!(fs::read(legacy_path(&store))?, corrupt);
        // If the old app later repairs the file, its keys are picked up.
        fs::write(
            legacy_path(&store),
            r#"{"BV:a":{"lyrics":"repaired","source":"auto"}}"#,
        )?;
        assert_eq!(migrate_legacy(&store)?.copied, 1);
        assert_eq!(load(&store, "BV:a")?.unwrap()["lyrics"], "repaired");
        Ok(())
    }

    #[test]
    fn concurrent_saves_during_migration_are_never_overwritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let legacy: serde_json::Map<String, Value> = (0..300)
            .map(|i| (format!("BV:{i}"), entry("legacy", "auto")))
            .collect();
        fs::write(legacy_path(&store), serde_json::to_vec(&legacy)?)?;
        let migrator = {
            let store = store.clone();
            std::thread::spawn(move || migrate_legacy(&store))
        };
        for i in (0..300).rev().step_by(7) {
            save(&store, &format!("BV:{i}"), entry("fresh", "auto"), false)?;
        }
        migrator.join().unwrap()?;
        migrate_legacy(&store)?;
        for i in 0..300 {
            let expected = if (299 - i) % 7 == 0 {
                "fresh"
            } else {
                "legacy"
            };
            assert_eq!(
                load(&store, &format!("BV:{i}"))?.unwrap()["lyrics"],
                expected,
                "BV:{i}"
            );
        }
        Ok(())
    }
}
