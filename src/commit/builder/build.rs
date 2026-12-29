use std::convert::Infallible;

use crate::svndiff::{SvndiffVersion, encode_fulltext_with_options};
use crate::url::join_url_path;
use crate::{EditorCommand, NodeKind, RaSvnSession, SvnError};

use super::plan::{Content, CopySource, Directory, File, Plan, Property};
use super::{CommitBuilder, DirCreateMode, FileContentMode};
use crate::commit::util::TokenGen;

pub(in crate::commit) enum Step<'a, R> {
    Command(EditorCommand),
    Delta {
        file_token: String,
        content: Content<'a, R>,
    },
}

enum Entry<'a, R> {
    Dir(Directory),
    File(File<'a, R>),
    Delete,
}

struct OpenDir {
    path: String,
    token: String,
    // None means a newly created empty directory. No children can exist there.
    base_path: Option<String>,
    rev: u64,
}

impl OpenDir {
    fn child_path(&self, name: &str) -> Option<String> {
        self.base_path
            .as_deref()
            .map(|parent| crate::path::join(parent, name))
    }

    fn set_props<R>(&self, props: Vec<Property>, steps: &mut Vec<Step<'_, R>>) {
        steps.extend(props.into_iter().map(|prop| {
            Step::Command(EditorCommand::ChangeDirProp {
                dir_token: self.token.clone(),
                name: prop.name,
                value: prop.value,
            })
        }));
    }

    fn close<'a, R>(self) -> Step<'a, R> {
        Step::Command(EditorCommand::CloseDir {
            dir_token: self.token,
        })
    }
}

impl CopySource {
    fn as_url(&self, session: &RaSvnSession) -> (String, u64) {
        (
            join_url_path(&session.client().base_url().url, &self.path),
            self.rev,
        )
    }
}

impl CommitBuilder {
    /// Builds a low-level editor command sequence suitable for
    /// [`RaSvnSession::commit`].
    ///
    /// May read repository metadata to resolve the base revision, node kinds,
    /// and supported delta format. This method does not submit a commit.
    /// Most callers can use [`RaSvnSession::commit_with_builder`] directly.
    pub async fn build_editor_commands(
        &self,
        session: &mut RaSvnSession,
    ) -> Result<Vec<EditorCommand>, SvnError> {
        let (version, steps) = self.prepare::<Infallible>(session, Vec::new()).await?;
        let mut commands = Vec::with_capacity(steps.len());
        for step in steps {
            match step {
                Step::Command(command) => commands.push(command),
                Step::Delta {
                    file_token,
                    content: Content::Bytes(bytes),
                } => {
                    let delta = encode_fulltext_with_options(
                        version,
                        bytes,
                        self.zlib_level,
                        self.window_size,
                    )?;
                    commands.extend(delta.chunks(64 * 1024).map(|chunk| {
                        EditorCommand::TextDeltaChunk {
                            file_token: file_token.clone(),
                            chunk: chunk.to_vec(),
                        }
                    }));
                }
                Step::Delta {
                    content: Content::Reader(never),
                    ..
                } => match never {},
            }
        }
        Ok(commands)
    }

    pub(in crate::commit) async fn prepare<R>(
        &self,
        session: &mut RaSvnSession,
        readers: Vec<(String, FileContentMode, R)>,
    ) -> Result<(SvndiffVersion, Vec<Step<'_, R>>), SvnError> {
        if self.changes.is_empty() && readers.is_empty() {
            return Err(SvnError::Protocol("commit has no changes".into()));
        }
        if self.zlib_level > 9 {
            return Err(SvnError::Protocol("zlib level must be 0..=9".into()));
        }

        let base_rev = match self.base_rev {
            Some(rev) => rev,
            None => session.get_latest_rev().await?,
        };
        let version = self.svndiff.resolve(session)?;
        let mut plan = Plan::resolve(session, base_rev, &self.changes, readers).await?;
        let root = plan.dirs.remove("").unwrap_or_default();
        if root.create == Some(DirCreateMode::Add) {
            return Err(SvnError::Protocol("session root already exists".into()));
        }
        let mut entries =
            Vec::with_capacity(plan.dirs.len() + plan.files.len() + plan.deletes.len());
        entries.extend(plan.dirs.into_iter().map(|(p, d)| (p, Entry::Dir(d))));
        entries.extend(plan.files.into_iter().map(|(p, f)| (p, Entry::File(f))));
        entries.extend(plan.deletes.into_iter().map(|p| (p, Entry::Delete)));
        // Compare components so "a.txt" cannot interrupt the subtree of "a".
        entries.sort_unstable_by(|(left, _), (right, _)| left.split('/').cmp(right.split('/')));

        let mut tokens = TokenGen::default();
        let mut current = OpenDir {
            path: String::new(),
            token: "r".into(),
            base_path: Some(String::new()),
            rev: base_rev,
        };
        let mut stack: Vec<OpenDir> = Vec::new();
        let mut steps = vec![Step::Command(EditorCommand::OpenRoot {
            rev: Some(base_rev),
            token: current.token.clone(),
        })];
        current.set_props(root.props, &mut steps);
        for (path, entry) in entries {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
            while current.path != parent {
                steps.push(current.close());
                current = stack.pop().ok_or_else(|| {
                    SvnError::Protocol(format!("missing parent directory for {path}"))
                })?;
            }
            // Destination paths are sent to the editor. Inside a copied tree,
            // validate against its historical source and open at that revision.
            let base_path = current.child_path(name);
            let kind = match &base_path {
                Some(source) => session.check_path(source, Some(current.rev)).await?,
                None => NodeKind::None,
            };
            match entry {
                Entry::Dir(dir) => {
                    let token = tokens.dir();
                    let command = match kind {
                        NodeKind::Dir if dir.copy.is_some() => {
                            return Err(SvnError::Protocol(format!(
                                "copy destination directory already exists at {path}"
                            )));
                        }
                        NodeKind::Dir if dir.create == Some(DirCreateMode::Add) => {
                            return Err(SvnError::Protocol(format!(
                                "add-dir target already exists at {path}"
                            )));
                        }
                        NodeKind::Dir => EditorCommand::OpenDir {
                            path: path.clone(),
                            parent_token: current.token.clone(),
                            child_token: token.clone(),
                            rev: current.rev,
                        },
                        NodeKind::None => EditorCommand::AddDir {
                            path: path.clone(),
                            parent_token: current.token.clone(),
                            child_token: token.clone(),
                            copy_from: dir.copy.as_ref().map(|copy| copy.as_url(session)),
                        },
                        NodeKind::File | NodeKind::Unknown => {
                            return Err(SvnError::Protocol(format!(
                                "expected directory or none at {path} (got {kind})"
                            )));
                        }
                    };
                    steps.push(Step::Command(command));
                    let (base_path, rev) = match dir.copy {
                        Some(source) => (Some(source.path), source.rev),
                        None if kind == NodeKind::Dir => (base_path, current.rev),
                        None => (None, current.rev),
                    };
                    stack.push(current);
                    current = OpenDir {
                        path,
                        token,
                        base_path,
                        rev,
                    };
                    current.set_props(dir.props, &mut steps);
                }
                Entry::File(file) => {
                    file.validate(&path, kind)?;
                    let file_token = tokens.file();
                    let dir_token = current.token.clone();
                    let command = if kind == NodeKind::File {
                        EditorCommand::OpenFile {
                            path,
                            dir_token,
                            file_token: file_token.clone(),
                            rev: current.rev,
                        }
                    } else {
                        EditorCommand::AddFile {
                            path,
                            dir_token,
                            file_token: file_token.clone(),
                            copy_from: file.copy.as_ref().map(|copy| copy.as_url(session)),
                        }
                    };
                    steps.push(Step::Command(command));
                    file.emit(file_token, &mut steps);
                }
                Entry::Delete => {
                    if matches!(kind, NodeKind::None | NodeKind::Unknown) {
                        return Err(SvnError::Protocol(format!(
                            "delete target does not exist at {path}"
                        )));
                    }
                    steps.push(Step::Command(EditorCommand::DeleteEntry {
                        path,
                        rev: current.rev,
                        dir_token: current.token.clone(),
                    }));
                }
            }
        }
        steps.push(current.close());
        steps.extend(stack.into_iter().rev().map(OpenDir::close));
        steps.push(Step::Command(EditorCommand::CloseEdit));
        Ok((version, steps))
    }
}

impl<'a, R> File<'a, R> {
    fn validate(&self, path: &str, kind: NodeKind) -> Result<(), SvnError> {
        if !matches!(kind, NodeKind::None | NodeKind::File) {
            return Err(SvnError::Protocol(format!(
                "expected file or none at {path} (got {kind})"
            )));
        }
        let mode = self.content.as_ref().map(|(mode, _)| *mode);
        let error = match (kind, mode) {
            (NodeKind::File, _) if self.copy.is_some() => "copy destination file already exists",
            (NodeKind::File, Some(FileContentMode::Add)) => "add-file target already exists",
            (NodeKind::None, Some(FileContentMode::Replace)) if self.copy.is_none() => {
                "replace-file target does not exist"
            }
            (NodeKind::None, None) if self.copy.is_none() => {
                "cannot set file properties on a missing file"
            }
            _ => return Ok(()),
        };
        Err(SvnError::Protocol(format!("{error} at {path}")))
    }

    fn emit(self, file_token: String, steps: &mut Vec<Step<'a, R>>) {
        if let Some((_, content)) = self.content {
            steps.push(Step::Command(EditorCommand::ApplyTextDelta {
                file_token: file_token.clone(),
                base_checksum: None,
            }));
            steps.push(Step::Delta {
                file_token: file_token.clone(),
                content,
            });
            steps.push(Step::Command(EditorCommand::TextDeltaEnd {
                file_token: file_token.clone(),
            }));
        }
        for prop in self.props {
            steps.push(Step::Command(EditorCommand::ChangeFileProp {
                file_token: file_token.clone(),
                name: prop.name,
                value: prop.value,
            }));
        }
        steps.push(Step::Command(EditorCommand::CloseFile {
            file_token,
            text_checksum: None,
        }));
    }
}
