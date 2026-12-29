use super::history::{CopySource, RepositoryHistory, blocking};
use super::shared::{
    ExportState, create_dir_all_no_symlink_async, ensure_no_symlink_prefix_async, is_symlink_like,
    prepare_delta,
};
use super::*;
use tempfile::TempPath;

/// Applies `update`/`switch`/`replay`-style editor drives to a filesystem directory
/// using async `tokio::fs` I/O.
///
/// This editor implements [`AsyncEditorEventHandler`], so it can be driven via
/// methods like [`crate::RaSvnSession::update_with_async_handler`].
///
/// Like [`FsEditor`], it refuses writes through symlinks (or Windows reparse
/// points) under `root`. Supply a [snapshot](Self::with_snapshot) or a
/// [client](Self::with_history_client) for historical copies. An unverified
/// local file is never used as a historical base without a matching checksum.
#[derive(Debug)]
pub struct TokioFsEditor {
    pub(super) state: ExportState,
    history: Option<Box<RepositoryHistory>>,
    pending_files: HashMap<String, PendingFileAsync>,
}

impl TokioFsEditor {
    /// Creates a filesystem editor rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            state: ExportState::new(root),
            history: None,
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

    /// Fetches historical copy sources on a separate connection to this
    /// repository. The connection opens on demand and is reused. A registered
    /// [snapshot](Self::with_snapshot) takes precedence for its revision.
    #[must_use]
    pub fn with_history_client(mut self, client: RaSvnClient) -> Self {
        self.history = Some(Box::new(RepositoryHistory::new(client, None)));
        self
    }

    pub(super) fn with_history_session(mut self, session: &RaSvnSession) -> Self {
        self.history = Some(Box::new(RepositoryHistory::new(
            session.client().clone(),
            session.repos_uuid(),
        )));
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

impl Default for TokioFsEditor {
    fn default() -> Self {
        Self::new(".")
    }
}

impl AsyncEditorEventHandler for TokioFsEditor {
    fn on_event<'a>(
        &'a mut self,
        event: EditorEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), SvnError>> + Send + 'a>> {
        Box::pin(async move {
            match event {
                EditorEvent::TargetRev { .. } => Ok(()),
                EditorEvent::OpenRoot { token, .. } => {
                    create_dir_all_no_symlink_async(self.state.root(), self.state.root()).await?;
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
                        let source = validate_rel_dir_path_ref(&source)?;
                        if let Some(snapshot) = self.state.snapshots.get(rev, &source, true)? {
                            let (root, dst) = (self.root().to_path_buf(), dir.clone());
                            blocking(move || snapshot.copy_tree(&root, &dst)).await?;
                        } else if let Some(history) = &mut self.history {
                            history
                                .copy_tree(
                                    &source,
                                    rev,
                                    self.state.root().to_path_buf(),
                                    dir.clone(),
                                )
                                .await?;
                        } else {
                            return Err(SvnError::Protocol(format!(
                                "missing directory copy source at r{rev}"
                            )));
                        }
                    } else {
                        create_dir_all_no_symlink_async(self.state.root(), &dir).await?;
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
                    create_dir_all_no_symlink_async(self.state.root(), &dir).await?;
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
                        ensure_no_symlink_prefix_async(self.state.root(), parent).await?;
                    }
                    match tokio::fs::symlink_metadata(&fs_path).await {
                        Ok(meta) if is_symlink_like(&meta) => {
                            if meta.is_dir() {
                                tokio::fs::remove_dir(&fs_path).await?;
                            } else {
                                tokio::fs::remove_file(&fs_path).await?;
                            }
                        }
                        Ok(meta) if meta.is_dir() => {
                            tokio::fs::remove_dir_all(&fs_path).await?;
                        }
                        Ok(_) => {
                            tokio::fs::remove_file(&fs_path).await?;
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
                        create_dir_all_no_symlink_async(self.state.root(), parent).await?;
                    }
                    let copy_from = if let Some((source, rev)) = copy_from {
                        let source = crate::path::validate_rel_path_ref(&source)?;
                        Some(
                            if let Some(snapshot) = self.state.snapshots.get(rev, &source, false)? {
                                let dst = file_path.clone();
                                blocking(move || snapshot.stage_file(&dst)).await?
                            } else if let Some(history) = &mut self.history {
                                CopySource::Historical(
                                    history.stage_file(&source, rev, file_path.clone()).await?.0,
                                )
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
                        create_dir_all_no_symlink_async(self.state.root(), parent).await?;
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
                    let root = self.root().to_path_buf();
                    let dest = file.dest.clone();
                    let base = file.base(base_checksum.as_deref()).map(Path::to_path_buf);
                    let (base, output) = blocking(move || {
                        prepare_delta(&root, &dest, base.as_deref(), base_checksum.as_deref())
                    })
                    .await?;
                    let applier =
                        TextDeltaApplierFile::new(base.map(tokio::fs::File::from_std)).await?;
                    let (out, tmp) = output.into_parts();
                    self.pending_files.insert(
                        file_token,
                        PendingFileAsync {
                            tmp,
                            out: tokio::fs::File::from_std(out),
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
                    applier.push(&chunk, &mut pending.out).await?;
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
                    applier.finish(&mut pending.out).await?;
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
                            return Err(SvnError::Protocol(
                                "close-file before textdelta-end".into(),
                            ));
                        }
                        pending.out.flush().await?;
                        drop(pending.out);
                        Some(pending.tmp)
                    } else {
                        None
                    };
                    let root = self.root().to_path_buf();
                    blocking(move || file.install(&root, staged, text_checksum.as_deref())).await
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
        })
    }
}

#[derive(Debug)]
struct PendingFileAsync {
    tmp: TempPath,
    out: tokio::fs::File,
    applier: Option<TextDeltaApplierFile>,
}
