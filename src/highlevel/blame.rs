use std::sync::Arc;

use similar::{DiffTag, DiffableStr, TextDiff};

use crate::{BlameAttribution, BlameLine, BlameOrigin, FileRev, RaSvnSession, SvnError};

impl RaSvnSession {
    /// Annotates the lines of `path` using the file revisions returned by the server.
    ///
    /// With `include_merged_revisions`, merged lines are credited to their source
    /// revision. Use [`Self::blame_file_with_origins`] to see both revisions.
    /// Lines already present at the start are credited to the first snapshot
    /// returned by `get-file-revs`. Line endings are preserved and invalid UTF-8
    /// is replaced. `max_bytes` limits each reconstructed file revision.
    pub async fn blame_file(
        &mut self,
        path: &str,
        start_rev: Option<u64>,
        end_rev: Option<u64>,
        include_merged_revisions: bool,
        max_bytes: u64,
    ) -> Result<Vec<BlameLine>, SvnError> {
        let blame = self
            .fold_file_contents(
                path,
                start_rev,
                end_rev,
                include_merged_revisions,
                max_bytes,
                Blame::update,
            )
            .await?;
        Ok(blame.lines(|line, primary, merged| {
            let source = merged.unwrap_or(primary);
            BlameLine {
                rev: source.rev,
                author: source.author.clone(),
                date: source.date.clone(),
                line,
            }
        }))
    }

    /// Annotates each line with its mainline change and any merged source.
    ///
    /// `primary` records the revision that brought a line into the requested
    /// history, including a merge commit. `merged` records the change on the
    /// source branch if the server reports it. Each path is relative to the
    /// repository root at the time of the change. Attribution uses line matches.
    /// Repeated lines can be ambiguous and manual conflict resolutions are
    /// attributed to the mainline revision.
    ///
    /// This requests merge history from `get-file-revs` and processes deltas as
    /// they arrive. Memory depends on the current file and its line metadata,
    /// independent of the number of revisions. Range, encoding and `max_bytes`
    /// semantics are the same as for [`Self::blame_file`].
    ///
    /// ```no_run
    /// use svn::RaSvnSession;
    ///
    /// async fn authors(session: &mut RaSvnSession) -> svn::Result<()> {
    ///     let lines = session.blame_file_with_origins("trunk/README", Some(1), None, 1_048_576).await?;
    ///     for line in lines {
    ///         let source = line.merged.as_ref().unwrap_or(&line.primary);
    ///         println!("r{} {} {}", source.rev, source.path, line.line.trim_end());
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub async fn blame_file_with_origins(
        &mut self,
        path: &str,
        start_rev: Option<u64>,
        end_rev: Option<u64>,
        max_bytes: u64,
    ) -> Result<Vec<BlameAttribution>, SvnError> {
        let blame = self
            .fold_file_contents(path, start_rev, end_rev, true, max_bytes, Blame::update)
            .await?;
        Ok(blame.lines(|line, primary, merged| BlameAttribution {
            line,
            primary: primary.clone(),
            merged: merged.cloned(),
        }))
    }
}

#[derive(Default)]
struct Blame {
    primary: History,
    // Changes from merged branches, pending the corresponding mainline change.
    pending: Option<History<Option<Arc<BlameOrigin>>>>,
}

#[derive(Clone)]
struct Attribution {
    primary: Arc<BlameOrigin>,
    merged: Option<Arc<BlameOrigin>>,
}

struct History<T = Attribution> {
    text: String,
    origins: Vec<T>,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            text: String::new(),
            origins: Vec::new(),
        }
    }
}

impl<T: Clone> History<T> {
    fn update(&mut self, text: &str, mut added: impl FnMut(usize) -> T) {
        if self.text == text {
            return;
        }
        let diff = TextDiff::from_lines(self.text.as_str(), text);
        let mut origins = Vec::with_capacity(diff.new_len());
        for op in diff.ops() {
            if op.tag() == DiffTag::Equal {
                origins.extend_from_slice(&self.origins[op.old_range()]);
            } else {
                origins.extend(op.new_range().map(&mut added));
            }
        }
        self.origins = origins;
        text.clone_into(&mut self.text);
    }
}

impl Blame {
    fn update(&mut self, rev: FileRev, contents: &[u8]) {
        let text = String::from_utf8_lossy(contents);
        let property = |name: &str| {
            rev.rev_props
                .get(name)
                .filter(|value| !value.is_empty())
                .map(|value| String::from_utf8_lossy(value).into_owned())
        };
        let origin = Arc::new(BlameOrigin {
            path: rev.path,
            rev: rev.rev,
            author: property("svn:author"),
            date: property("svn:date"),
        });

        if rev.merged_revision {
            let pending = self.pending.get_or_insert_with(|| History {
                text: self.primary.text.clone(),
                origins: vec![None; self.primary.origins.len()],
            });
            pending.update(&text, |_| Some(origin.clone()));
            return;
        }

        // The wire delta is against the preceding revision, which may be from
        // another branch. Compare the result separately to the last mainline
        // text, even when the merge commit itself had no text delta.
        let mut pending = self.pending.take();
        if let Some(branch) = &mut pending {
            branch.update(&text, |_| None);
        }
        self.primary.update(&text, |i| Attribution {
            primary: origin.clone(),
            merged: pending
                .as_ref()
                .and_then(|branch| branch.origins[i].clone()),
        });
    }

    fn lines<T>(
        self,
        mut map: impl FnMut(String, &BlameOrigin, Option<&BlameOrigin>) -> T,
    ) -> Vec<T> {
        self.primary
            .text
            .tokenize_lines()
            .into_iter()
            .zip(self.primary.origins)
            .map(|(line, origin)| map(line.to_owned(), &origin.primary, origin.merged.as_deref()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(rev: u64, merged: bool) -> FileRev {
        FileRev {
            path: if merged { "branch/file" } else { "trunk/file" }.into(),
            rev,
            rev_props: [
                ("svn:author".into(), format!("author{rev}").into_bytes()),
                ("svn:date".into(), format!("date{rev}").into_bytes()),
            ]
            .into(),
            prop_deltas: Vec::new(),
            merged_revision: merged,
            delta_chunks: Vec::new(),
        }
    }

    #[test]
    fn merge_without_a_delta_keeps_both_origins_across_later_edits() {
        let mut blame = Blame::default();
        blame.update(change(1, false), b"shared\n");
        blame.update(change(2, true), b"shared\nsecond\n");
        blame.update(change(3, true), b"shared\nsecond\nthird\n");
        blame.update(change(4, false), b"shared\nsecond\nthird\n");
        blame.update(change(5, false), b"shared\nsecond\nthird\n"); // property only
        blame.update(change(6, false), b"shared\ninsert\nsecond\nthird\n");

        let lines = blame.lines(|line, primary, merged| (line, primary.rev, merged.cloned()));
        assert_eq!(lines[0], ("shared\n".into(), 1, None));
        assert_eq!(lines[1], ("insert\n".into(), 6, None));
        assert_eq!(
            lines[2],
            (
                "second\n".into(),
                4,
                Some(BlameOrigin {
                    path: "branch/file".into(),
                    rev: 2,
                    author: Some("author2".into()),
                    date: Some("date2".into()),
                })
            )
        );
        assert_eq!(lines[3].1, 4);
        assert_eq!(lines[3].2.as_ref().map(|origin| origin.rev), Some(3));
    }

    #[test]
    fn merge_conflict_resolution_belongs_to_mainline() {
        let mut blame = Blame::default();
        blame.update(change(1, false), b"main\noriginal\n");
        blame.update(change(2, true), b"branch\ncontribution\n");
        blame.update(change(3, false), b"main\nresolved\ncontribution\n");
        let lines = blame.lines(|_, primary, merged| (primary.rev, merged.map(|o| o.rev)));
        assert_eq!(lines, [(1, None), (3, None), (3, Some(2))]);
    }

    #[test]
    fn replaced_lines_preserve_terminators_and_missing_metadata() {
        let mut blame = Blame::default();
        blame.update(change(1, false), b"deleted\n");
        blame.update(change(2, false), b"");
        let mut rev = change(3, false);
        rev.rev_props.clear();
        blame.update(rev, b"one\r\ntwo\rlast\xff");
        let lines = blame.lines(|line, primary, merged| {
            assert_eq!(primary.rev, 3);
            assert!(primary.author.is_none() && primary.date.is_none() && merged.is_none());
            line
        });
        assert_eq!(lines, ["one\r\n", "two\r", "last\u{fffd}"]);
    }
}
