use super::history::CopySource;
use super::shared::{
    ExportState, create_dir_all_no_symlink, ensure_no_symlink_prefix, is_symlink_like,
    prepare_delta,
};
use super::*;
use tempfile::TempPath;

/// Applies `update`/`switch`/`replay`-style editor drives to a filesystem directory.
///
/// `FsEditor` is a thin "export" helper: it materializes files and directories,
/// but it does **not** implement a full Subversion working copy.
///
/// ## Notes
///
/// - Paths from the server are treated as repository-relative (`/`-separated)
///   and are validated to avoid directory traversal.
/// - Writes are refused beneath symlinks (or Windows reparse points) under
///   `root`, to avoid writing outside the export directory.
/// - Text deltas are applied to the current on-disk file as the base. For a
///   fresh export, use a report with `start_empty = true` so servers typically
///   send fulltext deltas.
/// - Supply a [snapshot](Self::with_snapshot) for historical copies. Without
///   one, directory copies fail and local file copies require matching server
///   checksums. For automatic remote resolution, see
///   [`TokioFsEditor::with_history_client`].
/// - This editor uses blocking `std::fs` APIs. If you need async filesystem I/O,
///   see [`TokioFsEditor`].
#[derive(Debug)]
pub struct FsEditor {
    state: ExportState,
    pending_files: HashMap<String, PendingFile>,
}

impl FsEditor {
    /// Creates a filesystem editor rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            state: ExportState::new(root),
            pending_files: HashMap::new(),
        }
    }

    /// Uses an immutable, raw export of the repository root at `revision`
    /// to resolve copy sources, including the base of file deltas.
    ///
    /// Register one snapshot per revision needed by the edit. The snapshot
    /// must be trusted, outside the destination and free of symlinks. Source
    /// paths are always relative to this root, regardless of the strip prefix.
    #[must_use]
    pub fn with_snapshot(mut self, revision: u64, root: impl Into<PathBuf>) -> Self {
        self.state.snapshots.insert(revision, root.into());
        self
    }

    /// Returns the export root directory.
    pub fn root(&self) -> &Path {
        self.state.root()
    }

    /// Strips `prefix` from incoming editor paths if present.
    ///
    /// This is useful when the server emits repository-relative paths, but the
    /// caller wants `root` to correspond to a specific subtree (for example
    /// exporting `trunk/` into an empty directory).
    #[must_use]
    pub fn with_strip_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.state = self.state.with_strip_prefix(prefix);
        self
    }

    pub(super) fn repo_path_to_fs(
        &self,
        path: &str,
        allow_empty: bool,
    ) -> Result<PathBuf, SvnError> {
        self.state.repo_path_to_fs(path, allow_empty)
    }
}

impl Default for FsEditor {
    fn default() -> Self {
        Self::new(".")
    }
}

impl EditorEventHandler for FsEditor {
    fn on_event(&mut self, event: EditorEvent) -> Result<(), SvnError> {
        match event {
            EditorEvent::TargetRev { .. } => Ok(()),
            EditorEvent::OpenRoot { token, .. } => {
                create_dir_all_no_symlink(self.state.root(), self.state.root())?;
                self.state.open_root(token)?;
                Ok(())
            }
            EditorEvent::AddDir {
                path,
                parent_token,
                child_token,
                copy_from,
                ..
            } => {
                self.state.ensure_dir_token(&parent_token)?;
                let dir = self.repo_path_to_fs(&path, true)?;
                if let Some((source, rev)) = copy_from {
                    let snapshot =
                        self.state
                            .snapshots
                            .get(rev, &source, true)?
                            .ok_or_else(|| {
                                SvnError::Protocol(format!(
                                    "missing directory copy source at r{rev}"
                                ))
                            })?;
                    snapshot.copy_tree(self.root(), &dir)?;
                } else {
                    create_dir_all_no_symlink(self.state.root(), &dir)?;
                }
                self.state.open_dir(child_token, dir)?;
                Ok(())
            }
            EditorEvent::OpenDir {
                path,
                parent_token,
                child_token,
                ..
            } => {
                self.state.ensure_dir_token(&parent_token)?;
                let dir = self.repo_path_to_fs(&path, true)?;
                create_dir_all_no_symlink(self.state.root(), &dir)?;
                self.state.open_dir(child_token, dir)?;
                Ok(())
            }
            EditorEvent::CloseDir { dir_token } => {
                self.state.close_dir(&dir_token)?;
                Ok(())
            }
            EditorEvent::DeleteEntry {
                path, dir_token, ..
            } => {
                self.state.ensure_dir_token(&dir_token)?;
                let fs_path = self.repo_path_to_fs(&path, false)?;
                if let Some(parent) = fs_path.parent() {
                    ensure_no_symlink_prefix(self.state.root(), parent)?;
                }
                match std::fs::symlink_metadata(&fs_path) {
                    Ok(meta) if is_symlink_like(&meta) => {
                        if meta.is_dir() {
                            std::fs::remove_dir(&fs_path)?;
                        } else {
                            std::fs::remove_file(&fs_path)?;
                        }
                    }
                    Ok(meta) if meta.is_dir() => {
                        std::fs::remove_dir_all(&fs_path)?;
                    }
                    Ok(_) => {
                        std::fs::remove_file(&fs_path)?;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
                Ok(())
            }
            EditorEvent::AbsentDir { parent_token, .. }
            | EditorEvent::AbsentFile { parent_token, .. } => {
                self.state.ensure_dir_token(&parent_token)?;
                Ok(())
            }
            EditorEvent::AddFile {
                path,
                dir_token,
                file_token,
                copy_from,
                ..
            } => {
                self.state.ensure_dir_token(&dir_token)?;
                let file_path = self.repo_path_to_fs(&path, false)?;
                if let Some(parent) = file_path.parent() {
                    create_dir_all_no_symlink(self.state.root(), parent)?;
                }
                let copy_from = if let Some((source, rev)) = copy_from {
                    Some(
                        if let Some(snapshot) = self.state.snapshots.get(rev, &source, false)? {
                            snapshot.stage_file(&file_path)?
                        } else {
                            CopySource::Local(self.repo_path_to_fs(&source, false)?)
                        },
                    )
                } else {
                    None
                };
                self.state
                    .track_file(file_token, file_path, copy_from, true)?;
                Ok(())
            }
            EditorEvent::OpenFile {
                path,
                dir_token,
                file_token,
                ..
            } => {
                self.state.ensure_dir_token(&dir_token)?;
                let file_path = self.repo_path_to_fs(&path, false)?;
                if let Some(parent) = file_path.parent() {
                    create_dir_all_no_symlink(self.state.root(), parent)?;
                }
                self.state.track_file(file_token, file_path, None, false)?;
                Ok(())
            }
            EditorEvent::ApplyTextDelta {
                file_token,
                base_checksum,
            } => {
                let file = self.state.file(&file_token)?;
                if self.pending_files.contains_key(&file_token) {
                    return Err(SvnError::Protocol("duplicate apply-textdelta".into()));
                }
                let expected = base_checksum.as_deref();
                let (base, output) =
                    prepare_delta(self.root(), &file.dest, file.base(expected), expected)?;
                let applier = TextDeltaApplierFileSync::new(base)?;
                let (out, tmp) = output.into_parts();
                self.pending_files.insert(
                    file_token,
                    PendingFile {
                        tmp,
                        out,
                        applier: Some(applier),
                    },
                );
                Ok(())
            }
            EditorEvent::TextDeltaChunk { file_token, chunk } => {
                let pending = self.pending_files.get_mut(&file_token).ok_or_else(|| {
                    SvnError::Protocol("textdelta-chunk without apply-textdelta".into())
                })?;

                let applier = pending.applier.as_mut().ok_or_else(|| {
                    SvnError::Protocol("textdelta-chunk after textdelta-end".into())
                })?;
                applier.push(&chunk, &mut pending.out)?;
                Ok(())
            }
            EditorEvent::TextDeltaEnd { file_token } => {
                let pending = self.pending_files.get_mut(&file_token).ok_or_else(|| {
                    SvnError::Protocol("textdelta-end without apply-textdelta".into())
                })?;

                let applier = pending
                    .applier
                    .take()
                    .ok_or_else(|| SvnError::Protocol("duplicate textdelta-end".into()))?;
                applier.finish(&mut pending.out)?;
                Ok(())
            }
            EditorEvent::ChangeFileProp {
                file_token,
                name,
                value,
            } => self.state.change_file_prop(&file_token, &name, value),
            EditorEvent::ChangeDirProp { dir_token, .. } => {
                self.state.ensure_dir_token(&dir_token)?;
                Ok(())
            }
            EditorEvent::CloseFile {
                file_token,
                text_checksum,
            } => {
                let file = self.state.take_file(&file_token)?;
                let staged = if let Some(mut pending) = self.pending_files.remove(&file_token) {
                    if pending.applier.is_some() {
                        return Err(SvnError::Protocol("close-file before textdelta-end".into()));
                    }
                    pending.out.flush()?;
                    Some(pending.tmp)
                } else {
                    None
                };
                file.install(self.root(), staged, text_checksum.as_deref())
            }
            EditorEvent::CloseEdit => {
                if !self.pending_files.is_empty() {
                    return Err(SvnError::Protocol(
                        "close-edit with pending textdeltas".into(),
                    ));
                }
                self.state.reset();
                Ok(())
            }
            EditorEvent::AbortEdit => {
                self.pending_files.clear();
                self.state.reset();
                Ok(())
            }
            EditorEvent::FinishReplay | EditorEvent::RevProps { .. } => Ok(()),
        }
    }
}

#[derive(Debug)]
struct PendingFile {
    tmp: TempPath,
    out: std::fs::File,
    applier: Option<TextDeltaApplierFileSync>,
}
