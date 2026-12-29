use crate::{
    SvnError, SvnUrl,
    path::{validate_rel_dir_path, validate_rel_path},
};

fn decode_path(path: &str) -> Result<String, SvnError> {
    percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .map(|s| s.into_owned())
        .map_err(|_| SvnError::InvalidUrl("invalid UTF-8 in repository path".into()))
}

/// Compare normalized authorities and require a boundary after the repository name.
pub(super) fn relative_url(root: &str, url: &str) -> Result<String, SvnError> {
    let root = root.trim_end_matches('/');
    let url = SvnUrl::parse(url)?;
    if url.url.trim_end_matches('/') == root {
        return Ok(String::new());
    }
    let path = url
        .url
        .strip_prefix(root)
        .and_then(|s| s.strip_prefix('/'))
        .ok_or_else(|| SvnError::InvalidUrl("URL is outside the repository".into()))?;
    validate_rel_dir_path(&decode_path(path)?)
}

fn resolve(root: &str, directory: &str, source: &str) -> Result<String, SvnError> {
    if let Some(path) = source.strip_prefix("^/") {
        return validate_rel_dir_path(&decode_path(path)?);
    }
    if source.starts_with("../") || source.starts_with("./") {
        let path = decode_path(source)?;
        let mut parts: Vec<_> = directory.split('/').filter(|s| !s.is_empty()).collect();
        for segment in path.split('/') {
            match segment {
                "." | "" => (),
                ".." => {
                    parts.pop().ok_or_else(|| {
                        SvnError::InvalidUrl("external escapes the repository".into())
                    })?;
                }
                part => parts.push(part),
            }
        }
        return validate_rel_dir_path(&parts.join("/"));
    }
    if source.starts_with('/') {
        let (scheme, rest) = root
            .split_once("://")
            .ok_or_else(|| SvnError::InvalidUrl(root.into()))?;
        let authority = rest.split('/').next().unwrap_or_default();
        let url = if source.starts_with("//") {
            format!("{scheme}:{source}")
        } else {
            format!("{scheme}://{authority}{source}")
        };
        return relative_url(root, &url);
    }
    relative_url(root, source)
}

#[derive(Debug)]
pub(super) struct External {
    source: String,
    pub target: String,
    pub rev: u64,
    peg: u64,
}

fn revision(s: &str, head: u64) -> Result<u64, SvnError> {
    if s == "HEAD" {
        Ok(head)
    } else {
        s.parse()
            .map_err(|_| SvnError::Protocol("expected a numeric external revision or HEAD".into()))
    }
}

impl External {
    pub(super) async fn location(
        &self,
        history: &mut super::history::RepositoryHistory,
    ) -> Result<String, SvnError> {
        if self.peg == self.rev || self.source.is_empty() {
            return Ok(self.source.clone());
        }
        let location = history
            .session_at("")
            .await?
            .get_locations(&self.source, self.peg, &[self.rev])
            .await?
            .into_iter()
            .find(|l| l.rev == self.rev)
            .ok_or_else(|| {
                SvnError::InvalidPath("external has no location at requested revision".into())
            })?;
        validate_rel_dir_path(&location.path)
    }

    pub(super) fn parse(
        line: &str,
        root: &str,
        directory: &str,
        head: u64,
    ) -> Result<Option<Self>, SvnError> {
        let invalid = || SvnError::Protocol("invalid svn:externals definition".into());
        let args = shlex::split(line).ok_or_else(invalid)?;
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let (source, target, rev) = match args.as_slice() {
            [] => return Ok(None),
            [a, b] if b.contains("://") => (*b, *a, None),
            [a, b] => (*a, *b, None),
            ["-r", r, url, target] | [target, "-r", r, url] => (*url, *target, Some(*r)),
            [r, url, target] if r.starts_with("-r") => (*url, *target, Some(&r[2..])),
            [target, r, url] if r.starts_with("-r") => (*url, *target, Some(&r[2..])),
            _ => return Err(invalid()),
        };
        if target.starts_with(['/', '\\']) || target.contains(':') {
            return Err(SvnError::InvalidPath("unsafe external target".into()));
        }
        let target = validate_rel_path(target)?;
        let (source, peg) = match source.rsplit_once('@') {
            Some((url, "")) => (url, None),
            Some((url, r)) if !r.contains('/') => (url, Some(revision(r, head)?)),
            _ => (source, None),
        };
        let rev = rev
            .map(|r| revision(r, head))
            .transpose()?
            .or(peg)
            .unwrap_or(head);
        Ok(Some(Self {
            source: resolve(root, directory, source)?,
            target,
            rev,
            peg: peg.unwrap_or(head),
        }))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn parse(line: &str) -> Result<Option<External>, SvnError> {
        External::parse(line, "svn://host:3690/repo", "trunk/src", 99)
    }

    #[test]
    fn accepts_svn_url_forms_and_quoted_targets() {
        for line in [
            "^/lib%20a 'my lib'",
            "../../lib%20a \"my lib\"",
            r"/repo/lib%20a my\ lib",
            "//host/repo/lib%20a 'my lib'",
            "'my lib' svn://host/repo/lib%20a",
        ] {
            let ext = parse(line).unwrap().unwrap();
            assert_eq!(ext.source, "lib a");
            assert_eq!(ext.target, "my lib");
            assert_eq!((ext.rev, ext.peg), (99, 99));
        }
        assert!(parse("  # comment").unwrap().is_none());
        assert!(parse("").unwrap().is_none());
    }

    #[test]
    fn supports_peg_and_operative_revisions() {
        for line in [
            "-r 7 ^/lib@10 dst",
            "-r7 ^/lib@10 dst",
            "dst -r7 svn://host/repo/lib@10",
        ] {
            let ext = parse(line).unwrap().unwrap();
            assert_eq!((ext.rev, ext.peg), (7, 10));
        }
        let ext = parse("^/lib@7 dst").unwrap().unwrap();
        assert_eq!((ext.rev, ext.peg), (7, 7));
        let ext = parse("-r7 ^/lib dst").unwrap().unwrap();
        assert_eq!((ext.rev, ext.peg), (7, 99));
    }

    #[test]
    fn rejects_cross_repository_sources_and_unsafe_targets() {
        for line in [
            "svn://host/repo2/file dst",
            "svn://other/repo/file dst",
            "//user@host/repo/file dst",
            "svn+ssh://host/repo/file dst",
            "^/../other dst",
            "../../../other dst",
            "^/file ../dst",
            "^/file /dst",
            "^/file C:/dst",
            "^/file a/../../dst",
            "^/file ''",
            "^/file@bad dst",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }
}
