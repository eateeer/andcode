//! Per-file trigram filters for local project search. Only a definitely absent
//! literal skips the existing decoder and matcher.
use std::{
    fs::{self, File, Metadata},
    io::Read,
    path::Path,
    sync::Arc,
};

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use gpui::{App, Entity, Priority, Task};
use parking_lot::RwLock;
use sha2::{Digest, Sha256};
use sqlez::connection::Connection;
use util::{ResultExt as _, rel_path::RelPath};
use worktree::{Entry, Snapshot, Worktree};

use crate::search::SearchQuery;

/// Limit speculative I/O for generated and unusually large files.
const MAX_BYTES: u64 = 1024 * 1024;

/// Stable across launches, including for case-insensitive ASCII literals.
fn gram(bytes: &[u8]) -> usize {
    let mut hash = 2166136261u32;
    for byte in bytes {
        hash = (hash ^ u32::from(byte.to_ascii_lowercase())).wrapping_mul(16777619);
    }
    (hash ^ (hash >> 16)) as usize
}

/// Newlines may be normalized by the decoder. Regex and short queries always use the matcher.
pub(super) struct QueryGrams(Vec<usize>);

impl QueryGrams {
    pub(super) fn new(query: &SearchQuery) -> Self {
        let literal = query.as_str();
        if query.is_regex() || literal.contains(['\r', '\n']) {
            return Self(Vec::new());
        }
        Self(literal.as_bytes().windows(3).map(gram).take(32).collect())
    }
}

/// The change time catches same-size rewrites with a restored modification time on Unix.
fn stamp(meta: &Metadata) -> Option<Vec<u8>> {
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    let mut stamp = Vec::with_capacity(56);
    stamp.extend(meta.len().to_le_bytes());
    stamp.extend(
        meta.modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
            .to_le_bytes(),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        stamp.extend(meta.dev().to_le_bytes());
        stamp.extend(meta.ino().to_le_bytes());
        stamp.extend(meta.ctime().to_le_bytes());
        stamp.extend(meta.ctime_nsec().to_le_bytes());
    }
    Some(stamp)
}

/// Path and handle checks must agree even if an editor replaces the file while it is read.
fn path_stamp(path: &Path) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
            .ok()?;
        handle_stamp(&file)
    }
    #[cfg(not(windows))]
    stamp(&fs::symlink_metadata(path).ok()?)
}

/// Windows exposes change time separately from its user-settable last write time.
fn handle_stamp(file: &File) -> Option<Vec<u8>> {
    let stamp = stamp(&file.metadata().ok()?)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx},
        };
        let mut info = FILE_BASIC_INFO::default();
        // The live File owns the handle and the buffer is sized for FileBasicInfo.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileBasicInfo,
                (&raw mut info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
            .ok()?;
        }
        if info.ChangeTime == 0 {
            return None;
        }
        let mut stamp = stamp;
        stamp.extend(info.CreationTime.to_le_bytes());
        stamp.extend(info.ChangeTime.to_le_bytes());
        return Some(stamp);
    }
    #[cfg(not(windows))]
    Some(stamp)
}

/// Search stays authoritative for private, external, ignored and non-source files.
fn eligible(entry: &Entry) -> bool {
    entry.is_file()
        && !entry.is_fifo
        && !entry.is_external
        && !entry.is_private
        && !entry.is_ignored
        && entry.canonical_path.is_none()
        && entry.size <= MAX_BYTES
        && matches!(
            entry.path.extension(),
            Some(
                "kt" | "kts"
                    | "java"
                    | "xml"
                    | "gradle"
                    | "properties"
                    | "toml"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "rs"
                    | "c"
                    | "cpp"
                    | "h"
                    | "hpp"
                    | "aidl"
                    | "md"
                    | "txt"
                    | "js"
                    | "ts"
                    | "tsx"
                    | "jsx"
                    | "py"
                    | "go"
                    | "swift"
            )
        )
}

/// For other encodings the decoder may produce trigrams absent from the on-disk bytes.
fn build_filter(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.contains(&0) || bytes.contains(&0x1b) || std::str::from_utf8(bytes).is_err() {
        return None;
    }
    let size = (bytes.len() / 8).clamp(128, 2048).next_power_of_two();
    let mut bits = vec![0; size];
    for hash in bytes.windows(3).map(gram) {
        bits[(hash / 8) & (size - 1)] |= 1 << (hash % 8);
    }
    Some(bits)
}

/// Both fields are kept together so readers never combine two versions of a file.
struct Record {
    stamp: Vec<u8>,
    bits: Vec<u8>,
}

/// Search workers hold this inexpensive handle while a new snapshot is being indexed.
#[derive(Clone, Default)]
pub(super) struct FileFilters(Arc<RwLock<HashMap<Arc<RelPath>, Arc<Record>>>>);

impl FileFilters {
    pub(super) fn excludes(&self, tree: &Snapshot, entry: &Entry, query: &QueryGrams) -> bool {
        if query.0.is_empty() || !eligible(entry) {
            return false;
        }
        let Some(record) = self.0.read().get(&entry.path).cloned() else {
            return false;
        };
        query
            .0
            .iter()
            .any(|hash| record.bits[(hash / 8) & (record.bits.len() - 1)] & (1 << (hash % 8)) == 0)
            && path_stamp(&tree.abs_path().join(entry.path.as_std_path())).as_ref()
                == Some(&record.stamp)
    }
}

/// Dropping the owner cancels the subscription, scan wait and background writer.
pub(crate) struct TextIndex {
    pub(super) filters: FileFilters,
    _worker: Task<()>,
}

impl TextIndex {
    pub(crate) fn new(worktree: &Entity<Worktree>, cx: &mut App) -> Self {
        let filters = FileFilters::default();
        let output = filters.clone();
        let root = worktree.read(cx).abs_path();
        let database = cx
            .background_executor()
            .spawn_with_priority(Priority::Low, {
                let root = root.clone();
                let output = output.clone();
                async move {
                    let name = Sha256::digest(root.as_os_str().as_encoded_bytes());
                    let path = paths::temp_dir()
                        .join("text-index-v1")
                        .join(format!("{name:x}.sqlite"));
                    open_database(&path, &output).log_err()
                }
            });
        let worktree = worktree.downgrade();
        let worker = cx.spawn(async move |cx| {
            let Some(scan) = worktree
                .read_with(cx, |tree, _| {
                    tree.as_local().map(|local| local.scan_complete())
                })
                .ok()
                .flatten()
            else {
                return;
            };
            scan.await;
            let Some(tree) = worktree.upgrade() else {
                return;
            };
            let (sender, receiver) = async_channel::bounded(1);
            let pending = Arc::new(parking_lot::Mutex::new(None));
            let subscription = cx.update(|cx| {
                let pending = pending.clone();
                cx.subscribe(&tree, move |tree, event, cx| {
                    if let worktree::Event::UpdatedEntries(changes) = event {
                        let mut pending = pending.lock();
                        let snapshot = tree.read(cx).snapshot();
                        let (latest, batches) =
                            pending.get_or_insert_with(|| (snapshot.clone(), Vec::new()));
                        *latest = snapshot;
                        batches.push(changes.clone());
                        // A full channel already has a wakeup for this batch.
                        if sender.is_empty() && sender.try_send(()).is_err() {
                            log::trace!("Text index worker has stopped");
                        }
                    }
                })
            });
            let snapshot = tree.read_with(cx, |tree, _| tree.snapshot());
            drop(tree);
            cx.background_executor()
                .spawn_with_priority(Priority::Low, async move {
                    let mut database = database.await;
                    let mut paths: HashSet<_> = snapshot
                        .files(false, 0)
                        .filter(|entry| eligible(entry))
                        .map(|entry| entry.path.clone())
                        .collect();
                    // Remove persisted paths deleted while the project was closed.
                    paths.extend(output.0.read().keys().cloned());
                    update(&root, &snapshot, paths, &output, database.as_mut()).await;
                    while receiver.recv().await.is_ok() {
                        let Some((snapshot, batches)) = pending.lock().take() else {
                            continue;
                        };
                        let paths = batches
                            .iter()
                            .flat_map(|batch| batch.iter().map(|(path, _, _)| path.clone()))
                            .collect();
                        if snapshot.abs_path().as_ref() != root.as_ref() {
                            break;
                        }
                        update(&root, &snapshot, paths, &output, database.as_mut()).await;
                    }
                })
                .await;
            drop(subscription);
        });
        Self {
            filters,
            _worker: worker,
        }
    }
}

/// Each checkout has a versioned database. SQLite handles concurrent windows and interrupted writes.
fn open_database(path: &Path, output: &FileFilters) -> Result<Connection> {
    fs::create_dir_all(path.parent().context("Missing index directory")?)?;
    let db = Connection::open_file(path.to_str().context("Invalid index path")?);
    db.exec("CREATE TABLE IF NOT EXISTS files (path TEXT PRIMARY KEY, stamp BLOB NOT NULL, bits BLOB NOT NULL) WITHOUT ROWID")?()?;
    let rows = db.select::<(String, Vec<u8>, Vec<u8>)>("SELECT path, stamp, bits FROM files")?()?;
    let records = rows
        .into_iter()
        .filter_map(|(path, stamp, bits)| {
            if !bits.len().is_power_of_two() || !(128..=2048).contains(&bits.len()) {
                return None;
            }
            Some((
                Arc::from(RelPath::from_unix_str(&path).ok()?),
                Arc::new(Record { stamp, bits }),
            ))
        })
        .collect();
    *output.0.write() = records;
    Ok(db)
}

/// Read through a single file handle and recheck identity before publishing a negative filter.
fn refresh_file(path: &Path, current: Vec<u8>) -> Result<Option<Arc<Record>>> {
    let mut options = File::options();
    options.read(true);
    // A rename between discovery and open can replace a source file with a symlink or FIFO.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let mut file = options.open(path)?;
    if handle_stamp(&file).as_ref() != Some(&current) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    (&mut file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES || handle_stamp(&file).as_ref() != Some(&current) {
        return Ok(None);
    }
    Ok(build_filter(&bytes).map(|bits| {
        Arc::new(Record {
            stamp: current,
            bits,
        })
    }))
}

/// Commit changed rows in batches, leaving other files immediately available to readers.
async fn update(
    root: &Path,
    tree: &Snapshot,
    paths: HashSet<Arc<RelPath>>,
    output: &FileFilters,
    db: Option<&mut Connection>,
) {
    let mut paths: Vec<_> = paths.into_iter().collect();
    paths.sort_unstable_by_key(|path| !matches!(path.extension(), Some("kt" | "java")));
    let mut paths = paths.into_iter();
    loop {
        let mut changes = Vec::new();
        let batch = paths.by_ref().take(128).collect::<Vec<_>>();
        if batch.is_empty() {
            break;
        }
        for path in batch {
            let previous = output.0.read().get(&path).cloned();
            let record = if tree.entry_for_path(&path).is_some_and(eligible) {
                let abs_path = root.join(path.as_std_path());
                let current = path_stamp(&abs_path);
                if previous
                    .as_ref()
                    .is_some_and(|record| Some(&record.stamp) == current.as_ref())
                {
                    continue;
                }
                match current
                    .map(|stamp| refresh_file(&abs_path, stamp))
                    .transpose()
                {
                    Ok(record) => record.flatten(),
                    Err(error) => {
                        log::debug!("Could not index {path:?}: {error:#}");
                        None
                    }
                }
            } else {
                None
            };
            if record.is_none() && previous.is_none() {
                continue;
            }
            if let Some(record) = &record {
                output.0.write().insert(path.clone(), record.clone());
            } else {
                output.0.write().remove(&path);
            }
            changes.push((path, record));
        }
        if let Some(db) = db.as_deref()
            && !changes.is_empty()
        {
            db.with_savepoint("update_files", || {
                let mut insert = db.exec_bound("INSERT OR REPLACE INTO files VALUES (?, ?, ?)")?;
                let mut delete = db.exec_bound("DELETE FROM files WHERE path = ?")?;
                for (path, record) in &changes {
                    if let Some(record) = record {
                        insert((
                            path.as_unix_str(),
                            record.stamp.as_slice(),
                            record.bits.as_slice(),
                        ))?;
                    } else {
                        delete(path.as_unix_str())?;
                    }
                }
                Ok(())
            })
            .log_err();
        }
        smol::future::yield_now().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpc::proto;
    use util::paths::PathStyle;

    /// Exercise persisted rows, offline edits and removal using the same negative check as search.
    #[test]
    fn text_index_reopens_and_revalidates() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = RelPath::from_unix_str("Player.kt")?.into_arc();
        let file = temp.path().join(path.as_std_path());
        let cache = temp.path().join("index.sqlite");
        fs::write(&file, "fun startPlayer() {}")?;
        let mut tree = Snapshot::new(
            worktree::WorktreeId::from_proto(1),
            RelPath::empty_arc(),
            temp.path().into(),
            PathStyle::local(),
        );
        tree.apply_remote_update(
            proto::UpdateWorktree {
                abs_path: temp.path().to_string_lossy().into_owned(),
                root_name: "project".into(),
                updated_entries: vec![proto::Entry {
                    id: 1,
                    path: path.as_unix_str().into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            &Default::default(),
        );
        let filters = FileFilters::default();
        let mut db = open_database(&cache, &filters)?;
        let paths = HashSet::from_iter([path.clone()]);
        smol::block_on(update(
            temp.path(),
            &tree,
            paths.clone(),
            &filters,
            Some(&mut db),
        ));
        drop(db);
        let reopened = FileFilters::default();
        let mut db = open_database(&cache, &reopened)?;
        let query = |literal: &str| -> Result<_> {
            Ok(QueryGrams::new(&SearchQuery::text(
                literal,
                false,
                false,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )?))
        };
        let entry = tree.entry_for_path(&path).context("Missing source")?;
        assert!(!reopened.excludes(&tree, entry, &query("STARTPLAYER")?));
        assert!(!reopened.excludes(&tree, entry, &query("xy")?));
        assert!(reopened.excludes(&tree, entry, &query("stopPlayer")?));
        fs::write(&file, "fun stopPlayer() {}")?;
        assert!(!reopened.excludes(&tree, entry, &query("stopPlayer")?));
        smol::block_on(update(
            temp.path(),
            &tree,
            paths.clone(),
            &reopened,
            Some(&mut db),
        ));
        assert!(reopened.excludes(&tree, entry, &query("startPlayer")?));
        fs::write(&file, [0xff, 0xfe, b'x', 0])?;
        smol::block_on(update(temp.path(), &tree, paths, &reopened, Some(&mut db)));
        assert!(reopened.0.read().is_empty());
        assert_eq!(db.select::<i64>("SELECT count(*) FROM files")?()?, [0]);
        Ok(())
    }
}
