//! Subversion substitutions are applied only to complete, checksum-verified files.
use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use jiff::Timestamp;

use super::shared::file_exists_no_symlink;
use crate::{PropertyList, SvnError, url::join_url_path};

#[derive(Default)]
pub(super) struct Translation {
    eol: Option<&'static [u8]>,
    keywords: HashMap<String, String>,
}

impl Translation {
    pub(super) fn new(
        props: &PropertyList,
        path: &str,
        root: &str,
        eol: bool,
        keywords: bool,
    ) -> Result<Self, SvnError> {
        let mut result = Self::default();
        if eol && let Some(style) = props.get("svn:eol-style") {
            result.eol = Some(match style.as_slice() {
                b"native" if cfg!(windows) => b"\r\n",
                b"native" | b"LF" => b"\n",
                b"CRLF" => b"\r\n",
                b"CR" => b"\r",
                _ => return Err(SvnError::Protocol("invalid svn:eol-style".into())),
            });
        }
        if keywords && let Some(names) = props.get("svn:keywords") {
            let names = str::from_utf8(names)
                .map_err(|_| SvnError::Protocol("invalid UTF-8 in svn:keywords".into()))?;
            result.keywords = keyword_values(names, props, path, root);
        }
        Ok(result)
    }

    pub(super) async fn apply(self, root: &Path, dest: &Path) -> Result<(), SvnError> {
        if self.eol.is_none() && self.keywords.is_empty() {
            return Ok(());
        }
        let root = root.to_owned();
        let dest = dest.to_owned();
        super::history::blocking(move || {
            if !file_exists_no_symlink(&root, &dest)? {
                return Err(SvnError::InvalidPath("missing file for translation".into()));
            }
            let file = std::fs::File::open(&dest)?;
            let perms = file.metadata()?.permissions();
            let mut tmp = tempfile::NamedTempFile::new_in(dest.parent().unwrap_or(&root))?;
            self.translate(BufReader::new(file), BufWriter::new(&mut tmp))?;
            tmp.as_file().set_permissions(perms)?;
            tmp.persist(&dest).map_err(|e| e.error)?;
            Ok(())
        })
        .await
    }

    // Keep only a single candidate keyword, even for long lines or binary data.
    fn translate(&self, mut input: impl BufRead, mut out: impl Write) -> std::io::Result<()> {
        let mut candidate = Vec::new();
        let mut cr = false;
        let keywords = !self.keywords.is_empty();
        loop {
            let buf = input.fill_buf()?;
            if buf.is_empty() {
                break;
            }
            let mut start = 0;
            for (idx, &byte) in buf.iter().enumerate() {
                if cr {
                    cr = false;
                    if byte == b'\n' {
                        start = idx + 1;
                        continue;
                    }
                }
                if byte == b'$' && keywords {
                    if candidate.is_empty() {
                        out.write_all(&buf[start..idx])?;
                    } else {
                        let expanded = self.expand(&candidate[1..]);
                        out.write_all(expanded.as_deref().unwrap_or(&candidate))?;
                        candidate.clear();
                        if expanded.is_some() {
                            start = idx + 1;
                            continue;
                        }
                    }
                    candidate.push(byte);
                } else if matches!(byte, b'\r' | b'\n') {
                    out.write_all(&buf[start..idx])?;
                    out.write_all(&candidate)?;
                    candidate.clear();
                    out.write_all(self.eol.unwrap_or(&buf[idx..=idx]))?;
                    cr = byte == b'\r' && self.eol.is_some();
                } else if candidate.is_empty() {
                    continue;
                } else if candidate.len() < 254 {
                    candidate.push(byte);
                } else {
                    out.write_all(&candidate)?;
                    candidate.clear();
                    continue;
                }
                start = idx + 1;
            }
            out.write_all(&buf[start..])?;
            let len = buf.len();
            input.consume(len);
        }
        out.write_all(&candidate)?;
        out.flush()
    }

    fn expand(&self, token: &[u8]) -> Option<Vec<u8>> {
        let (name, suffix) = token
            .split_once(|&b| b == b':')
            .map_or((token, None), |(n, v)| (n, Some(v)));
        let value = self.keywords.get(str::from_utf8(name).ok()?)?;
        let mut out = Vec::from(b"$".as_slice());
        out.extend_from_slice(name);
        if let Some(field) = suffix.and_then(|v| v.strip_prefix(b": ")) {
            if !matches!(field.last(), Some(b' ' | b'#')) {
                return None;
            }
            out.extend_from_slice(b":: ");
            let len = field.len() - 1;
            out.extend_from_slice(&value.as_bytes()[..value.len().min(len)]);
            out.resize(token.len(), b' ');
            out.push(if value.len() > len { b'#' } else { b' ' });
        } else {
            if suffix.is_some_and(|v| !v.is_empty() && !(v.starts_with(b" ") && v.ends_with(b" ")))
            {
                return None;
            }
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.truncate(253);
            out.push(b' ');
        }
        out.push(b'$');
        Some(out)
    }
}

fn keyword_values(
    names: &str,
    props: &PropertyList,
    path: &str,
    root: &str,
) -> HashMap<String, String> {
    let prop = |name| {
        props
            .get(name)
            .and_then(|s| str::from_utf8(s).ok())
            .unwrap_or("")
    };
    let rev = prop("svn:entry:committed-rev");
    let author = prop("svn:entry:last-author");
    let (short, long) = prop("svn:entry:committed-date")
        .parse::<Timestamp>()
        .map(|date| {
            (
                date.strftime("%F %TZ").to_string(),
                date.strftime("%F %T %z (%a, %d %b %Y)").to_string(),
            )
        })
        .unwrap_or_default();
    let url = join_url_path(root, path);
    let name = path.rsplit('/').next().unwrap_or_default();
    let id = format!("{name} {rev} {short} {author}");
    let header = format!("{url} {rev} {short} {author}");
    let mut values = HashMap::new();
    for keyword in names.split_ascii_whitespace() {
        let (aliases, value): (&[&str], &str) = match keyword {
            "Rev" | "Revision" | "LastChangedRevision" => {
                (&["Rev", "Revision", "LastChangedRevision"], rev)
            }
            "Author" | "LastChangedBy" => (&["Author", "LastChangedBy"], author),
            "Date" | "LastChangedDate" => (&["Date", "LastChangedDate"], &long),
            "URL" | "HeadURL" => (&["URL", "HeadURL"], &url),
            "Id" => (&["Id"], &id),
            "Header" => (&["Header"], &header),
            _ => {
                let Some((key, fmt)) = keyword.split_once('=') else {
                    continue;
                };
                let mut result = String::new();
                let mut chars = fmt.chars();
                while let Some(ch) = chars.next() {
                    if ch != '%' {
                        result.push(ch);
                        continue;
                    }
                    match chars.next() {
                        Some('a') => result.push_str(author),
                        Some('b') => result.push_str(name),
                        Some('d') => result.push_str(&short),
                        Some('D') => result.push_str(&long),
                        Some('P') => result.push_str(path),
                        Some('r') => result.push_str(rev),
                        Some('R') => result.push_str(root),
                        Some('u') => result.push_str(&url),
                        Some('I') => result.push_str(&id),
                        Some('H') => result.push_str(&format!("{path} {rev} {short} {author}")),
                        Some('_') => result.push(' '),
                        Some('%') | None => result.push('%'),
                        Some(c) => {
                            result.push('%');
                            result.push(c);
                        }
                    }
                }
                values.insert(key.to_owned(), result);
                continue;
            }
        };
        for &alias in aliases {
            values.insert(alias.to_owned(), value.to_owned());
        }
    }
    values
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn props() -> PropertyList {
        [
            ("svn:eol-style", "CRLF"),
            ("svn:keywords", "Rev Author Id URL Date Tag=%P%_%r%_%a%%"),
            ("svn:entry:committed-date", "2026-12-29T06:07:57.999999Z"),
            ("svn:entry:committed-rev", "1"),
            ("svn:entry:last-author", "alice"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.as_bytes().to_owned()))
        .collect()
    }

    fn check(input: &[u8], output: &[u8], eol: bool, keywords: bool) {
        let translation =
            Translation::new(&props(), "trunk/my file", "svn://host/repo", eol, keywords).unwrap();
        for size in [1, 2, 3, 7, 256, 8192] {
            let mut bytes = vec![];
            translation
                .translate(BufReader::with_capacity(size, input), &mut bytes)
                .unwrap();
            assert_eq!(bytes, output, "buffer size {size}");
        }
    }

    #[test]
    fn aliases_custom_keywords_dates_and_fixed_width_fields() {
        check(
            b"$Revision: old $ $Author::   $ $Rev::     $\r\n$HeadURL$\n$Tag$\r$Id$\n$Date$",
            b"$Revision: 1 $ $Author:: a#$ $Rev:: 1   $\r\n$HeadURL: svn://host/repo/trunk/my%20file $\r\n$Tag: trunk/my file 1 alice% $\r\n$Id: my file 1 2026-12-29 06:07:57Z alice $\r\n$Date: 2026-12-29 06:07:57 +0000 (Tue, 29 Dec 2026) $",
            true, true,
        );
    }

    #[test]
    fn keyword_dates_use_whole_utc_seconds_across_day_boundaries() {
        let mut props = props();
        props.insert(
            "svn:entry:committed-date".into(),
            b"2024-03-01T00:00:00.999999+01:00".to_vec(),
        );
        let values = keyword_values("Date Short=%d Long=%D", &props, "file", "svn://host/repo");
        assert_eq!(values["Short"], "2024-02-29 23:00:00Z");
        assert_eq!(
            values["Long"],
            "2024-02-29 23:00:00 +0000 (Thu, 29 Feb 2024)"
        );
        assert_eq!(values["Date"], values["Long"]);
    }

    #[test]
    fn preserve_unrelated_bytes_and_handle_mixed_endings_across_buffers() {
        let raw = b"\xff$unknown$ $Rev:old$ $Rev$\r\nabc\r\r\ndef\n$open";
        check(
            raw,
            b"\xff$unknown$ $Rev:old$ $Rev: 1 $\r\nabc\r\r\ndef\n$open",
            false,
            true,
        );
        check(
            raw,
            b"\xff$unknown$ $Rev:old$ $Rev$\r\nabc\r\n\r\ndef\r\n$open",
            true,
            false,
        );
        let long = format!("$Rev: {} $", "x".repeat(4096));
        check(long.as_bytes(), long.as_bytes(), true, true);
    }
}
