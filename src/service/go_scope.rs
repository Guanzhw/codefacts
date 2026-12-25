//! Static edges guarded by mutually exclusive Go build constraints cannot
//! coexist on one path. Preserve distinct alternatives during traversal.
use crate::types::CodeEdge;
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub(super) struct Scope(Vec<(String, bool)>);
impl Scope {
    pub fn restricted(&self) -> bool {
        !self.0.is_empty()
    }
    pub fn step(&self, edge: &CodeEdge) -> Option<Self> {
        if !edge.file_path.ends_with(".go") {
            return Some(self.clone());
        }
        self.with_hint(
            edge.metadata
                .as_ref()
                .and_then(|m| m.get("receiver_hint"))
                .map(String::as_str),
        )
    }
    pub fn with_hint(&self, hint: Option<&str>) -> Option<Self> {
        let mut next = self.clone();
        if let Some(tag) = hint.and_then(|s| s.rsplit_once(" [")?.1.strip_suffix(']')) {
            let name = tag.strip_prefix('!').unwrap_or(tag);
            let positive = name == tag;
            let release = |t: &str| t.strip_prefix("go1.").and_then(|n| n.parse::<u32>().ok());
            for (other, p) in &next.0 {
                if *p == positive {
                    continue;
                }
                if name == other {
                    return None;
                }
                if let (Some(a), Some(b)) = (release(name), release(other)) {
                    if (positive && a >= b) || (!positive && a <= b) {
                        return None;
                    }
                }
            }
            let fact = (name.to_owned(), positive);
            if let Err(i) = next.0.binary_search(&fact) {
                next.0.insert(i, fact)
            }
        }
        Some(next)
    }
}
