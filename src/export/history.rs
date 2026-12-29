//! Resolve editor copy sources at their declared repository revision.
use super::shared::{
    copy_regular_file, create_dir_all_no_symlink, ensure_no_symlink_prefix, file_exists_no_symlink,
    is_symlink_like, map_repo_path_to_fs, verify_checksum_async,
};
use super::*;
use crate::{Depth, PropertyList, SvnUrl};
use tempfile::{NamedTempFile, TempPath};

/// Verified sources are staged next to the destination until close-file.
/// A path in the mutable export tree is only usable with a matching checksum.
#[derive(Debug)]
pub(super) enum CopySource {
    Historical(TempPath),
    Local(PathBuf),
}

#[derive(Debug, Default)]
pub(super) struct Snapshots(HashMap<u64, PathBuf>);

impl Snapshots {
    pub(super) fn insert(&mut self, revision: u64, root: PathBuf) {
        self.0.insert(revision, root);
    }

    pub(super) fn get(
        &self,
        revision: u64,
        path: &str,
        is_dir: bool,
    ) -> Result<Option<Snapshot>, SvnError> {
        self.0
            .get(&revision)
            .map(|root| {
                Ok(Snapshot {
                    root: root.clone(),
                    path: map_repo_path_to_fs(root, None, path, is_dir)?,
                })
            })
            .transpose()
    }
}

pub(super) struct Snapshot {
    root: PathBuf,
    path: PathBuf,
}

impl Snapshot {
    pub(super) fn stage_file(&self, dest: &Path) -> Result<CopySource, SvnError> {
        if !file_exists_no_symlink(&self.root, &self.path)? {
            return Err(SvnError::Protocol(
                "file missing from historical snapshot".into(),
            ));
        }
        let tmp = new_file(dest)?;
        copy_regular_file(&self.path, tmp.as_file())?;
        Ok(CopySource::Historical(tmp.into_temp_path()))
    }

    pub(super) fn copy_tree(&self, root: &Path, dest: &Path) -> Result<(), SvnError> {
        ensure_no_symlink_prefix(&self.root, &self.path)?;
        let source = self.path.canonicalize()?;
        let target = prepare_directory(root, dest)?;
        if target.path().canonicalize()?.starts_with(&source) {
            return Err(SvnError::InvalidPath("snapshot overlaps export".into()));
        }

        let mut dirs = vec![(source, target.path().to_path_buf())];
        while let Some((src, dst)) = dirs.pop() {
            for entry in std::fs::read_dir(src)? {
                let entry = entry?;
                let meta = std::fs::symlink_metadata(entry.path())?;
                if is_symlink_like(&meta) || !(meta.is_file() || meta.is_dir()) {
                    return Err(SvnError::InvalidPath(
                        "snapshot must contain only regular files and directories".into(),
                    ));
                }
                let path = dst.join(entry.file_name());
                if meta.is_dir() {
                    std::fs::create_dir(&path)?;
                    dirs.push((entry.path(), path));
                } else {
                    copy_regular_file(&entry.path(), &File::create_new(path)?)?;
                }
            }
        }
        install_directory(target, dest)
    }
}

pub(super) fn new_file(dest: &Path) -> Result<NamedTempFile, SvnError> {
    let parent = dest
        .parent()
        .ok_or_else(|| SvnError::InvalidPath("file has no parent".into()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o666))
            .tempfile_in(parent)?)
    }
    #[cfg(not(unix))]
    {
        Ok(NamedTempFile::new_in(parent)?)
    }
}

fn prepare_directory(root: &Path, dest: &Path) -> Result<tempfile::TempDir, SvnError> {
    if let Some(parent) = dest.parent()
        && dest != root
    {
        create_dir_all_no_symlink(root, parent)?;
    }
    ensure_no_symlink_prefix(root, dest)?;
    if dest.try_exists()? && std::fs::read_dir(dest)?.next().is_some() {
        return Err(SvnError::InvalidPath(
            "copy destination is not empty".into(),
        ));
    }
    Ok(tempfile::tempdir_in(dest.parent().unwrap_or(root))?)
}

fn install_directory(staging: tempfile::TempDir, dest: &Path) -> Result<(), SvnError> {
    #[cfg(windows)]
    if dest.try_exists()? {
        std::fs::remove_dir(dest)?;
    }
    std::fs::rename(staging.path(), dest)?;
    let _ = staging.keep();
    Ok(())
}

pub(super) async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, SvnError> + Send + 'static,
) -> Result<T, SvnError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(std::io::Error::other)?
}

pub(super) struct RepositoryHistory {
    client: RaSvnClient,
    uuid: Option<String>,
    session: Option<RaSvnSession>,
}

impl std::fmt::Debug for RepositoryHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepositoryHistory")
            .field("uuid", &self.uuid)
            .finish_non_exhaustive()
    }
}

impl RepositoryHistory {
    pub(super) fn new(client: RaSvnClient, uuid: Option<&str>) -> Self {
        Self {
            client,
            uuid: uuid.map(str::to_owned),
            session: None,
        }
    }

    pub(super) async fn session_at(&mut self, path: &str) -> Result<&mut RaSvnSession, SvnError> {
        let session = match &mut self.session {
            Some(session) => session,
            slot @ None => {
                let session = self.client.open_session().await?;
                if let Some(uuid) = self.uuid.as_deref()
                    && session.repos_uuid() != Some(uuid)
                {
                    return Err(SvnError::Protocol(
                        "copy source repository UUID mismatch".into(),
                    ));
                }
                slot.insert(session)
            }
        };
        let root = session
            .repos_root_url()
            .ok_or_else(|| SvnError::Protocol("copy source repository root is unknown".into()))?;
        let target = SvnUrl::parse(&crate::url::join_url_path(root, path))?;
        // reparent enforces the scheme, host, port and SSH username of our own connection.
        if session.client().base_url() != &target {
            session.reparent(target).await?;
        }
        Ok(session)
    }

    pub(super) async fn stage_file(
        &mut self,
        path: &str,
        rev: u64,
        dest: PathBuf,
    ) -> Result<(TempPath, PropertyList), SvnError> {
        let session = self.session_at("").await?;
        let (file, tmp) = blocking(move || Ok(new_file(&dest)?.into_parts())).await?;
        let mut out = tokio::fs::File::from_std(file);
        let meta = session
            .get_file_with_result(path, rev, true, &mut out, u64::MAX)
            .await?;
        out.flush().await?;
        drop(out);
        if meta.rev != rev {
            return Err(SvnError::Protocol(
                "historical file revision mismatch".into(),
            ));
        }
        if let Some(checksum) = &meta.checksum {
            verify_checksum_async(&tmp, checksum).await?;
        }
        #[cfg(unix)]
        if meta.props.contains_key("svn:executable") {
            super::shared::apply_executable_bit_async(&tmp, true).await?;
        }
        Ok((tmp, meta.props))
    }

    pub(super) async fn copy_tree(
        &mut self,
        path: &str,
        rev: u64,
        root: PathBuf,
        dest: PathBuf,
    ) -> Result<(), SvnError> {
        let session = self.session_at(path).await?;
        let (staging, dest) =
            blocking(move || Ok((prepare_directory(&root, &dest)?, dest))).await?;
        let options = UpdateOptions::new("", Depth::Infinity)
            .with_rev(rev)
            .without_copyfrom_args();
        session.export_to_dir(&options, staging.path()).await?;
        blocking(move || install_directory(staging, &dest)).await
    }
}
