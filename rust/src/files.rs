//! A document source and a document writer over the local file system (spec 4.2, 4.3): paths join and globs match as
//! in [`crate::io::memory_source`]. With the cargo feature `watch`, [`file_notices`]: the file system's own change
//! notices for a watch (spec 4.4).

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::io::{
    check_lost_updates, directory_of, glob_match, has_glob, join, DocumentSource, DocumentWriter,
    FileWrite, LoadContext, PortError, WriteError,
};

fn is_absent(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn is_file(path: &str) -> Result<bool, PortError> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.is_file()),
        Err(e) if is_absent(&e) => Ok(false),
        Err(e) => Err(PortError(format!("cannot stat {path}: {e}"))),
    }
}

struct FileSource;

impl DocumentSource for FileSource {
    fn resolve(&self, spec: &str, context: &LoadContext) -> Result<Vec<String>, PortError> {
        let path = join(context.parent_path(), spec);
        if !has_glob(&path) {
            return Ok(if is_file(&path)? {
                vec![path]
            } else {
                Vec::new()
            });
        }
        let directory = directory_of(&path).to_string();
        let pattern = &path[directory.len()..];
        let entries = match std::fs::read_dir(if directory.is_empty() {
            "."
        } else {
            &directory
        }) {
            Ok(entries) => entries,
            Err(e) if is_absent(&e) => return Ok(Vec::new()),
            Err(e) => return Err(PortError(format!("cannot list {directory}: {e}"))),
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| PortError(format!("cannot list {directory}: {e}")))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let full = format!("{directory}{name}");
            if glob_match(pattern, &name) && is_file(&full)? {
                found.push(full);
            }
        }
        Ok(found)
    }

    fn read(&self, resolved_path: &str) -> Result<String, PortError> {
        let bytes = std::fs::read(resolved_path)
            .map_err(|e| PortError(format!("cannot open {resolved_path}: {e}")))?;
        String::from_utf8(bytes)
            .map_err(|_| PortError(format!("cannot read {resolved_path}: not UTF-8")))
    }
}

/// A source over the local file system: a spec joins its parent's directory (relative paths stay relative to the
/// process's working directory); a glob matches the regular files of one directory.
pub fn file_source() -> Arc<dyn DocumentSource> {
    Arc::new(FileSource)
}

/// A writer to the local file system (spec 4.2, 4.3), for one batch at a time. It first resolves each file to the file
/// it replaces (a symbolic link's target, followed to the end), refuses a batch in which two files are one file on
/// disk (a failure naming both paths, with nothing written: one of the two edits would be lost), then calls
/// [`check_lost_updates`](crate::io::check_lost_updates) with the text on disk of each file it replaces (a missing
/// file holds none), and writes nothing on a lost update. Otherwise it stages each text, as UTF-8, in a new file
/// beside the file it replaces (`<name>.<random>.tmp`, created exclusively and with that file's permissions from the
/// start), syncs it to disk, and only when every one is staged renames each over its target in batch order, then syncs
/// each target's directory (best effort: where a directory cannot be opened or synced, the batch stands as written).
/// A failure while staging removes what was staged and replaces nothing; a rename that fails can leave earlier files
/// of the batch replaced (spec 4.2's stated cost). A symbolic link is written through: the file it names is replaced
/// and the link stays. A file on disk that is not UTF-8 is a failure (as [`file_source`] cannot read it either).
pub fn file_writer() -> Arc<dyn DocumentWriter> {
    Arc::new(FileWriter)
}

struct FileWriter;

/// A failure of the file writer, by its message.
fn failure(what: &str, path: &str, e: impl std::fmt::Display) -> WriteError {
    WriteError::Failed(Arc::new(PortError(format!("{what} {path}: {e}"))))
}

/// A file's text on disk now: None when nothing is there.
fn current_text(path: &str) -> Result<Option<String>, WriteError> {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| failure("cannot read", path, "not UTF-8")),
        Err(e) if is_absent(&e) => Ok(None),
        Err(e) => Err(failure("cannot open", path, e)),
    }
}

/// The file a write replaces: a symbolic link's target (followed to the end), so the edit reaches the real file and
/// the link stays a link; the path itself otherwise, or when it cannot be resolved.
fn real_target(path: &str) -> String {
    let is_link = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    if !is_link {
        return path.to_string();
    }
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_string(),
        |real| real.to_string_lossy().into_owned(),
    )
}

/// Which file on disk a target is, for telling two paths of one file apart: its canonical path, or for a file not
/// there yet its directory's canonical path and its name, or the target as given when neither resolves.
fn identity(target: &str) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(target) {
        return real;
    }
    let path = Path::new(target);
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => {
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            std::fs::canonicalize(parent).map_or_else(|_| path.to_path_buf(), |p| p.join(name))
        }
        _ => path.to_path_buf(),
    }
}

/// Refuses a batch in which two files are one file on disk (through a symbolic link, or two spellings of one path):
/// both would be written and one edit lost. The failure names both paths as handed over.
fn refuse_one_file_twice(files: &[FileWrite], targets: &[String]) -> Result<(), WriteError> {
    let mut seen: HashMap<PathBuf, usize> = HashMap::new();
    for (i, target) in targets.iter().enumerate() {
        let file = identity(target);
        if let Some(&first) = seen.get(&file) {
            return Err(WriteError::Failed(Arc::new(PortError(format!(
                "cannot save {} and {} in one batch: both are the file {}",
                files[first].resolved_path,
                files[i].resolved_path,
                file.display()
            )))));
        }
        seen.insert(file, i);
    }
    Ok(())
}

/// A new, empty file beside `target`, named `<target>.<random>.tmp` and created exclusively, with `permissions` (the
/// target's, when it has some) from the start: its path and the open file. The random part comes from the standard
/// library's randomly seeded hasher keys.
fn create_temporary(
    target: &str,
    permissions: Option<&std::fs::Permissions>,
) -> std::io::Result<(String, std::fs::File)> {
    let mut last = None;
    for attempt in 0..100u32 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u32(attempt);
        hasher.write(target.as_bytes());
        let path = format!("{target}.{:08x}.tmp", hasher.finish() as u32);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(permissions) = permissions {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // Never wider than the target's at any moment (the umask can only narrow it; set exactly below).
            options.mode(permissions.mode());
        }
        match options.open(&path) {
            Ok(file) => {
                if let Some(permissions) = permissions {
                    // Exactly the target's, before any text is written.
                    if let Err(e) = file.set_permissions(permissions.clone()) {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        return Err(e);
                    }
                }
                return Ok((path, file));
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| ErrorKind::AlreadyExists.into()))
}

/// The permissions of the file a write replaces; None for a new file (the temporary keeps the default ones).
fn target_permissions(target: &str) -> std::io::Result<Option<std::fs::Permissions>> {
    match std::fs::metadata(target) {
        Ok(m) => Ok(Some(m.permissions())),
        Err(e) if is_absent(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Stages one file beside `target`: a temporary with the target's permissions, holding `text` synced to disk. Its
/// path, pushed onto `staged` as soon as it exists, so a failure part way removes it too.
fn stage(staged: &mut Vec<(String, String)>, target: &str, text: &str) -> std::io::Result<()> {
    let permissions = target_permissions(target)?;
    let (temporary, mut out) = create_temporary(target, permissions.as_ref())?;
    staged.push((temporary, target.to_string()));
    out.write_all(text.as_bytes())?;
    out.sync_all()
}

/// Removes the staged temporaries from `first` on (best effort: the failure being reported wins).
fn remove_staged(staged: &[(String, String)], first: usize) {
    for (temporary, _) in &staged[first..] {
        let _ = std::fs::remove_file(temporary);
    }
}

/// Syncs the directory of each target once, so the renames reach the disk (best effort: a platform that cannot open
/// a directory, or a file system that cannot sync one, leaves the batch as written).
fn sync_directories(targets: &[String]) {
    let mut done: Vec<&Path> = Vec::new();
    for target in targets {
        let dir = match Path::new(target).parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        if done.contains(&dir) {
            continue;
        }
        done.push(dir);
        if let Ok(dir) = std::fs::File::open(dir) {
            let _ = dir.sync_all();
        }
    }
}

impl DocumentWriter for FileWriter {
    fn write(&self, files: &[FileWrite]) -> Result<(), WriteError> {
        let targets: Vec<String> = files
            .iter()
            .map(|file| real_target(&file.resolved_path))
            .collect();
        refuse_one_file_twice(files, &targets)?;
        let current = targets
            .iter()
            .map(|target| current_text(target))
            .collect::<Result<Vec<_>, _>>()?;
        check_lost_updates(files, &current)?;
        // Stage every file; on the first failure remove what was staged, with nothing replaced.
        let mut staged: Vec<(String, String)> = Vec::new(); // (temporary, target)
        for (file, target) in files.iter().zip(&targets) {
            if let Err(e) = stage(&mut staged, target, &file.text) {
                remove_staged(&staged, 0);
                return Err(failure("cannot stage", target, e));
            }
        }
        // Rename each over its target in batch order; a failure here can leave earlier files replaced.
        for (i, (temporary, target)) in staged.iter().enumerate() {
            if let Err(e) = std::fs::rename(temporary, target) {
                remove_staged(&staged, i);
                return Err(failure("cannot replace", target, e));
            }
        }
        sync_directories(&targets);
        Ok(())
    }
}

/// Change notices from the local file system (spec 4.3, 4.4), through the `notify` crate (inotify on Linux, FSEvents on
/// macOS, ReadDirectoryChangesW on Windows). Each start watches the directory of every target, not its
/// subdirectories, and notifies for a name of interest: a file read, a file a path spec names, or a name a glob
/// matches. A write closed (`Access(Close(Write))`) or a rename into a name of interest (`Modify(Name(To))`, or the
/// destination of `Modify(Name(Both))`) is [`NoticeKind::Finished`](crate::NoticeKind::Finished): the end of a save.
/// Any other `Modify`, a `Create`, a `Remove`, and a rename away from a name (`Modify(Name(From))`, the source of
/// `Both`, or `Name(Any)` where the platform cannot tell the direction) is
/// [`NoticeKind::Changed`](crate::NoticeKind::Changed): the middle of a save, which the watch takes only once two
/// looks agree, as is an overflow of the platform's queue (a rescan). A directory that cannot be watched (a missing one) gives no notices: the watch looks every check
/// anyway. Only with the cargo feature `watch`.
#[cfg(feature = "watch")]
pub fn file_notices() -> Arc<dyn crate::io::ChangeNotices> {
    Arc::new(notices::FileNotices)
}

#[cfg(feature = "watch")]
mod notices {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use notify::event::{AccessKind, AccessMode, EventKind, ModifyKind, RenameMode};
    use notify::{RecommendedWatcher, RecursiveMode, Watcher};

    use crate::io::{
        directory_of, glob_match, has_glob, join, ChangeNotices, NoticeHandle, NoticeTargets,
        Notify, PortError,
    };
    use crate::NoticeKind;

    pub(super) struct FileNotices;

    /// The names of interest in one directory: exact names, and glob patterns of the last segment.
    #[derive(Default)]
    struct Interest {
        names: Vec<String>,
        patterns: Vec<String>,
    }

    impl Interest {
        fn matches(&self, name: &str) -> bool {
            self.names.iter().any(|n| n == name)
                || self.patterns.iter().any(|p| glob_match(p, name))
        }
    }

    /// A directory as the watcher is given it, and the key its events are found under: the canonical path when there
    /// is one (FSEvents reports canonical paths), else the path as written.
    fn directory(path: &str) -> PathBuf {
        let dir = directory_of(path);
        PathBuf::from(if dir.is_empty() { "." } else { dir })
    }

    fn key(dir: &Path) -> PathBuf {
        std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
    }

    /// What an event says about its path at `index`: a write finished there (closed after writing, or renamed into
    /// it: a rename's `Both` lists the source, then the destination), or it changed (written, created, removed,
    /// renamed away: the middle of a save). Access without a write says nothing about the text.
    fn kind_of(kind: &EventKind, index: usize) -> Option<NoticeKind> {
        match kind {
            EventKind::Access(AccessKind::Close(AccessMode::Write))
            | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => Some(NoticeKind::Finished),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if index == 1 => {
                Some(NoticeKind::Finished)
            }
            EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_) => {
                Some(NoticeKind::Changed)
            }
            _ => None,
        }
    }

    struct Handle(#[allow(dead_code)] RecommendedWatcher);

    impl NoticeHandle for Handle {
        fn close(self: Box<Self>) {
            // Dropping the watcher stops its notices.
        }
    }

    impl ChangeNotices for FileNotices {
        fn start(
            &self,
            targets: &NoticeTargets,
            notify: Notify,
        ) -> Result<Box<dyn NoticeHandle>, PortError> {
            let mut interest: BTreeMap<PathBuf, (PathBuf, Interest)> = BTreeMap::new();
            fn entry<'a>(
                interest: &'a mut BTreeMap<PathBuf, (PathBuf, Interest)>,
                path: &str,
            ) -> &'a mut Interest {
                let dir = directory(path);
                &mut interest
                    .entry(key(&dir))
                    .or_insert_with(|| (dir, Interest::default()))
                    .1
            }
            for path in targets.reads() {
                let name = &path[directory_of(path).len()..];
                entry(&mut interest, path).names.push(name.to_string());
            }
            for watched in targets.specs() {
                // The file source's own rule: the spec joined to the directory of its parent path.
                let path = join(watched.parent_path(), watched.spec());
                let name = path[directory_of(&path).len()..].to_string();
                let found = entry(&mut interest, &path);
                if has_glob(&name) {
                    found.patterns.push(name);
                } else {
                    found.names.push(name);
                }
            }
            let dirs: Vec<PathBuf> = interest.values().map(|(dir, _)| dir.clone()).collect();
            let interest: BTreeMap<PathBuf, Interest> =
                interest.into_iter().map(|(k, (_, i))| (k, i)).collect();
            let mut watcher =
                notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                    let Ok(event) = event else {
                        return;
                    };
                    if event.need_rescan() {
                        // The platform's queue overflowed: anything may have changed.
                        notify(NoticeKind::Changed);
                        return;
                    }
                    let of_interest = |path: &Path| {
                        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                            return false;
                        };
                        let parent = if parent.as_os_str().is_empty() {
                            Path::new(".")
                        } else {
                            parent
                        };
                        interest
                            .get(&key(parent))
                            .is_some_and(|i| i.matches(&name.to_string_lossy()))
                    };
                    // The strongest kind among the paths of interest (finished over changed).
                    let kind = event
                        .paths
                        .iter()
                        .enumerate()
                        .filter(|(_, path)| of_interest(path))
                        .filter_map(|(index, _)| kind_of(&event.kind, index))
                        .max_by_key(|kind| matches!(kind, NoticeKind::Finished));
                    if let Some(kind) = kind {
                        notify(kind);
                    }
                })
                .map_err(|e| PortError(format!("cannot start file notices: {e}")))?;
            for dir in dirs {
                // A directory that cannot be watched (a missing one) gives no notices: the clock still looks.
                let _ = watcher.watch(&dir, RecursiveMode::NonRecursive);
            }
            Ok(Box::new(Handle(watcher)))
        }
    }
}
