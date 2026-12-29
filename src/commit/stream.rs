use tokio::io::{AsyncRead, AsyncReadExt};

use crate::svndiff::encode_insertion_window;
use crate::{CommitInfo, CommitOptions, EditorCommand, RaSvnSession, SvnError};

use super::builder::{CommitBuilder, Content, Step};
use super::util::{FileContentMode, SvndiffMode};

type Reader = Box<dyn AsyncRead + Unpin + Send>;

/// A single commit combining streamed files, in-memory files and tree changes.
///
/// Readers are consumed once, one window at a time. All edits use the same
/// validation, copy history and path rules as [`CommitBuilder`]. Use this
/// builder directly, or add a reader to an existing [`CommitBuilder`].
/// Readers must be [`Send`] so you can submit a commit on a multithreaded
/// Tokio runtime.
///
/// # Example
///
/// This uploads a local file and sets its MIME type in the same revision.
///
/// ```no_run
/// use svn::{CommitInfo, CommitOptions, CommitStreamBuilder, RaSvnSession};
///
/// async fn upload(session: &mut RaSvnSession) -> svn::Result<CommitInfo> {
///     let input = tokio::fs::File::open("archive.tar").await?;
///     let changes = CommitStreamBuilder::new()
///         .put_file_reader("archive.tar", input)
///         .set_file_prop("archive.tar", "svn:mime-type", b"application/x-tar");
///     session
///         .commit_with_stream_builder(&CommitOptions::new("Upload archive"), changes)
///         .await
/// }
/// ```
#[derive(Default)]
pub struct CommitStreamBuilder {
    builder: CommitBuilder,
    readers: Vec<(String, FileContentMode, Reader)>,
}

impl From<CommitBuilder> for CommitStreamBuilder {
    fn from(builder: CommitBuilder) -> Self {
        Self {
            builder,
            readers: Vec::new(),
        }
    }
}

// Keep streamed and in-memory changes on the same planning path.
macro_rules! builder_methods {
    ($($method:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            #[doc = concat!("Applies [`CommitBuilder::", stringify!($method), "`] to this commit.")]
            pub fn $method(mut self, $($arg: $ty),*) -> Self {
                self.builder = self.builder.$method($($arg),*);
                self
            }
        )*
    };
}

impl CommitStreamBuilder {
    /// Creates an empty streaming commit builder.
    pub fn new() -> Self {
        Self::default()
    }

    builder_methods! {
        with_base_rev(base_rev: u64);
        with_svndiff(svndiff: SvndiffMode);
        with_zlib_level(level: u32);
        with_window_size(window_size: usize);
        put_file(path: impl Into<String>, contents: impl Into<Vec<u8>>);
        add_file(path: impl Into<String>, contents: impl Into<Vec<u8>>);
        replace_file(path: impl Into<String>, contents: impl Into<Vec<u8>>);
        mkdir_p(path: impl Into<String>);
        add_dir(path: impl Into<String>);
        delete(path: impl Into<String>);
        copy(from_path: impl Into<String>, to_path: impl Into<String>);
        copy_from_rev(from_path: impl Into<String>, from_rev: u64, to_path: impl Into<String>);
        copy_dir(from_path: impl Into<String>, to_path: impl Into<String>);
        copy_dir_from_rev(from_path: impl Into<String>, from_rev: u64, to_path: impl Into<String>);
        copy_file(from_path: impl Into<String>, to_path: impl Into<String>);
        copy_file_from_rev(from_path: impl Into<String>, from_rev: u64, to_path: impl Into<String>);
        move_path(from_path: impl Into<String>, to_path: impl Into<String>);
        move_path_from_rev(from_path: impl Into<String>, from_rev: u64, to_path: impl Into<String>);
        move_dir(from_path: impl Into<String>, to_path: impl Into<String>);
        move_dir_from_rev(from_path: impl Into<String>, from_rev: u64, to_path: impl Into<String>);
        move_file(from_path: impl Into<String>, to_path: impl Into<String>);
        move_file_from_rev(from_path: impl Into<String>, from_rev: u64, to_path: impl Into<String>);
        file_prop(path: impl Into<String>, name: impl Into<String>, value: Option<Vec<u8>>);
        set_file_prop(path: impl Into<String>, name: impl Into<String>, value: impl Into<Vec<u8>>);
        delete_file_prop(path: impl Into<String>, name: impl Into<String>);
        dir_prop(path: impl Into<String>, name: impl Into<String>, value: Option<Vec<u8>>);
        set_dir_prop(path: impl Into<String>, name: impl Into<String>, value: impl Into<Vec<u8>>);
        delete_dir_prop(path: impl Into<String>, name: impl Into<String>);
    }

    /// Adds or replaces the full contents of `path` from `reader`.
    pub fn put_file_reader<R>(mut self, path: impl Into<String>, reader: R) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        self.readers
            .push((path.into(), FileContentMode::AddOrReplace, Box::new(reader)));
        self
    }

    /// Adds a new file from `reader`. Fails if `path` already exists.
    pub fn add_file_reader<R>(mut self, path: impl Into<String>, reader: R) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        self.readers
            .push((path.into(), FileContentMode::Add, Box::new(reader)));
        self
    }

    /// Replaces an existing file from `reader`. Fails if `path` is missing.
    pub fn replace_file_reader<R>(mut self, path: impl Into<String>, reader: R) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        self.readers
            .push((path.into(), FileContentMode::Replace, Box::new(reader)));
        self
    }

    /// Commits the streamed edit to `session`.
    ///
    /// Consumes the input readers. Once submission starts, failures are returned
    /// without automatic replay. See [`RaSvnSession::commit_with_builder`] for
    /// handling a lost server confirmation.
    pub async fn commit(
        self,
        session: &mut RaSvnSession,
        options: &CommitOptions,
    ) -> Result<CommitInfo, SvnError> {
        self.builder.submit(session, options, self.readers).await
    }
}

impl Content<'_, Reader> {
    async fn next_window<'a>(
        &'a mut self,
        buffer: &'a mut Vec<u8>,
        window_size: usize,
    ) -> std::io::Result<&'a [u8]> {
        match self {
            Self::Bytes(bytes) => {
                let (window, rest) = bytes.split_at(bytes.len().min(window_size));
                *bytes = rest;
                Ok(window)
            }
            Self::Reader(reader) => {
                buffer.resize(window_size, 0);
                let n = reader.read(buffer).await?;
                Ok(&buffer[..n])
            }
        }
    }
}

impl CommitBuilder {
    pub(super) async fn submit(
        &self,
        session: &mut RaSvnSession,
        options: &CommitOptions,
        readers: Vec<(String, FileContentMode, Reader)>,
    ) -> Result<CommitInfo, SvnError> {
        let (version, steps) = self.prepare(session, readers).await?;
        let window_size = self.window_size.max(1);
        let level = self.zlib_level;
        session
            .commit_drive(options, async move |drive| {
                let mut buffer = Vec::new();
                let mut delta = Vec::new();
                for step in steps {
                    let (file_token, mut content) = match step {
                        Step::Command(command) => {
                            drive.send(&command).await?;
                            continue;
                        }
                        Step::Delta {
                            file_token,
                            content,
                        } => (file_token, content),
                    };
                    delta.extend_from_slice(&version.header());
                    loop {
                        let window = content.next_window(&mut buffer, window_size).await?;
                        // A zero-length file still needs a header and an empty window.
                        if window.is_empty() && delta.is_empty() {
                            break;
                        }
                        encode_insertion_window(version, window, level, &mut delta)?;
                        for chunk in delta.chunks(64 * 1024) {
                            drive
                                .send(&EditorCommand::TextDeltaChunk {
                                    file_token: file_token.clone(),
                                    chunk: chunk.to_vec(),
                                })
                                .await?;
                        }
                        delta.clear();
                        if window.is_empty() {
                            break;
                        }
                    }
                }
                Ok(())
            })
            .await
    }
}
