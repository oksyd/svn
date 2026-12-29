mod blame;
mod diff;

use crate::{BlameAttribution, BlameLine, RaSvnClient, SvnError};

impl RaSvnClient {
    /// Convenience wrapper for [`RaSvnSession::diff_unified`](crate::RaSvnSession::diff_unified).
    pub async fn diff_unified(
        &self,
        old_path: &str,
        old_rev: u64,
        new_path: &str,
        new_rev: u64,
        max_bytes: u64,
    ) -> Result<String, SvnError> {
        self.open_session()
            .await?
            .diff_unified(old_path, old_rev, new_path, new_rev, max_bytes)
            .await
    }

    /// Convenience wrapper for [`RaSvnSession::diff_file_unified`](crate::RaSvnSession::diff_file_unified).
    pub async fn diff_file_unified(
        &self,
        path: &str,
        old_rev: u64,
        new_rev: u64,
        max_bytes: u64,
    ) -> Result<String, SvnError> {
        self.open_session()
            .await?
            .diff_file_unified(path, old_rev, new_rev, max_bytes)
            .await
    }

    /// Convenience wrapper for [`RaSvnSession::blame_file`](crate::RaSvnSession::blame_file).
    pub async fn blame_file(
        &self,
        path: &str,
        start_rev: Option<u64>,
        end_rev: Option<u64>,
        include_merged_revisions: bool,
        max_bytes: u64,
    ) -> Result<Vec<BlameLine>, SvnError> {
        self.open_session()
            .await?
            .blame_file(
                path,
                start_rev,
                end_rev,
                include_merged_revisions,
                max_bytes,
            )
            .await
    }

    /// Convenience wrapper for [`RaSvnSession::blame_file_with_origins`](crate::RaSvnSession::blame_file_with_origins).
    pub async fn blame_file_with_origins(
        &self,
        path: &str,
        start_rev: Option<u64>,
        end_rev: Option<u64>,
        max_bytes: u64,
    ) -> Result<Vec<BlameAttribution>, SvnError> {
        self.open_session()
            .await?
            .blame_file_with_origins(path, start_rev, end_rev, max_bytes)
            .await
    }
}
