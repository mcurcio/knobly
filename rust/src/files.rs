//! A document source over the local file system (spec 4.2, 4.3): paths join and globs match as in
//! [`crate::io::memory_source`].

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
