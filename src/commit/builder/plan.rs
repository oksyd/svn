use std::collections::{BTreeMap, BTreeSet};

use crate::path::{validate_rel_dir_path, validate_rel_path};
use crate::{NodeKind, RaSvnSession, SvnError};

use super::{Change, CopyKind, DirCreateMode, FileContentMode};

pub(super) struct CopySource {
    pub path: String,
    pub rev: u64,
}

pub(super) struct Property {
    pub name: String,
    pub value: Option<Vec<u8>>,
}

#[derive(Default)]
pub(super) struct Directory {
    pub create: Option<DirCreateMode>,
    pub copy: Option<CopySource>,
    pub props: Vec<Property>,
}

pub(in crate::commit) enum Content<'a, R> {
    Bytes(&'a [u8]),
    Reader(R),
}

pub(super) struct File<'a, R> {
    pub content: Option<(FileContentMode, Content<'a, R>)>,
    pub copy: Option<CopySource>,
    pub props: Vec<Property>,
}

impl<R> Default for File<'_, R> {
    fn default() -> Self {
        Self {
            content: None,
            copy: None,
            props: Vec::new(),
        }
    }
}

/// Group changes by canonical path before resolving any editor operations.
pub(super) struct Plan<'a, R> {
    pub dirs: BTreeMap<String, Directory>,
    pub files: BTreeMap<String, File<'a, R>>,
    pub deletes: BTreeSet<String>,
}

impl<'a, R> Plan<'a, R> {
    pub async fn resolve(
        session: &mut RaSvnSession,
        base_rev: u64,
        changes: &'a [Change],
        readers: Vec<(String, FileContentMode, R)>,
    ) -> Result<Self, SvnError> {
        let mut plan = Self {
            dirs: BTreeMap::new(),
            files: BTreeMap::new(),
            deletes: BTreeSet::new(),
        };
        let mut copies = Vec::new();
        for (path, mode, reader) in readers {
            plan.put(&path, mode, Content::Reader(reader))?;
        }
        for change in changes {
            match change {
                Change::PutFile {
                    path,
                    contents,
                    mode,
                } => {
                    plan.put(path, *mode, Content::Bytes(contents))?;
                }
                Change::MkdirP { path, mode } => {
                    let path = validate_rel_dir_path(path)?;
                    let dir = plan.dirs.entry(path.clone()).or_default();
                    if dir.create == Some(DirCreateMode::Add) && *mode == DirCreateMode::Add {
                        return Err(SvnError::Protocol(format!("duplicate add-dir at {path}")));
                    }
                    if dir.create != Some(DirCreateMode::Add) {
                        dir.create = Some(*mode);
                    }
                }
                Change::Delete { path } => {
                    plan.deletes.insert(validate_rel_path(path)?);
                }
                Change::FileProp { path, name, value } => {
                    plan.files
                        .entry(validate_rel_path(path)?)
                        .or_default()
                        .props
                        .push(Property {
                            name: name.clone(),
                            value: value.clone(),
                        });
                }
                Change::DirProp { path, name, value } => {
                    plan.dirs
                        .entry(validate_rel_dir_path(path)?)
                        .or_default()
                        .props
                        .push(Property {
                            name: name.clone(),
                            value: value.clone(),
                        });
                }
                Change::Copy {
                    from_path,
                    from_rev,
                    to_path,
                    kind,
                } => {
                    let source = CopySource {
                        path: match kind {
                            CopyKind::File => validate_rel_path(from_path)?,
                            CopyKind::Any | CopyKind::Dir => validate_rel_dir_path(from_path)?,
                        },
                        rev: from_rev.unwrap_or(base_rev),
                    };
                    let dest = validate_rel_path(to_path)?;
                    copies.push((dest, source, *kind));
                }
            }
        }

        for (dest, source, kind) in copies {
            let actual = session.check_path(&source.path, Some(source.rev)).await?;
            plan.copy(dest, source, kind, actual)?;
        }

        // Every non-root ancestor has to be a directory. This also catches
        // attempts to modify children of a deleted directory or a file.
        let mut parents = BTreeSet::new();
        for path in plan
            .dirs
            .keys()
            .chain(plan.files.keys())
            .chain(&plan.deletes)
        {
            for (slash, _) in path.match_indices('/') {
                parents.insert(path[..slash].to_owned());
            }
        }
        for dir in parents {
            plan.dirs.entry(dir).or_default();
        }
        for path in &plan.deletes {
            if plan.dirs.contains_key(path) || plan.files.contains_key(path) {
                return Err(SvnError::Protocol(format!(
                    "delete conflicts with other changes at {path}"
                )));
            }
        }
        for path in plan.files.keys() {
            if plan.dirs.contains_key(path) {
                return Err(SvnError::Protocol(format!(
                    "file conflicts with directory at {path}"
                )));
            }
        }
        Ok(plan)
    }

    fn put(
        &mut self,
        path: &str,
        mode: FileContentMode,
        content: Content<'a, R>,
    ) -> Result<(), SvnError> {
        let path = validate_rel_path(path)?;
        let file = self.files.entry(path.clone()).or_default();
        if matches!(file.content, Some((_, Content::Reader(_))))
            && matches!(content, Content::Reader(_))
        {
            return Err(SvnError::Protocol(format!(
                "multiple readers for the same file at {path}"
            )));
        }
        if file.content.is_some() {
            return Err(SvnError::Protocol(format!(
                "multiple content actions for the same file at {path}"
            )));
        }
        file.content = Some((mode, content));
        Ok(())
    }

    fn copy(
        &mut self,
        dest: String,
        source: CopySource,
        kind: CopyKind,
        actual: NodeKind,
    ) -> Result<(), SvnError> {
        let path = &source.path;
        let rev = source.rev;
        match actual {
            NodeKind::File => {
                if kind == CopyKind::Dir {
                    return Err(SvnError::Protocol(format!(
                        "copy-dir source is not a directory at {path}@{rev}"
                    )));
                }
                let file = self.files.entry(dest.clone()).or_default();
                if file.copy.is_some() || matches!(file.content, Some((FileContentMode::Add, _))) {
                    return Err(SvnError::Protocol(format!(
                        "multiple content actions for the same file at {dest}"
                    )));
                }
                file.copy = Some(source);
            }
            NodeKind::Dir => {
                if kind == CopyKind::File {
                    return Err(SvnError::Protocol(format!(
                        "copy-file source is not a file at {path}@{rev}"
                    )));
                }
                let dir = self.dirs.entry(dest.clone()).or_default();
                if dir.copy.is_some() || dir.create.is_some() {
                    return Err(SvnError::Protocol(format!(
                        "multiple directory actions at {dest}"
                    )));
                }
                dir.copy = Some(source);
            }
            NodeKind::None => {
                return Err(SvnError::Protocol(format!(
                    "copy source does not exist at {path}@{rev}"
                )));
            }
            NodeKind::Unknown => {
                return Err(SvnError::Protocol(format!(
                    "copy source has unknown kind at {path}@{rev}"
                )));
            }
        }
        Ok(())
    }
}
