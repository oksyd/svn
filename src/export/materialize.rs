//! Observe properties alongside a raw update. Translating only after close-file
//! keeps both svndiff bases and checksum validation in repository byte order.
use super::api::empty_report;
use super::externals::{External, relative_url};
use super::history::{RepositoryHistory, blocking};
use super::shared::{create_dir_all_no_symlink_async, map_repo_path_to_fs};
use super::translate::Translation;
use super::*;
use crate::{
    Depth, NodeKind, PropertyList, SvnUrl,
    path::{join, validate_rel_dir_path},
};

struct Directory {
    path: String,
    dest: PathBuf,
    definitions: String,
}

struct ExportEditor<'a> {
    props: HashMap<String, PropertyList>,
    externals: Vec<Directory>,
    options: &'a ExportOptions,
    inner: TokioFsEditor,
    root: &'a str,
    source: &'a str,
}

impl ExportEditor<'_> {
    fn repository_path(&self, dest: &Path) -> Result<String, SvnError> {
        // The relative part consists solely of validated UTF-8 editor paths.
        let path = dest
            .strip_prefix(self.inner.root())
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| SvnError::InvalidPath("invalid export path".into()))?;
        Ok(join(
            self.source,
            &path.replace(std::path::MAIN_SEPARATOR, "/"),
        ))
    }
}

impl AsyncEditorEventHandler for ExportEditor<'_> {
    fn on_event<'a>(
        &'a mut self,
        event: EditorEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), SvnError>> + Send + 'a>> {
        Box::pin(async move {
            match event {
                EditorEvent::ChangeDirProp {
                    dir_token,
                    name,
                    value: Some(value),
                } if self.options.include_externals && name == "svn:externals" => {
                    let dest = self.inner.state.dir(&dir_token)?;
                    self.externals.push(Directory {
                        path: self.repository_path(dest)?,
                        dest: dest.to_owned(),
                        definitions: String::from_utf8(value).map_err(|_| {
                            SvnError::Protocol("invalid UTF-8 in svn:externals".into())
                        })?,
                    });
                    Ok(())
                }
                EditorEvent::ChangeFileProp {
                    file_token,
                    name,
                    value,
                } if matches!(
                    name.as_str(),
                    "svn:eol-style"
                        | "svn:keywords"
                        | "svn:entry:committed-rev"
                        | "svn:entry:committed-date"
                        | "svn:entry:last-author"
                ) =>
                {
                    self.inner.state.file(&file_token)?;
                    let props = self.props.entry(file_token).or_default();
                    if let Some(value) = value {
                        props.insert(name, value);
                    } else {
                        props.remove(&name);
                    }
                    Ok(())
                }
                EditorEvent::CloseFile { ref file_token, .. }
                    if let Some(props) = self.props.remove(file_token)
                        && (props.contains_key("svn:eol-style")
                            || props.contains_key("svn:keywords")) =>
                {
                    let dest = self.inner.state.file(file_token)?.dest.clone();
                    let source = self.repository_path(&dest)?;
                    let translation = self.options.translation(&props, &source, self.root)?;
                    self.inner.on_event(event).await?;
                    translation.apply(self.inner.root(), &dest).await
                }
                _ => self.inner.on_event(event).await,
            }
        })
    }
}

impl ExportOptions {
    fn translation(
        &self,
        props: &PropertyList,
        path: &str,
        root: &str,
    ) -> Result<Translation, SvnError> {
        Translation::new(props, path, root, self.translate_eol, self.expand_keywords)
    }

    async fn tree(
        &self,
        session: &mut RaSvnSession,
        root: &str,
        source: &str,
        options: UpdateOptions,
        dest: &Path,
        rev: u64,
    ) -> Result<Vec<Directory>, SvnError> {
        let mut editor = ExportEditor {
            props: HashMap::new(),
            externals: Vec::new(),
            inner: TokioFsEditor::new(dest).with_strip_prefix(&options.target),
            root,
            source,
            options: self,
        };
        let report = empty_report(rev, options.depth);
        session
            .update_with_async_handler(
                &options.with_rev(rev).without_copyfrom_args(),
                &report,
                &mut editor,
            )
            .await?;
        Ok(editor.externals)
    }

    pub(super) async fn export(
        &self,
        session: &mut RaSvnSession,
        dest: &Path,
    ) -> Result<(), SvnError> {
        let root = session
            .repos_root_url()
            .ok_or_else(|| SvnError::Protocol("export requires the repository root URL".into()))?;
        let root = SvnUrl::parse(root)?.url;
        let base = relative_url(&root, &session.client().base_url().url)?;
        let target = validate_rel_dir_path(&self.target)?;
        let rev = match self.rev {
            Some(rev) => rev,
            None => session.get_latest_rev().await?,
        };
        let options = UpdateOptions::new(&target, self.depth);
        let source = join(&base, &target);
        let dirs = self
            .tree(session, &root, &source, options, dest, rev)
            .await?;
        if dirs.is_empty() {
            return Ok(());
        }
        if !session.can_reconnect() {
            return Err(SvnError::Protocol(
                "externals require a reconnectable session".into(),
            ));
        }
        let head = if self.rev.is_some() {
            session.get_latest_rev().await?
        } else {
            rev
        };
        let mut history = RepositoryHistory::new(session.client().clone(), session.repos_uuid());
        // Track ancestors per branch. Siblings may reference the same source.
        let mut pending = vec![(dirs, vec![(source, rev)])];
        while let Some((dirs, ancestors)) = pending.pop() {
            for dir in dirs {
                for line in dir.definitions.lines() {
                    let Some(ext) = External::parse(line, &root, &dir.path, head)? else {
                        continue;
                    };
                    let source = ext.location(&mut history).await?;
                    if ancestors
                        .iter()
                        .any(|(path, rev)| path == &source && *rev == ext.rev)
                    {
                        return Err(SvnError::InvalidPath(
                            "cyclic svn:externals definition".into(),
                        ));
                    }
                    let target = map_repo_path_to_fs(&dir.dest, None, &ext.target, false)?;
                    let children = self
                        .external(&mut history, &root, dest, &source, ext.rev, target)
                        .await?;
                    if !children.is_empty() {
                        let mut chain = ancestors.clone();
                        chain.push((source, ext.rev));
                        pending.push((children, chain));
                    }
                }
            }
        }
        Ok(())
    }

    async fn external(
        &self,
        history: &mut RepositoryHistory,
        root: &str,
        dest: &Path,
        source: &str,
        rev: u64,
        target: PathBuf,
    ) -> Result<Vec<Directory>, SvnError> {
        let session = history.session_at("").await?;
        let kind = session.check_path(source, Some(rev)).await?;
        let parent = target
            .parent()
            .ok_or_else(|| SvnError::InvalidPath("external target has no parent".into()))?;
        create_dir_all_no_symlink_async(dest, parent).await?;
        match kind {
            NodeKind::Dir => {
                tokio::fs::create_dir(&target).await?;
                let session = history.session_at(source).await?;
                let options = UpdateOptions::new("", Depth::Infinity);
                self.tree(session, root, source, options, &target, rev)
                    .await
            }
            NodeKind::File => {
                let (tmp, props) = history.stage_file(source, rev, target.clone()).await?;
                self.translation(&props, source, root)?
                    .apply(dest, &tmp)
                    .await?;
                blocking(move || tmp.persist_noclobber(target).map_err(|e| e.error.into())).await?;
                Ok(Vec::new())
            }
            _ => Err(SvnError::InvalidPath(format!(
                "external source not found: {source}@{rev}"
            ))),
        }
    }
}
