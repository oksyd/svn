use super::*;
use crate::Depth;

// At r0 only the repository root exists. A subdirectory cannot report
// a non-existent base, even with start_empty set.
pub(super) fn empty_report(rev: u64, depth: Depth) -> Report {
    let mut report = Report::new();
    report.push(ReportCommand::SetPath {
        path: String::new(),
        rev,
        start_empty: true,
        lock_token: None,
        depth,
    });
    report.finish();
    report
}

impl RaSvnSession {
    /// Exports a repository subtree to `dest` using `update`.
    ///
    /// This convenience helper builds a minimal "empty" report (`start_empty = true`)
    /// and drives [`crate::RaSvnSession::update_with_async_handler`] with a [`TokioFsEditor`].
    ///
    /// `options.target` is relative to the session URL; `""` exports that URL's
    /// tree. Its prefix is stripped so the target's contents are placed directly
    /// in `dest`. The destination contains exported files, without working copy
    /// metadata. Use a new or empty destination directory.
    ///
    /// Files retain their repository bytes. For keyword expansion, line ending
    /// translation and optional externals, use [`Self::export_with_options`].
    /// A failed export can leave partial output. When the server provides copy
    /// sources, a reconnectable session fetches them on demand. For custom
    /// streams use [`UpdateOptions::without_copyfrom_args`].
    ///
    /// # Example
    ///
    /// ```no_run
    /// use svn::{Depth, RaSvnSession, UpdateOptions};
    ///
    /// async fn export(session: &mut RaSvnSession) -> svn::Result<()> {
    ///     let revision = session.get_latest_rev().await?;
    ///     let options = UpdateOptions::new("", Depth::Infinity).with_rev(revision);
    ///     session.export_to_dir(&options, "exported-tree").await
    /// }
    /// ```
    pub async fn export_to_dir(
        &mut self,
        options: &UpdateOptions,
        dest: impl AsRef<Path>,
    ) -> Result<(), SvnError> {
        let rev = match options.rev {
            Some(rev) => rev,
            None => self.get_latest_rev().await?,
        };
        let options = options.clone().with_rev(rev);
        let report = empty_report(rev, options.depth);
        self.export_to_dir_with_report(&options, &report, dest)
            .await
    }

    /// Exports a repository subtree to `dest` using a caller-provided report.
    ///
    /// The destination must contain the raw base files described by `report`.
    /// Copy sources are fetched on demand when the session can reconnect.
    pub async fn export_to_dir_with_report(
        &mut self,
        options: &UpdateOptions,
        report: &Report,
        dest: impl AsRef<Path>,
    ) -> Result<(), SvnError> {
        let mut editor = TokioFsEditor::new(dest.as_ref().to_path_buf())
            .with_strip_prefix(options.target.clone());
        if options.send_copyfrom_args && self.can_reconnect() {
            editor = editor.with_history_session(self);
        }
        self.update_with_async_handler(options, report, &mut editor)
            .await
    }

    /// Exports a directory with keyword expansion and line ending translation.
    ///
    /// Use a new or empty destination. Raw files are checked against server
    /// checksums before translation. A failure may leave a partial export.
    ///
    /// [`ExportOptions::with_externals`] enables same-repository definitions
    /// with numeric or HEAD revisions, including peg revisions. Unpinned
    /// externals use HEAD even if the main tree is pinned. They use a second
    /// session and export each referenced tree recursively. Other repositories,
    /// cyclic references and occupied external targets cause an error.
    ///
    /// ```no_run
    /// use svn::{Depth, ExportOptions, RaSvnSession};
    ///
    /// async fn export(session: &mut RaSvnSession) -> svn::Result<()> {
    ///     let options = ExportOptions::new("trunk", Depth::Infinity).with_externals();
    ///     session.export_with_options(&options, "dist").await
    /// }
    /// ```
    pub async fn export_with_options(
        &mut self,
        options: &ExportOptions,
        dest: impl AsRef<Path>,
    ) -> Result<(), SvnError> {
        options.export(self, &std::path::absolute(dest)?).await
    }
}

impl RaSvnClient {
    /// Convenience wrapper for [`RaSvnSession::export_to_dir`].
    pub async fn export_to_dir(
        &self,
        options: &UpdateOptions,
        dest: impl AsRef<Path>,
    ) -> Result<(), SvnError> {
        let mut session = self.open_session().await?;
        session.export_to_dir(options, dest).await
    }

    /// Convenience wrapper for [`RaSvnSession::export_with_options`].
    pub async fn export_with_options(
        &self,
        options: &ExportOptions,
        dest: impl AsRef<Path>,
    ) -> Result<(), SvnError> {
        self.open_session()
            .await?
            .export_with_options(options, dest)
            .await
    }
}
