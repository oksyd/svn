use tokio::io::AsyncRead;

use super::CommitStreamBuilder;
use super::util::{CopyKind, DirCreateMode, FileContentMode, SvndiffMode};

mod build;
mod plan;

pub(super) use build::Step;
pub(super) use plan::Content;

/// A plan for committing in-memory file, directory, and property changes.
///
/// Builder methods record changes locally. Submit them together using
/// [`RaSvnSession::commit_with_builder`](crate::RaSvnSession::commit_with_builder).
/// The session validates the plan before opening the commit editor and
/// encodes file contents one window at a time.
///
/// All paths, including copy sources, are relative to the current session URL.
/// Provide unescaped paths. An empty directory source copies the session
/// root. Edits inside a copied directory are based on the source tree at
/// the requested revision and are committed atomically.
///
/// For large uploads, [`put_file_reader`](Self::put_file_reader) turns this plan
/// into a [`CommitStreamBuilder`] without discarding earlier changes. Set
/// [`with_base_rev`](Self::with_base_rev) to the revision on which your edit is
/// based. The default is HEAD. The server can reject edits that conflict
/// with newer changes.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Debug)]
pub struct CommitBuilder {
    base_rev: Option<u64>,
    svndiff: SvndiffMode,
    pub(super) zlib_level: u32,
    pub(super) window_size: usize,
    changes: Vec<Change>,
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Debug)]
enum Change {
    PutFile {
        path: String,
        contents: Vec<u8>,
        mode: FileContentMode,
    },
    MkdirP {
        path: String,
        mode: DirCreateMode,
    },
    Delete {
        path: String,
    },
    Copy {
        from_path: String,
        from_rev: Option<u64>,
        to_path: String,
        kind: CopyKind,
    },
    FileProp {
        path: String,
        name: String,
        value: Option<Vec<u8>>,
    },
    DirProp {
        path: String,
        name: String,
        value: Option<Vec<u8>>,
    },
}

impl CommitBuilder {
    /// Creates an empty commit builder.
    pub fn new() -> Self {
        Self {
            base_rev: None,
            svndiff: SvndiffMode::Auto,
            zlib_level: 5,
            window_size: 64 * 1024,
            changes: Vec::new(),
        }
    }

    /// Sets the base revision for this commit. Defaults to HEAD.
    ///
    /// Below a copied directory, file and directory edits use the copy's
    /// source revision.
    pub fn with_base_rev(mut self, base_rev: u64) -> Self {
        self.base_rev = Some(base_rev);
        self
    }

    /// Sets the svndiff version to use.
    pub fn with_svndiff(mut self, svndiff: SvndiffMode) -> Self {
        self.svndiff = svndiff;
        self
    }

    /// Sets the zlib compression level used by svndiff1.
    ///
    /// Valid values are `0..=9`. `0` disables compression and sends raw data
    /// with an svndiff1 size prefix (matching Subversion behavior).
    pub fn with_zlib_level(mut self, level: u32) -> Self {
        self.zlib_level = level;
        self
    }

    /// Sets the maximum data size per svndiff window. Defaults to 64 KiB.
    pub fn with_window_size(mut self, window_size: usize) -> Self {
        self.window_size = window_size;
        self
    }

    fn put_file_with_mode(
        mut self,
        path: impl Into<String>,
        contents: impl Into<Vec<u8>>,
        mode: FileContentMode,
    ) -> Self {
        self.changes.push(Change::PutFile {
            path: path.into(),
            contents: contents.into(),
            mode,
        });
        self
    }

    /// Adds or replaces the full contents of `path`.
    ///
    /// Existing files receive a text delta. Missing files and their parent
    /// directories are created. The target cannot be a directory.
    pub fn put_file(self, path: impl Into<String>, contents: impl Into<Vec<u8>>) -> Self {
        self.put_file_with_mode(path, contents, FileContentMode::AddOrReplace)
    }

    /// Adds a new file and fails if `path` already exists.
    pub fn add_file(self, path: impl Into<String>, contents: impl Into<Vec<u8>>) -> Self {
        self.put_file_with_mode(path, contents, FileContentMode::Add)
    }

    /// Replaces an existing file and fails if `path` is missing.
    pub fn replace_file(self, path: impl Into<String>, contents: impl Into<Vec<u8>>) -> Self {
        self.put_file_with_mode(path, contents, FileContentMode::Replace)
    }

    /// Streams a file addition or replacement alongside the changes recorded so far.
    pub fn put_file_reader(
        self,
        path: impl Into<String>,
        reader: impl AsyncRead + Unpin + Send + 'static,
    ) -> CommitStreamBuilder {
        CommitStreamBuilder::from(self).put_file_reader(path, reader)
    }

    /// Streams a new file alongside the changes recorded so far.
    pub fn add_file_reader(
        self,
        path: impl Into<String>,
        reader: impl AsyncRead + Unpin + Send + 'static,
    ) -> CommitStreamBuilder {
        CommitStreamBuilder::from(self).add_file_reader(path, reader)
    }

    /// Streams a replacement file alongside the changes recorded so far.
    pub fn replace_file_reader(
        self,
        path: impl Into<String>,
        reader: impl AsyncRead + Unpin + Send + 'static,
    ) -> CommitStreamBuilder {
        CommitStreamBuilder::from(self).replace_file_reader(path, reader)
    }

    fn mkdir_with_mode(mut self, path: impl Into<String>, mode: DirCreateMode) -> Self {
        self.changes.push(Change::MkdirP {
            path: path.into(),
            mode,
        });
        self
    }

    /// Ensures `path` exists as a directory, creating parent directories as needed.
    ///
    /// If the directory already exists, this is a no-op.
    pub fn mkdir_p(self, path: impl Into<String>) -> Self {
        self.mkdir_with_mode(path, DirCreateMode::Ensure)
    }

    /// Adds `path` as a new directory and fails if it already exists.
    ///
    /// Missing parent directories are created as needed.
    pub fn add_dir(self, path: impl Into<String>) -> Self {
        self.mkdir_with_mode(path, DirCreateMode::Add)
    }

    /// Deletes `path` (file or directory).
    pub fn delete(mut self, path: impl Into<String>) -> Self {
        self.changes.push(Change::Delete { path: path.into() });
        self
    }

    fn copy_with_kind(
        mut self,
        from_path: impl Into<String>,
        from_rev: Option<u64>,
        to_path: impl Into<String>,
        kind: CopyKind,
    ) -> Self {
        self.changes.push(Change::Copy {
            from_path: from_path.into(),
            from_rev,
            to_path: to_path.into(),
            kind,
        });
        self
    }

    /// Copies `from_path@base_rev` to `to_path`.
    ///
    /// The source may be either a file or directory. Use `""` for the session root.
    pub fn copy(self, from_path: impl Into<String>, to_path: impl Into<String>) -> Self {
        self.copy_with_kind(from_path, None, to_path, CopyKind::Any)
    }

    /// Copies `from_path@from_rev` to `to_path`.
    pub fn copy_from_rev(
        self,
        from_path: impl Into<String>,
        from_rev: u64,
        to_path: impl Into<String>,
    ) -> Self {
        self.copy_with_kind(from_path, Some(from_rev), to_path, CopyKind::Any)
    }

    /// Copies a file from `from_path@base_rev` to `to_path`.
    ///
    /// The source must be a file. To change the copy in the same commit,
    /// call [`Self::replace_file`] or [`Self::replace_file_reader`] with the
    /// destination path. The copy keeps the source history and properties.
    pub fn copy_file(self, from_path: impl Into<String>, to_path: impl Into<String>) -> Self {
        self.copy_with_kind(from_path, None, to_path, CopyKind::File)
    }

    /// Copies a file from `from_path@from_rev` to `to_path`.
    ///
    /// Fails if the source is not a file.
    pub fn copy_file_from_rev(
        self,
        from_path: impl Into<String>,
        from_rev: u64,
        to_path: impl Into<String>,
    ) -> Self {
        self.copy_with_kind(from_path, Some(from_rev), to_path, CopyKind::File)
    }

    /// Copies a directory from `from_path@base_rev` to `to_path`.
    ///
    /// Use `""` for the session root. Fails if the source is not a directory.
    pub fn copy_dir(self, from_path: impl Into<String>, to_path: impl Into<String>) -> Self {
        self.copy_with_kind(from_path, None, to_path, CopyKind::Dir)
    }

    /// Copies a directory from `from_path@from_rev` to `to_path`.
    ///
    /// The source must be a directory. Use `""` for the session root.
    /// You can change, add, or delete children under `to_path` in this commit.
    ///
    /// ```
    /// use svn::CommitBuilder;
    ///
    /// let branch = CommitBuilder::new()
    ///     .copy_dir_from_rev("trunk", 42, "branches/v1")
    ///     .put_file("branches/v1/version", b"1.0")
    ///     .delete("branches/v1/draft.txt");
    /// ```
    pub fn copy_dir_from_rev(
        self,
        from_path: impl Into<String>,
        from_rev: u64,
        to_path: impl Into<String>,
    ) -> Self {
        self.copy_with_kind(from_path, Some(from_rev), to_path, CopyKind::Dir)
    }

    /// Moves `from_path@base_rev` to `to_path`.
    ///
    /// This is expressed as `copy` + `delete`.
    pub fn move_path(self, from_path: impl Into<String>, to_path: impl Into<String>) -> Self {
        let from_path = from_path.into();
        self.copy(from_path.clone(), to_path).delete(from_path)
    }

    /// Moves `from_path@from_rev` to `to_path`.
    ///
    /// This is expressed as `copy_from_rev` + `delete`.
    pub fn move_path_from_rev(
        self,
        from_path: impl Into<String>,
        from_rev: u64,
        to_path: impl Into<String>,
    ) -> Self {
        let from_path = from_path.into();
        self.copy_from_rev(from_path.clone(), from_rev, to_path)
            .delete(from_path)
    }

    /// Moves a file from `from_path@base_rev` to `to_path`.
    ///
    /// Fails if the source is not a file.
    pub fn move_file(self, from_path: impl Into<String>, to_path: impl Into<String>) -> Self {
        let from_path = from_path.into();
        self.copy_file(from_path.clone(), to_path).delete(from_path)
    }

    /// Moves a file from `from_path@from_rev` to `to_path`.
    ///
    /// Fails if the source is not a file.
    pub fn move_file_from_rev(
        self,
        from_path: impl Into<String>,
        from_rev: u64,
        to_path: impl Into<String>,
    ) -> Self {
        let from_path = from_path.into();
        self.copy_file_from_rev(from_path.clone(), from_rev, to_path)
            .delete(from_path)
    }

    /// Moves a directory from `from_path@base_rev` to `to_path`.
    ///
    /// Fails if the source is not a directory.
    pub fn move_dir(self, from_path: impl Into<String>, to_path: impl Into<String>) -> Self {
        let from_path = from_path.into();
        self.copy_dir(from_path.clone(), to_path).delete(from_path)
    }

    /// Moves a directory from `from_path@from_rev` to `to_path`.
    ///
    /// Fails if the source is not a directory.
    pub fn move_dir_from_rev(
        self,
        from_path: impl Into<String>,
        from_rev: u64,
        to_path: impl Into<String>,
    ) -> Self {
        let from_path = from_path.into();
        self.copy_dir_from_rev(from_path.clone(), from_rev, to_path)
            .delete(from_path)
    }

    /// Sets or deletes a file property.
    pub fn file_prop(
        mut self,
        path: impl Into<String>,
        name: impl Into<String>,
        value: Option<Vec<u8>>,
    ) -> Self {
        self.changes.push(Change::FileProp {
            path: path.into(),
            name: name.into(),
            value,
        });
        self
    }

    /// Sets a file property.
    pub fn set_file_prop(
        self,
        path: impl Into<String>,
        name: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> Self {
        self.file_prop(path, name, Some(value.into()))
    }

    /// Deletes a file property.
    pub fn delete_file_prop(self, path: impl Into<String>, name: impl Into<String>) -> Self {
        self.file_prop(path, name, None)
    }

    /// Sets or deletes a directory property.
    pub fn dir_prop(
        mut self,
        path: impl Into<String>,
        name: impl Into<String>,
        value: Option<Vec<u8>>,
    ) -> Self {
        self.changes.push(Change::DirProp {
            path: path.into(),
            name: name.into(),
            value,
        });
        self
    }

    /// Sets a directory property.
    pub fn set_dir_prop(
        self,
        path: impl Into<String>,
        name: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> Self {
        self.dir_prop(path, name, Some(value.into()))
    }

    /// Deletes a directory property.
    pub fn delete_dir_prop(self, path: impl Into<String>, name: impl Into<String>) -> Self {
        self.dir_prop(path, name, None)
    }
}

impl Default for CommitBuilder {
    fn default() -> Self {
        Self::new()
    }
}
