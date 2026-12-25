//! HEAD against the refreshed current source (including untracked files).
use super::*;
mod git;
const FILE: usize = 2 * 1024 * 1024;
const SIDE: usize = 32 * 1024 * 1024;
fn limit() -> CodeFactsError {
    issue("Git comparison limit reached. Narrow path_prefix or provide a smaller patch")
}
fn check(text: &str) -> Result<()> {
    if text.len() > FILE
        || text.as_bytes().contains(&0)
        || text.lines().take(100_001).count() > 100_000
    {
        return Err(limit());
    }
    Ok(())
}

impl CodeFacts {
    pub(in crate::service) fn check_head(&self, head: &str, deadline: Instant) -> Result<()> {
        if git::head(self.root(), deadline)? != head {
            return Err(issue("Git HEAD moved during review. Retry"));
        }
        Ok(())
    }

    pub(in crate::service) fn head_changes(
        &self,
        prefix: Option<&str>,
        hashes: &HashMap<String, String>,
        details: bool,
    ) -> Result<Changes> {
        let scope = prefix
            .map(|p| self.normalized_path_prefix(p))
            .transpose()?
            .flatten();
        let selected = |p: &str| scope.as_deref().is_none_or(|s| path_matches_prefix(p, s));
        let deadline = Instant::now() + Duration::from_secs(12);
        let head = git::head(self.root(), deadline)?;
        let tree = git::read(
            self.root(),
            &["ls-tree", "-r", "-z", &head],
            vec![],
            16 * 1024 * 1024,
            deadline,
        )?;
        let mut index = HashMap::new();
        for (k, item) in tree
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .enumerate()
        {
            if k >= 200_000 {
                return Err(limit());
            }
            let (meta, path) = std::str::from_utf8(item)
                .ok()
                .and_then(|s| s.split_once('\t'))
                .ok_or_else(|| issue("Git tree names must be UTF-8"))?;
            if selected(path) {
                let hash = meta
                    .split_whitespace()
                    .nth(2)
                    .filter(|s| s.len() == head.len() && s.bytes().all(|c| c.is_ascii_hexdigit()))
                    .ok_or_else(|| issue("invalid Git tree entry"))?;
                index.insert(
                    path,
                    (
                        meta.starts_with("100644 blob ") || meta.starts_with("100755 blob "),
                        hash,
                    ),
                );
            }
        }
        let skipped = index
            .keys()
            .filter(|&&path| !hashes.contains_key(path))
            .count();
        let mut paths = hashes.keys().filter(|p| selected(p)).collect::<Vec<_>>();
        paths.sort_unstable();
        let (mut total, mut current) = (0, 0);
        let mut pending = Vec::new();
        let mut ids = vec![];
        for path in paths {
            if Instant::now() >= deadline {
                return Err(limit());
            }
            let n = fs::metadata(self.root().join(path))?.len();
            if n > FILE as u64 || total + n > 128 * 1024 * 1024 {
                return Err(limit());
            }
            total += n;
            let source = self.exploration_source(path, Some(&hashes[path]))?;
            let old = index.get(path.as_str()).copied();
            if let Some((regular, hash)) = old {
                if !regular {
                    return Err(issue("HEAD path is not a regular file"));
                }
                if hash == parse::blob(source.text.as_bytes(), hash.len()) {
                    continue;
                }
            }
            let text = source.text.replace("\r\n", "\n");
            if let Some((_, hash)) = old {
                if text.len() != source.text.len()
                    && parse::blob(text.as_bytes(), hash.len()) == hash
                {
                    continue;
                }
                ids.push(hash);
            }
            check(&text)?;
            current += text.len();
            if current > SIDE || pending.len() >= 128 {
                return Err(limit());
            }
            pending.push((path, old.is_some(), text));
        }
        let mut originals = git::originals(self.root(), &ids, deadline)?.into_iter();
        let mut files = Vec::new();
        for (path, tracked, now) in pending {
            let prev = if tracked {
                originals
                    .next()
                    .ok_or_else(|| issue("no original Git blob"))?
            } else {
                String::new()
            };
            if tracked && now == prev {
                continue;
            }
            let mut added = vec![];
            if details {
                let diff = similar::TextDiff::configure()
                    .deadline(deadline)
                    .diff_lines(&prev, &now);
                for row in diff.iter_all_changes() {
                    if row.tag() == similar::ChangeTag::Insert && !row.value().trim().is_empty() {
                        if let Some(i) = row.new_index() {
                            added.push(i + 1)
                        }
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(limit());
            }
            files.push(Change {
                path: path.clone(),
                added,
            });
        }
        self.check_head(&head, deadline)?;
        Ok(Changes {
            head: Some(head),
            files,
            skipped,
            notes: vec![],
        })
    }
}
