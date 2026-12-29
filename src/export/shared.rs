use super::history::{CopySource, Snapshots, blocking, new_file};
use super::*;
use tempfile::{NamedTempFile, TempPath};

pub(super) fn verify_empty_checksum(expected: &str) -> Result<(), SvnError> {
    let expected = expected.trim_prefix("md5:");
    if expected.eq_ignore_ascii_case("d41d8cd98f00b204e9800998ecf8427e") {
        Ok(())
    } else {
        Err(SvnError::Protocol("empty base checksum mismatch".into()))
    }
}

pub(super) fn verify_checksum(path: &Path, expected: &str) -> Result<(), SvnError> {
    let expected = expected.trim_prefix("md5:");
    if expected.len() != 32 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SvnError::Protocol("unsupported file checksum".into()));
    }
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    if !hex::encode(hasher.finalize()).eq_ignore_ascii_case(expected) {
        return Err(SvnError::Protocol("file checksum mismatch".into()));
    }
    Ok(())
}

pub(super) async fn verify_checksum_async(path: &Path, expected: &str) -> Result<(), SvnError> {
    let path = path.to_path_buf();
    let expected = expected.to_owned();
    blocking(move || verify_checksum(&path, &expected)).await
}

/// Check the source and destination before opening either file. A staged
/// historical source has an absolute path even for a relative export root.
pub(super) fn prepare_delta(
    root: &Path,
    dest: &Path,
    base: Option<&Path>,
    checksum: Option<&str>,
) -> Result<(Option<File>, NamedTempFile), SvnError> {
    let exists = file_exists_no_symlink(root, dest)?;
    let base = match base {
        Some(path) if path != dest => {
            if !file_exists_no_symlink(&std::path::absolute(root)?, &std::path::absolute(path)?)? {
                return Err(SvnError::Protocol("missing copy base".into()));
            }
            Some(path)
        }
        Some(_) if exists => Some(dest),
        _ => None,
    };
    if let Some(expected) = checksum {
        match base {
            Some(path) => verify_checksum(path, expected)?,
            None => verify_empty_checksum(expected)?,
        }
    }
    let input = base.map(File::open).transpose()?;
    let output = new_file(dest)?;
    #[cfg(unix)]
    if let Some(input) = &input {
        inherit_executable(input, output.as_file())?;
    }
    Ok((input, output))
}

#[derive(Debug)]
pub(super) struct TrackedFile {
    pub(super) dest: PathBuf,
    copy_from: Option<CopySource>,
    added: bool,
    #[cfg(unix)]
    executable: Option<bool>,
}

impl TrackedFile {
    /// A copy with no historical snapshot may use a local file only if SVN
    /// supplies a checksum for that exact base.
    pub(super) fn base(&self, checksum: Option<&str>) -> Option<&Path> {
        match &self.copy_from {
            Some(CopySource::Historical(path)) => Some(path),
            Some(CopySource::Local(path)) if checksum.is_some() => Some(path),
            _ if self.added => None,
            _ => Some(&self.dest),
        }
    }

    pub(super) fn install(
        self,
        root: &Path,
        delta: Option<TempPath>,
        checksum: Option<&str>,
    ) -> Result<(), SvnError> {
        let exists = file_exists_no_symlink(root, &self.dest)?;
        if matches!(self.copy_from, Some(CopySource::Local(_))) && checksum.is_none() {
            return Err(SvnError::Protocol("file copy requires checksum".into()));
        }

        let staged = if let Some(tmp) = delta {
            Some(tmp)
        } else {
            match self.copy_from {
                Some(CopySource::Historical(tmp)) => Some(tmp),
                Some(CopySource::Local(src)) => {
                    if !file_exists_no_symlink(root, &src)? {
                        return Err(SvnError::Protocol("copy source missing from export".into()));
                    }
                    let tmp = new_file(&self.dest)?;
                    copy_regular_file(&src, tmp.as_file())?;
                    Some(tmp.into_temp_path())
                }
                None if self.added => Some(new_file(&self.dest)?.into_temp_path()),
                None if exists => None,
                None => {
                    return Err(SvnError::Protocol(
                        "close-file for missing file without textdelta".into(),
                    ));
                }
            }
        };

        let path = staged.as_deref().unwrap_or(&self.dest);
        if staged.is_some() && existing_path_kind(path)? != Some(ExistingPathKind::File) {
            return Err(SvnError::InvalidPath("missing staged file".into()));
        }
        if let Some(expected) = checksum {
            verify_checksum(path, expected)?;
        }
        #[cfg(unix)]
        if let Some(exec) = self.executable {
            apply_executable_bit(path, exec)?;
        }
        if let Some(tmp) = staged {
            tmp.persist(&self.dest).map_err(|err| err.error)?;
        }
        Ok(())
    }
}

pub(super) fn copy_regular_file(src: &Path, mut dest: &File) -> Result<(), SvnError> {
    let mut input = File::open(src)?;
    std::io::copy(&mut input, &mut dest)?;
    #[cfg(unix)]
    inherit_executable(&input, dest)?;
    Ok(())
}

#[cfg(unix)]
fn inherit_executable(input: &File, dest: &File) -> Result<(), SvnError> {
    use std::os::unix::fs::PermissionsExt;
    if input.metadata()?.permissions().mode() & 0o111 != 0 {
        let mut perms = dest.metadata()?.permissions();
        perms.set_mode(perms.mode() | 0o111);
        dest.set_permissions(perms)?;
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct ExportState {
    root: PathBuf,
    strip_prefix: Option<String>,
    dir_tokens: HashMap<String, PathBuf>,
    file_tokens: HashMap<String, TrackedFile>,
    pub(super) snapshots: Snapshots,
}

impl ExportState {
    pub(super) fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            strip_prefix: None,
            dir_tokens: HashMap::new(),
            file_tokens: HashMap::new(),
            snapshots: Snapshots::default(),
        }
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    pub(super) fn with_strip_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.strip_prefix = Some(prefix.into());
        self
    }

    pub(super) fn repo_path_to_fs(
        &self,
        path: &str,
        allow_empty: bool,
    ) -> Result<PathBuf, SvnError> {
        map_repo_path_to_fs(&self.root, self.strip_prefix.as_deref(), path, allow_empty)
    }

    pub(super) fn open_root(&mut self, token: String) -> Result<(), SvnError> {
        self.open_dir(token, self.root.clone())
    }

    pub(super) fn open_dir(&mut self, token: String, dir: PathBuf) -> Result<(), SvnError> {
        if self.dir_tokens.contains_key(&token) {
            return Err(SvnError::Protocol(format!(
                "directory token '{token}' reused before close-dir"
            )));
        }
        self.dir_tokens.insert(token, dir);
        Ok(())
    }

    pub(super) fn close_dir(&mut self, token: &str) -> Result<(), SvnError> {
        self.dir_tokens
            .remove(token)
            .map(|_| ())
            .ok_or_else(|| SvnError::Protocol(format!("close-dir for unknown token '{token}'")))
    }

    pub(super) fn ensure_dir_token(&self, token: &str) -> Result<(), SvnError> {
        self.dir(token).map(|_| ())
    }

    pub(super) fn dir(&self, token: &str) -> Result<&Path, SvnError> {
        self.dir_tokens
            .get(token)
            .map(PathBuf::as_path)
            .ok_or_else(|| {
                SvnError::Protocol(format!(
                    "editor event references unknown directory token '{token}'"
                ))
            })
    }

    pub(super) fn track_file(
        &mut self,
        token: String,
        dest: PathBuf,
        copy_from: Option<CopySource>,
        added: bool,
    ) -> Result<(), SvnError> {
        if self.file_tokens.contains_key(&token) {
            return Err(SvnError::Protocol(format!(
                "file token '{token}' reused before close-file"
            )));
        }
        self.file_tokens.insert(
            token,
            TrackedFile {
                dest,
                copy_from,
                added,
                #[cfg(unix)]
                executable: None,
            },
        );
        Ok(())
    }

    pub(super) fn file(&self, token: &str) -> Result<&TrackedFile, SvnError> {
        self.file_tokens.get(token).ok_or_else(|| {
            SvnError::Protocol(format!(
                "editor event references unknown file token '{token}'"
            ))
        })
    }

    pub(super) fn change_file_prop(
        &mut self,
        token: &str,
        name: &str,
        value: Option<Vec<u8>>,
    ) -> Result<(), SvnError> {
        let file = self.file_tokens.get_mut(token).ok_or_else(|| {
            SvnError::Protocol(format!(
                "editor event references unknown file token '{token}'"
            ))
        })?;
        #[cfg(unix)]
        if name == "svn:executable" {
            file.executable = Some(value.is_some());
        }
        #[cfg(not(unix))]
        let _ = (file, name, value);
        Ok(())
    }

    pub(super) fn take_file(&mut self, token: &str) -> Result<TrackedFile, SvnError> {
        self.file_tokens
            .remove(token)
            .ok_or_else(|| SvnError::Protocol(format!("close-file for unknown token '{token}'")))
    }

    pub(super) fn reset(&mut self) {
        self.dir_tokens.clear();
        self.file_tokens.clear();
    }
}

pub(super) fn map_repo_path_to_fs(
    root: &Path,
    strip_prefix: Option<&str>,
    path: &str,
    allow_empty: bool,
) -> Result<PathBuf, SvnError> {
    let canonical_path = validate_rel_dir_path_ref(path)?;
    let mut trimmed = canonical_path.as_ref();

    if let Some(prefix) = strip_prefix {
        let canonical_prefix = validate_rel_dir_path_ref(prefix)?;
        let prefix = canonical_prefix.as_ref();
        if !prefix.is_empty() {
            if trimmed == prefix {
                trimmed = "";
            } else if let Some(rest) = trimmed.strip_prefix(prefix)
                && let Some(rest) = rest.strip_prefix('/')
            {
                trimmed = rest;
            }
        }
    }

    if trimmed.is_empty() {
        if allow_empty {
            return Ok(root.to_path_buf());
        }
        return Err(SvnError::InvalidPath("empty path".into()));
    }

    if trimmed.contains(':') {
        return Err(SvnError::InvalidPath("unsafe path".into()));
    }

    let mut out = root.to_path_buf();
    for part in trimmed.split('/') {
        out.push(part);
    }
    Ok(out)
}

pub(super) fn is_symlink_like(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }

    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExistingPathKind {
    File,
    Dir,
}

fn existing_path_kind(path: &Path) -> Result<Option<ExistingPathKind>, SvnError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_like(&meta) {
                return Err(SvnError::InvalidPath(
                    "refusing to write through a symlink/reparse point".into(),
                ));
            }
            if meta.is_file() {
                Ok(Some(ExistingPathKind::File))
            } else if meta.is_dir() {
                Ok(Some(ExistingPathKind::Dir))
            } else {
                Err(SvnError::InvalidPath(
                    "refusing to operate on an unknown file type".into(),
                ))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn ensure_root_not_symlink(root: &Path) -> Result<(), SvnError> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) => {
            if is_symlink_like(&meta) {
                return Err(SvnError::InvalidPath(
                    "refusing to use a symlink/reparse point as export root".into(),
                ));
            }
            if !meta.is_dir() {
                return Err(SvnError::InvalidPath(
                    "export root exists but is not a directory".into(),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn ensure_no_symlink_prefix(root: &Path, path: &Path) -> Result<(), SvnError> {
    ensure_root_not_symlink(root)?;

    let rel = path
        .strip_prefix(root)
        .map_err(|_| SvnError::InvalidPath("unsafe path".into()))?;

    let mut cur = root.to_path_buf();
    for component in rel.components() {
        cur.push(component);

        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_symlink_like(&meta) {
                    return Err(SvnError::InvalidPath(
                        "refusing to write through a symlink/reparse point".into(),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        }
    }

    Ok(())
}

pub(super) async fn ensure_no_symlink_prefix_async(
    root: &Path,
    path: &Path,
) -> Result<(), SvnError> {
    let root = root.to_path_buf();
    let path = path.to_path_buf();
    blocking(move || ensure_no_symlink_prefix(&root, &path)).await
}

pub(super) fn create_dir_all_no_symlink(root: &Path, dir: &Path) -> Result<(), SvnError> {
    let rel = dir
        .strip_prefix(root)
        .map_err(|_| SvnError::InvalidPath("unsafe path".into()))?;

    std::fs::create_dir_all(root)?;
    ensure_root_not_symlink(root)?;

    let mut cur = root.to_path_buf();
    for component in rel.components() {
        cur.push(component);

        let mut kind = existing_path_kind(&cur)?;
        if kind.is_none() {
            match std::fs::create_dir(&cur) {
                Ok(()) => (),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(err) => return Err(err.into()),
            }
            kind = existing_path_kind(&cur)?;
        }
        if kind != Some(ExistingPathKind::Dir) {
            return Err(SvnError::InvalidPath(
                "refusing to create a directory over a non-directory".into(),
            ));
        }
    }

    Ok(())
}

pub(super) async fn create_dir_all_no_symlink_async(
    root: &Path,
    dir: &Path,
) -> Result<(), SvnError> {
    let root = root.to_path_buf();
    let dir = dir.to_path_buf();
    blocking(move || create_dir_all_no_symlink(&root, &dir)).await
}

pub(super) fn file_exists_no_symlink(root: &Path, path: &Path) -> Result<bool, SvnError> {
    ensure_no_symlink_prefix(root, path)?;

    match existing_path_kind(path)? {
        Some(ExistingPathKind::File) => Ok(true),
        Some(ExistingPathKind::Dir) => Err(SvnError::InvalidPath(
            "refusing to treat a non-file as a file".into(),
        )),
        None => Ok(false),
    }
}

#[cfg(unix)]
pub(super) fn apply_executable_bit(path: &Path, exec: bool) -> Result<(), SvnError> {
    use std::os::unix::fs::PermissionsExt;

    let mut perms = std::fs::metadata(path)?.permissions();
    let mut mode = perms.mode();
    if exec {
        mode |= 0o111;
    } else {
        mode &= !0o111;
    }
    perms.set_mode(mode);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(unix)]
pub(super) async fn apply_executable_bit_async(path: &Path, exec: bool) -> Result<(), SvnError> {
    let path = path.to_owned();
    blocking(move || apply_executable_bit(&path, exec)).await
}
