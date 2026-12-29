use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;

use similar::TextDiff;

use crate::path::{join, validate_rel_dir_path, validate_rel_path};
use crate::url::join_url_path;
use crate::{
    AsyncEditorEventHandler, Depth, DiffOptions, DirentField, EditorEvent, NodeKind, RaSvnSession,
    Report, ReportCommand, SvnError,
};

impl RaSvnSession {
    /// Compares two files or directory trees, possibly at different paths.
    ///
    /// Paths are relative to the session URL. Pass `""` for its root. Directory
    /// comparisons ask the server which files changed before downloading their
    /// contents. Output is ordered by relative path and omits empty directories
    /// and property-only changes. `max_bytes` applies to each downloaded file.
    ///
    /// Headers use `path@revision` or `/dev/null` for a missing side. Binary
    /// files (binary `svn:mime-type`, NUL bytes or invalid UTF-8) produce a
    /// one-line summary. If both paths are absent the result is empty.
    ///
    /// ```no_run
    /// use svn::RaSvnSession;
    ///
    /// async fn changes(session: &mut RaSvnSession) -> svn::Result<String> {
    ///     session.diff_unified("trunk", 42, "branches/release", 50, 1_048_576).await
    /// }
    /// ```
    pub async fn diff_unified(
        &mut self,
        old_path: &str,
        old_rev: u64,
        new_path: &str,
        new_rev: u64,
        max_bytes: u64,
    ) -> Result<String, SvnError> {
        let old_path = validate_rel_dir_path(old_path)?;
        let new_path = validate_rel_dir_path(new_path)?;
        let old = self.check_path(&old_path, Some(old_rev)).await?;
        let new = self.check_path(&new_path, Some(new_rev)).await?;
        let mut files = BTreeMap::<String, Change>::new();
        if old == new && matches!(old, NodeKind::Dir | NodeKind::File) {
            let options = DiffOptions::new(
                &old_path,
                join_url_path(&self.client().base_url().url, &new_path),
                Depth::Infinity,
            )
            .with_rev(new_rev)
            .ignore_ancestry()
            .with_text_deltas(false);
            let mut report = Report::new();
            report
                .push(ReportCommand::SetPath {
                    path: String::new(),
                    rev: old_rev,
                    start_empty: false,
                    lock_token: None,
                    depth: Depth::Infinity,
                })
                .finish();
            let mut changes = Changes::default();
            self.diff_with_async_handler(&options, &report, &mut changes)
                .await?;

            for (path, change) in changes.files {
                files.insert(relative(&old_path, &path)?.to_owned(), change);
            }
            // A deleted directory is reported only once, with no child edits.
            for path in changes.deleted {
                relative(&old_path, &path)?;
                let kind = self.check_path(&path, Some(old_rev)).await?;
                for file in self.files_at(&path, old_rev, kind).await? {
                    files
                        .entry(relative(&old_path, &file)?.to_owned())
                        .or_default()
                        .old = true;
                }
            }
        } else {
            for file in self.files_at(&old_path, old_rev, old).await? {
                files
                    .entry(relative(&old_path, &file)?.to_owned())
                    .or_default()
                    .old = true;
            }
            for file in self.files_at(&new_path, new_rev, new).await? {
                files
                    .entry(relative(&new_path, &file)?.to_owned())
                    .or_default()
                    .new = true;
            }
        }

        let mut patch = String::new();
        for (suffix, change) in files {
            let left = if change.old {
                self.diff_side(&join(&old_path, &suffix), old_rev, max_bytes)
                    .await?
            } else {
                Side::missing()
            };
            let right = if change.new {
                self.diff_side(&join(&new_path, &suffix), new_rev, max_bytes)
                    .await?
            } else {
                Side::missing()
            };
            patch.push_str(&left.compare(&right));
        }
        Ok(patch)
    }

    /// Computes a unified diff for a file present at both revisions.
    ///
    /// This text-only method decodes UTF-8 lossily. For binary files, additions,
    /// deletions or different paths use [`Self::diff_unified`].
    pub async fn diff_file_unified(
        &mut self,
        path: &str,
        old_rev: u64,
        new_rev: u64,
        max_bytes: u64,
    ) -> Result<String, SvnError> {
        let old = self.get_file_bytes(path, old_rev, max_bytes).await?;
        let new = self.get_file_bytes(path, new_rev, max_bytes).await?;
        Ok(unified(
            &format!("{path}@{old_rev}"),
            &String::from_utf8_lossy(&old),
            &format!("{path}@{new_rev}"),
            &String::from_utf8_lossy(&new),
        ))
    }

    async fn files_at(
        &mut self,
        path: &str,
        rev: u64,
        kind: NodeKind,
    ) -> Result<Vec<String>, SvnError> {
        let mut files = Vec::new();
        let mut pending = vec![(path.to_owned(), kind)];
        while let Some((path, kind)) = pending.pop() {
            match kind {
                NodeKind::File => files.push(path),
                NodeKind::Dir => {
                    let entries = self
                        .list_dir_with_fields(&path, Some(rev), &[DirentField::Kind])
                        .await?;
                    for entry in entries.entries {
                        if entry.name.contains(['/', '\\'])
                            || validate_rel_path(&entry.name)? != entry.name
                        {
                            return Err(SvnError::Protocol(
                                "invalid directory entry in diff".into(),
                            ));
                        }
                        pending.push((entry.path, entry.kind));
                    }
                }
                NodeKind::None => {}
                NodeKind::Unknown => {
                    return Err(SvnError::Protocol(format!(
                        "unknown node kind for {path}@{rev}"
                    )));
                }
            }
        }
        Ok(files)
    }

    async fn diff_side(&mut self, path: &str, rev: u64, max_bytes: u64) -> Result<Side, SvnError> {
        let mut bytes = Vec::new();
        let file = self
            .get_file_with_result(path, rev, true, &mut bytes, max_bytes)
            .await?;
        let binary = file
            .props
            .get("svn:mime-type")
            .is_some_and(|mime| binary_mime(mime));
        Ok(Side {
            label: format!("{path}@{rev}"),
            bytes,
            binary,
        })
    }
}

fn relative<'a>(root: &str, path: &'a str) -> Result<&'a str, SvnError> {
    if root.is_empty() || path == root {
        return Ok(&path[root.len()..]);
    }
    path.strip_prefix(root)
        .and_then(|tail| tail.strip_prefix('/'))
        .ok_or_else(|| SvnError::Protocol(format!("diff path {path:?} outside target {root:?}")))
}

#[derive(Default)]
struct Change {
    old: bool,
    new: bool,
}

#[derive(Default)]
struct Changes {
    files: BTreeMap<String, Change>,
    deleted: Vec<String>,
    open: HashMap<String, String>,
}

impl AsyncEditorEventHandler for Changes {
    fn on_event<'a>(
        &'a mut self,
        event: EditorEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), SvnError>> + Send + 'a>> {
        Box::pin(async move {
            match event {
                EditorEvent::AddFile { path, .. } => {
                    self.files.entry(path).or_default().new = true;
                }
                EditorEvent::OpenFile {
                    path, file_token, ..
                } => {
                    self.open.insert(file_token, path);
                }
                EditorEvent::ApplyTextDelta { file_token, .. } => {
                    // An open file with property changes alone needs no content.
                    if let Some(path) = self.open.remove(&file_token) {
                        self.files.insert(
                            path,
                            Change {
                                old: true,
                                new: true,
                            },
                        );
                    }
                }
                EditorEvent::CloseFile { file_token, .. } => {
                    self.open.remove(&file_token);
                }
                EditorEvent::DeleteEntry { path, .. } => self.deleted.push(path),
                EditorEvent::AbsentFile { path, .. } | EditorEvent::AbsentDir { path, .. } => {
                    return Err(SvnError::Protocol(format!("diff path unavailable: {path}")));
                }
                _ => {}
            }
            Ok(())
        })
    }
}

struct Side {
    label: String,
    bytes: Vec<u8>,
    binary: bool,
}

impl Side {
    fn missing() -> Self {
        Self {
            label: "/dev/null".to_owned(),
            bytes: Vec::new(),
            binary: false,
        }
    }

    fn text(&self) -> Option<&str> {
        if self.binary || self.bytes.contains(&0) {
            return None;
        }
        str::from_utf8(&self.bytes).ok()
    }

    fn compare(&self, other: &Self) -> String {
        if self.bytes == other.bytes {
            return if self.label == "/dev/null" || other.label == "/dev/null" {
                format!("--- {}\n+++ {}\n", self.label, other.label)
            } else {
                String::new()
            };
        }
        match (self.text(), other.text()) {
            (Some(old), Some(new)) => unified(&self.label, old, &other.label, new),
            _ => format!("Binary files {} and {} differ\n", self.label, other.label),
        }
    }
}

fn binary_mime(mime: &[u8]) -> bool {
    let mime = mime
        .split(|&b| b == b';' || b.is_ascii_whitespace())
        .next()
        .unwrap_or_default();
    !mime.starts_with(b"text/") && !matches!(mime, b"image/x-xbitmap" | b"image/x-xpixmap")
}

fn unified(old_name: &str, old: &str, new_name: &str, new: &str) -> String {
    TextDiff::from_lines(old, new)
        .unified_diff()
        .header(old_name, new_name)
        .to_string()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn file(label: &str, bytes: &[u8]) -> Side {
        Side {
            label: label.into(),
            bytes: bytes.to_vec(),
            binary: false,
        }
    }

    #[test]
    fn file_headers_identify_both_paths_and_missing_files() {
        let old = file("trunk/a@1", b"old\n");
        let new = file("branch/b@2", b"new\n");
        let empty = file("empty@3", b"");
        assert_eq!(
            old.compare(&new),
            "--- trunk/a@1\n+++ branch/b@2\n@@ -1 +1 @@\n-old\n+new\n"
        );
        assert_eq!(
            old.compare(&Side::missing()),
            "--- trunk/a@1\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"
        );
        assert_eq!(
            Side::missing().compare(&new),
            "--- /dev/null\n+++ branch/b@2\n@@ -0,0 +1 @@\n+new\n"
        );
        assert_eq!(
            Side::missing().compare(&empty),
            "--- /dev/null\n+++ empty@3\n"
        );
        assert_eq!(empty.compare(&file("other@4", b"")), "");
    }

    #[test]
    fn binary_content_is_never_rendered_as_lossy_text() {
        let mut declared = file("file@1", b"valid UTF-8");
        declared.binary = binary_mime(b"application/octet-stream");
        for side in [file("file@1", b"x\0y"), file("file@1", b"\xff"), declared] {
            assert_eq!(
                side.compare(&Side::missing()),
                "Binary files file@1 and /dev/null differ\n"
            );
            assert_eq!(side.compare(&side), "");
        }
        assert!(!binary_mime(b"text/plain; charset=utf-8"));
        assert!(!binary_mime(b"image/x-xbitmap"));
    }

    #[test]
    fn paths_are_mapped_by_component_including_the_session_root() {
        let path = relative("a/b", "a/b/nested/file").unwrap();
        assert_eq!(join("new", path), "new/nested/file");
        assert_eq!(join("", path), "nested/file");
        assert_eq!(relative("", "trunk/file").unwrap(), "trunk/file");
        assert_eq!(join("file", ""), "file");
        assert!(relative("a/b", "a/bad/file").is_err());
    }

    #[test]
    fn directory_changes_skip_files_with_only_property_edits() {
        crate::test_support::run_async(async {
            let mut changes = Changes::default();
            for token in ["props", "text"] {
                changes
                    .on_event(EditorEvent::OpenFile {
                        path: format!("trunk/{token}"),
                        dir_token: "dir".into(),
                        file_token: token.into(),
                        rev: Some(1),
                    })
                    .await
                    .unwrap();
                changes
                    .on_event(EditorEvent::ChangeFileProp {
                        file_token: token.into(),
                        name: "key".into(),
                        value: Some(b"value".to_vec()),
                    })
                    .await
                    .unwrap();
            }
            changes
                .on_event(EditorEvent::ApplyTextDelta {
                    file_token: "text".into(),
                    base_checksum: None,
                })
                .await
                .unwrap();
            assert_eq!(changes.files.len(), 1);
            let change = &changes.files["trunk/text"];
            assert!(change.old && change.new);
        });
    }
}
