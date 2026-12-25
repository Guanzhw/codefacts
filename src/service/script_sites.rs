//! Collect possible call sites for source excerpts or definition checks.
//! These distances include heuristics and cannot establish a call chain.
use super::{CodeEdge, CodeFacts, CodeNode, HashMap, Result};

pub(super) const HOPS: usize = 5;
pub(super) const OPTIONS: usize = 8192;
pub(super) const SOURCES: usize = 768;

#[derive(Default)]
pub(super) struct Search {
    pub(super) dist: HashMap<String, usize>,
    pub(super) edges: Vec<CodeEdge>,
    pub(super) limited: bool,
}

impl Search {
    pub(super) fn scan(
        cf: &CodeFacts,
        a: &[CodeNode],
        scope: Option<&str>,
        hops: usize,
        goal: Option<&str>,
    ) -> Result<Self> {
        let mut g = Self::default();
        let mut current = Vec::new();
        for n in a {
            g.dist.insert(n.id.clone(), 0);
            current.push(n.id.clone());
        }
        let mut left = SOURCES;
        for step in 1..=hops {
            if current.is_empty() {
                break;
            }
            if current.len() > left {
                g.limited = true;
                current.truncate(left);
            }
            if current.is_empty() || g.edges.len() == OPTIONS {
                g.limited = true;
                break;
            }
            let room = OPTIONS - g.edges.len();
            let mut out = cf.store.call_outline_sites(&current, scope, room + 1)?;
            left -= current.len();
            current.clear();
            if out.len() > room {
                g.limited = true;
                out.truncate(room);
            }
            for e in out {
                if goal == Some(e.target.as_str()) {
                    g.edges.push(e);
                    continue;
                }
                if step == hops && goal.is_some() {
                    continue;
                }
                if step < hops && !g.dist.contains_key(&e.target) {
                    g.dist.insert(e.target.clone(), step);
                    current.push(e.target.clone());
                }
                g.edges.push(e);
            }
        }
        Ok(g)
    }
}
