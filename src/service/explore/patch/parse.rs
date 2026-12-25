//! Plain, full-index Git patches. Check both blob identities before selecting
//! current locations. A deletion has no current source position.
use super::*;
use std::collections::BTreeSet;

const LIMIT: usize = 8192;

#[derive(Debug)]
struct Hunk<'a> {
    before: usize,
    after: usize,
    body: Vec<(u8, &'a str, bool)>,
}

#[derive(Debug)]
pub(super) struct File<'a> {
    pub path: &'a str,
    old: &'a str,
    new: &'a str,
    hunks: Vec<Hunk<'a>>,
}

pub(super) fn blob(bytes: &[u8], len: usize) -> String {
    fn digest<T: Digest>(bytes: &[u8]) -> String {
        let mut h = T::new();
        h.update(format!("blob {}\0", bytes.len()));
        h.update(bytes);
        hex::encode(h.finalize())
    }
    if len == 64 {
        digest::<Sha256>(bytes)
    } else {
        digest::<sha1::Sha1>(bytes)
    }
}

fn range(s: &str, sign: char) -> Result<(usize, usize)> {
    let s = s.strip_prefix(sign).ok_or_else(bad)?;
    let (a, b) = s.split_once(',').unwrap_or((s, "1"));
    let num = |s: &str| -> Result<usize> {
        s.chars()
            .all(|ch| ch.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
            .ok_or_else(bad)
    };
    let count = num(b)?;
    let start = num(a)?
        .checked_sub(usize::from(count != 0))
        .ok_or_else(bad)?;
    Ok((start, count))
}

fn bad() -> CodeFactsError {
    issue("expected a UTF-8 Git text patch with full blob IDs and unquoted a/ and b/ paths (git diff --full-index --no-renames)")
}

fn path<'a>(value: &'a str, prefix: &str) -> Result<Option<&'a str>> {
    if value == "/dev/null" {
        return Ok(None);
    }
    let p = value
        .strip_prefix(prefix)
        .ok_or_else(bad)?
        .strip_suffix('\t')
        .unwrap_or(&value[2..]);
    if p.len() > 4096
        || p.contains(['\\', ':'])
        || p.chars().any(char::is_control)
        || p.split('/')
            .any(|s| matches!(s, "" | "." | "..") || s.eq_ignore_ascii_case(".git"))
    {
        return Err(bad());
    }
    Ok(Some(p))
}

pub(super) fn parse(input: &str) -> Result<Vec<File<'_>>> {
    if input.is_empty() || input.len() > MAX_PATCH_BYTES || input.contains('\0') {
        return Err(issue("expected a nonempty Git text patch up to 1 MiB"));
    }
    if !input.ends_with('\n') {
        return Err(bad());
    }
    let mut lines = input.split_terminator('\n').peekable();
    let mut seen = BTreeSet::new();
    let mut files = vec![];
    let mut count = 0;
    while let Some(header) = lines.next() {
        if files.len() >= 128 {
            return Err(issue("patch exceeds 128 files"));
        }
        if lines.peek().is_some_and(|s| {
            matches!(
                *s,
                "new file mode 100644"
                    | "new file mode 100755"
                    | "deleted file mode 100644"
                    | "deleted file mode 100755"
            )
        }) {
            lines.next();
        }
        let index = lines
            .next()
            .and_then(|l| l.strip_prefix("index "))
            .ok_or_else(bad)?;
        let (ids, mode) = index.split_once(' ').unwrap_or((index, ""));
        let (old, new) = ids.split_once("..").ok_or_else(bad)?;
        if !matches!(mode, "" | "100644" | "100755")
            || old.len() != new.len()
            || !matches!(old.len(), 40 | 64)
            || !old
                .bytes()
                .chain(new.bytes())
                .all(|x| x.is_ascii_hexdigit())
            || old == new
        {
            return Err(bad());
        }
        let a = path(
            lines
                .next()
                .and_then(|s| s.strip_prefix("--- "))
                .ok_or_else(bad)?,
            "a/",
        )?;
        let b = path(
            lines
                .next()
                .and_then(|s| s.strip_prefix("+++ "))
                .ok_or_else(bad)?,
            "b/",
        )?;
        let p = a.or(b).ok_or_else(bad)?;
        if a.is_none() != old.bytes().all(|c| c == b'0')
            || b.is_none() != new.bytes().all(|c| c == b'0')
            || (a.is_some() && b.is_some() && a != b)
            || !seen.insert(p)
            || header != format!("diff --git a/{p} b/{p}")
        {
            return Err(bad());
        }
        let mut hunks = Vec::new();
        while lines.peek().is_some_and(|s| s.starts_with("@@ ")) {
            count += 1;
            if count > LIMIT {
                return Err(issue("patch exceeds 8192 hunks"));
            }
            let mut parts = lines.next().unwrap().split(' ').skip(1);
            let (before, mut left) = range(parts.next().ok_or_else(bad)?, '-')?;
            let (after, mut right) = range(parts.next().ok_or_else(bad)?, '+')?;
            if parts.next() != Some("@@") || left > MAX_PATCH_BYTES || right > MAX_PATCH_BYTES {
                return Err(bad());
            }
            let mut body = vec![];
            let mut changed = false;
            while left != 0 || right != 0 {
                let line = lines.next().ok_or_else(bad)?;
                let op = *line.as_bytes().first().ok_or_else(bad)?;
                if !matches!(op, b'+' | b'-' | b' ') {
                    return Err(bad());
                }
                changed |= op != b' ';
                if op != b'+' {
                    left = left.checked_sub(1).ok_or_else(bad)?
                }
                if op != b'-' {
                    right = right.checked_sub(1).ok_or_else(bad)?
                }
                let no_newline = lines.next_if_eq(&"\\ No newline at end of file").is_some();
                let row = &line[1..];
                body.push((op, row, !no_newline));
            }
            if !changed {
                return Err(bad());
            }
            hunks.push(Hunk {
                before,
                after,
                body,
            });
        }
        if hunks.is_empty() {
            return Err(bad());
        }
        files.push(File {
            path: p,
            old,
            new,
            hunks,
        })
    }
    Ok(files)
}

impl File<'_> {
    pub fn deleted(&self) -> bool {
        self.new.bytes().all(|c| c == b'0')
    }

    pub fn verify(&self, text: &str) -> Result<Vec<usize>> {
        let mismatch = || {
            issue(&format!("patch does not match the current or original blob for {}. Regenerate the full-index patch",self.path))
        };
        if !self.deleted() && blob(text.as_bytes(), self.new.len()) != self.new {
            return Err(mismatch());
        }
        let mut lines = text.split_inclusive('\n');
        let mut original = String::new();
        let (mut before, mut after) = (0, 0);
        let mut added = vec![];
        for h in &self.hunks {
            if h.after < after || h.before < before || h.after - after != h.before - before {
                return Err(bad());
            }
            while after < h.after {
                original.push_str(lines.next().ok_or_else(mismatch)?);
                after += 1;
                before += 1;
            }
            for &(op, row, lf) in &h.body {
                if op != b'-' {
                    let next = lines.next().ok_or_else(mismatch)?;
                    if next.ends_with('\n') != lf || next.strip_suffix('\n').unwrap_or(next) != row
                    {
                        return Err(mismatch());
                    }
                    after += 1;
                    if op == b'+' && !row.trim().is_empty() {
                        added.push(after)
                    }
                }
                if op != b'+' {
                    if !original.is_empty() && !original.ends_with('\n') {
                        return Err(bad());
                    }
                    original.push_str(row);
                    if lf {
                        original.push('\n')
                    }
                    before += 1;
                }
            }
        }
        for row in lines {
            if !original.is_empty() && !original.ends_with('\n') {
                return Err(bad());
            }
            original.push_str(row)
        }
        if self.old.bytes().all(|c| c == b'0') {
            if !original.is_empty() {
                return Err(mismatch());
            }
        } else if blob(original.as_bytes(), self.old.len()) != self.old {
            return Err(mismatch());
        }
        Ok(added)
    }
}
