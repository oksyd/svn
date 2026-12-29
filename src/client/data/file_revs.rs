use super::*;

use crate::{FileRev, FileRevContents, TextDeltaApplier};

fn params(
    path: &str,
    start: Option<u64>,
    end: Option<u64>,
    merged: bool,
) -> Result<SvnItem, SvnError> {
    let revision = |rev: Option<u64>| SvnItem::List(rev.into_iter().map(SvnItem::Number).collect());
    Ok(SvnItem::List(vec![
        SvnItem::String(validate_rel_path(path)?.into_bytes()),
        revision(start),
        revision(end),
        SvnItem::Bool(merged),
    ]))
}

struct FileRevisions<'a> {
    conn: &'a mut RaSvnConnection,
    saw_any: bool,
}

impl<'a> FileRevisions<'a> {
    async fn start(conn: &'a mut RaSvnConnection, params: SvnItem) -> Result<Self, SvnError> {
        conn.send_command("get-file-revs", params).await?;
        conn.handle_auth_request().await?;
        Ok(Self {
            conn,
            saw_any: false,
        })
    }

    async fn next(&mut self) -> Result<Option<FileRev>, SvnError> {
        match self.conn.read_item().await? {
            SvnItem::Word(word) if word == "done" => {
                let response = self.conn.read_command_response().await?;
                response.ensure_success("get-file-revs")?;
                if !self.saw_any {
                    return Err(SvnError::Protocol(
                        "The get-file-revs command didn't return any revisions".into(),
                    ));
                }
                Ok(None)
            }
            entry @ SvnItem::List(_) => {
                self.saw_any = true;
                parse_file_rev_entry(entry).map(Some)
            }
            other => Err(SvnError::Protocol(format!(
                "unexpected file-rev entry item: {}",
                other.kind()
            ))),
        }
    }

    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, SvnError> {
        let SvnItem::String(bytes) = self.conn.read_item().await? else {
            return Err(SvnError::Protocol(
                "file-rev delta chunk not a string".into(),
            ));
        };
        Ok((!bytes.is_empty()).then_some(bytes))
    }

    async fn next_raw(&mut self) -> Result<Option<FileRev>, SvnError> {
        let Some(mut rev) = self.next().await? else {
            return Ok(None);
        };
        while let Some(chunk) = self.chunk().await? {
            rev.delta_chunks.push(chunk);
        }
        Ok(Some(rev))
    }

    // Only the materializing API needs to retain a second copy of the file
    // as raw svndiff. The blame accumulator consumes the same stream in place.
    async fn fulltext(
        &mut self,
        base: &[u8],
        max_bytes: u64,
        mut chunks: Option<&mut Vec<Vec<u8>>>,
    ) -> Result<Option<Vec<u8>>, SvnError> {
        let mut delta = None;
        let mut out = LimitedVecWriter::new(max_bytes);
        while let Some(chunk) = self.chunk().await? {
            delta
                .get_or_insert_with(|| TextDeltaApplier::new(base))
                .push(&chunk, &mut out)
                .await
                .map_err(delta_error)?;
            if let Some(chunks) = &mut chunks {
                chunks.push(chunk);
            }
        }
        let Some(delta) = delta else {
            // A property-only revision leaves the previous fulltext in place.
            return Ok(None);
        };
        delta.finish(&mut out).await.map_err(delta_error)?;
        Ok(Some(out.into_inner()))
    }
}

// Our in-memory writer only fails when its byte limit is exceeded.
fn delta_error(err: SvnError) -> SvnError {
    match err {
        SvnError::Io(err) => SvnError::Protocol(err.to_string()),
        other => other,
    }
}

impl RaSvnSession {
    /// Returns file revision metadata and svndiff chunks for `path`.
    pub async fn get_file_revs(
        &mut self,
        path: &str,
        start_rev: Option<u64>,
        end_rev: Option<u64>,
        include_merged_revisions: bool,
    ) -> Result<Vec<FileRev>, SvnError> {
        let params = params(path, start_rev, end_rev, include_merged_revisions)?;
        self.with_stream_retry("get-file-revs", move |conn| {
            let params = params.clone();
            Box::pin(async move {
                let mut revisions = FileRevisions::start(conn, params).await?;
                let mut out = Vec::new();
                while let Some(rev) = revisions.next_raw().await? {
                    out.push(rev);
                }
                Ok(out)
            })
        })
        .await
    }

    /// Runs `get-file-revs`, streaming revisions to `on_rev`.
    ///
    /// This retains only one revision's raw deltas at a time. Callbacks are never
    /// replayed if the connection drops. A callback error closes the connection
    /// because the server may have already sent more revisions.
    pub async fn get_file_revs_each<F>(
        &mut self,
        path: &str,
        start_rev: Option<u64>,
        end_rev: Option<u64>,
        include_merged_revisions: bool,
        mut on_rev: F,
    ) -> Result<(), SvnError>
    where
        F: FnMut(FileRev) -> Result<(), SvnError> + Send,
    {
        let params = params(path, start_rev, end_rev, include_merged_revisions)?;
        self.ensure_connected().await?;
        let result = async {
            let mut revisions = FileRevisions::start(self.conn_mut()?, params).await?;
            while let Some(rev) = revisions.next_raw().await? {
                on_rev(rev)?;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            self.conn = None;
        }
        result
    }

    // Build a fresh accumulator per attempt. Only the current fulltext and the
    // accumulator survive between revisions. Raw delta chunks are consumed once.
    pub(crate) async fn fold_file_contents<T: Default + Send + 'static>(
        &mut self,
        path: &str,
        start_rev: Option<u64>,
        end_rev: Option<u64>,
        include_merged_revisions: bool,
        max_bytes: u64,
        apply: fn(&mut T, FileRev, &[u8]),
    ) -> Result<T, SvnError> {
        let params = params(path, start_rev, end_rev, include_merged_revisions)?;
        self.with_stream_retry("get-file-revs", move |conn| {
            let params = params.clone();
            Box::pin(async move {
                let mut revisions = FileRevisions::start(conn, params).await?;
                let mut current = Vec::new();
                let mut state = T::default();
                while let Some(rev) = revisions.next().await? {
                    if let Some(next) = revisions.fulltext(&current, max_bytes, None).await? {
                        current = next;
                    }
                    apply(&mut state, rev, &current);
                }
                Ok(state)
            })
        })
        .await
    }

    /// Returns the metadata, raw delta chunks and reconstructed bytes for every
    /// revision of a file. A revision without a delta keeps the previous bytes.
    ///
    /// This retains the entire history in memory. Use [`Self::blame_file`] for
    /// line attribution or [`Self::get_file_revs_each`] to stream raw revisions.
    /// Invalid deltas and revisions larger than `max_bytes` return
    /// [`SvnError::Protocol`] without a separate `get-file` request.
    pub async fn get_file_revs_with_contents(
        &mut self,
        path: &str,
        start_rev: Option<u64>,
        end_rev: Option<u64>,
        include_merged_revisions: bool,
        max_bytes: u64,
    ) -> Result<Vec<FileRevContents>, SvnError> {
        let params = params(path, start_rev, end_rev, include_merged_revisions)?;
        self.with_stream_retry("get-file-revs", move |conn| {
            let params = params.clone();
            Box::pin(async move {
                let mut revisions = FileRevisions::start(conn, params).await?;
                let mut out = Vec::<FileRevContents>::new();
                while let Some(mut file_rev) = revisions.next().await? {
                    let base = out.last().map_or(&[][..], |rev| rev.contents.as_slice());
                    let contents = revisions
                        .fulltext(base, max_bytes, Some(&mut file_rev.delta_chunks))
                        .await?
                        .unwrap_or_else(|| base.to_vec());
                    out.push(FileRevContents { file_rev, contents });
                }
                Ok(out)
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::svndiff::{SvndiffVersion, encode_fulltext_with_options};
    use crate::test_support::{encode_line, run_async};
    use tokio::io::{AsyncReadExt, DuplexStream};

    // Replay a response in memory, with the session rooted below the repository.
    async fn history(delta: &[u8]) -> (RaSvnSession, DuplexStream) {
        let (stream, mut peer) = tokio::io::duplex(4096);
        peer.write_all(
            b"( success ( 2 2 ( ) ( edit-pipeline ) ) ) \
              ( success ( ( ) 0: ) ) ( success ( 4:uuid ) ) \
              ( success ( ( ) 0: ) ) ( 11:/trunk/file 1 ( ) ( ) ) ",
        )
        .await
        .unwrap();
        for chunk in delta.chunks(3) {
            peer.write_all(&encode_line(&SvnItem::String(chunk.to_vec())))
                .await
                .unwrap();
        }
        peer.write_all(b"0: ( 11:/trunk/file 2 ( ) ( ) ) 0: done ( success ( ) ) ")
            .await
            .unwrap();
        peer.shutdown().await.unwrap();
        let url = SvnUrl::parse("svn://example.com/repo/trunk").unwrap();
        let session = RaSvnClient::new(url, None, None)
            .open_session_with_stream(stream)
            .await
            .unwrap();
        (session, peer)
    }

    #[test]
    fn split_windows_are_retained_only_when_requested() {
        run_async(async {
            let delta =
                encode_fulltext_with_options(SvndiffVersion::V1, b"one\ntwo\n", 0, 4).unwrap();
            let (mut session, _peer) = history(&delta).await;
            let revs = session
                .get_file_revs_with_contents("file", None, None, false, 8)
                .await
                .unwrap();
            assert_eq!(revs[0].contents, b"one\ntwo\n");
            assert_eq!(revs[1].contents, revs[0].contents);
            assert!(
                revs[0]
                    .file_rev
                    .delta_chunks
                    .iter()
                    .map(Vec::as_slice)
                    .eq(delta.chunks(3))
            );
            assert!(revs[1].file_rev.delta_chunks.is_empty());

            let (mut session, _peer) = history(&delta).await;
            let lines = session
                .blame_file("file", None, None, false, 8)
                .await
                .unwrap();
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[1].line, "two\n");
            assert!(lines.iter().all(|line| line.rev == 1));
        });
    }

    #[test]
    fn invalid_and_oversized_deltas_fail_without_fetching_fulltext() {
        run_async(async {
            let delta = encode_fulltext_with_options(SvndiffVersion::V0, b"big", 0, 2).unwrap();
            for (wire, reason) in [(delta.as_slice(), "limit"), (b"SV".as_slice(), "svndiff")] {
                for blame in [true, false] {
                    let (mut session, mut peer) = history(wire).await;
                    let err = if blame {
                        session
                            .blame_file("file", None, None, false, 2)
                            .await
                            .unwrap_err()
                    } else {
                        session
                            .get_file_revs_with_contents("file", None, None, false, 2)
                            .await
                            .unwrap_err()
                    };
                    assert!(
                        matches!(err, SvnError::Protocol(ref msg) if msg.contains(reason)),
                        "{err}"
                    );
                    drop(session);
                    let mut requests = String::new();
                    peer.read_to_string(&mut requests).await.unwrap();
                    assert!(requests.contains("get-file-revs "));
                    assert!(!requests.contains("get-file "));
                }
            }
        });
    }
}
