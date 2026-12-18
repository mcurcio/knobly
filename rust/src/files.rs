//! A document source over the local file system (spec 4.2, 4.3): paths join and globs match as in
//! [`crate::io::memory_source`]. With the cargo feature `watch`, [`file_notices`]: the file system's own change
//! notices for a watch (spec 4.4).

use std::io::ErrorKind;
use std::sync::Arc;

use crate::io::{directory_of, glob_match, has_glob, join, DocumentSource, LoadContext, PortError};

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
