//! Only spend a definition request on an invocation whose callee already
//! has a checked suffix to the goal. Names and distances affect ordering,
//! never the returned proof. The output is rebuilt independently.
use super::*;

pub(super) const WINDOW: usize = CHECKS * 8;

#[derive(Default)]
pub(super) struct Schedule<'a> {
    by_target: HashMap<&'a str, Vec<(usize, Option<usize>)>>,
    edges: &'a [CodeEdge],
    tests: HashSet<&'a str>,
    seen: HashSet<usize>,
    applied: usize,
    distance: HashMap<&'a str, usize>,
    proved: HashSet<(usize, &'a str)>,
    depth: usize,
}

impl<'a> Schedule<'a> {
    pub(super) fn new(scan: &'a Scan, goal: &'a CodeNode, batch: &'a Batch, depth: usize) -> Self {
        let mut s = Self {
            edges: &scan.options.edges,
            depth,
            ..Self::default()
        };
        s.tests.extend(scan.tests.iter().map(String::as_str));
        let by_token: HashMap<_, _> = batch
            .calls
            .iter()
            .enumerate()
            .map(|(i, e)| (key(e), i))
            .collect();
        let known: HashSet<_> = batch.targets.iter().map(|n| n.id.as_str()).collect();
        for (index, e) in s.edges.iter().enumerate() {
            let token = if candidate(e) {
                if !known.contains(e.target.as_str()) {
                    continue;
                }
                let Some(&i) = by_token.get(&key(e)) else {
                    continue;
                };
                Some(i)
            } else {
                None
            };
            s.by_target
                .entry(&e.target)
                .or_default()
                .push((index, token));
        }
        s.extend(&goal.id, 0);
        s
    }

    fn extend(&mut self, start: &'a str, distance: usize) {
        let mut todo = VecDeque::from([(start, distance)]);
        while let Some((id, d)) = todo.pop_front() {
            if self.distance.get(id).is_some_and(|&prev| prev <= d) {
                continue;
            }
            self.distance.insert(id, d);
            if d >= self.depth || self.tests.contains(id) {
                continue;
            }
            for (index, token) in self.by_target.get(id).into_iter().flatten() {
                if token.is_none_or(|i| self.proved.contains(&(i, id))) {
                    todo.push_back((&self.edges[*index].source, d + 1));
                }
            }
        }
    }

    fn update(&mut self, batch: &'a Batch, out: &change_review::Outcome) {
        for &(target, token) in &out.matched[self.applied..] {
            let id = batch.targets[target].id.as_str();
            self.proved.insert((token, id));
            if let Some(&d) = self.distance.get(id) {
                if d < self.depth
                    && self
                        .by_target
                        .get(id)
                        .is_some_and(|es| es.iter().any(|(_, i)| *i == Some(token)))
                {
                    self.extend(&batch.calls[token].source, d + 1);
                }
            }
        }
        self.applied = out.matched.len();
    }

    pub(super) fn next(&mut self, batch: &'a Batch, out: &change_review::Outcome) -> Option<usize> {
        self.update(batch, out);
        let mut best = None;
        for (&id, &d) in &self.distance {
            if d >= self.depth || self.tests.contains(id) {
                continue;
            }
            for &(index, token) in self.by_target.get(id).into_iter().flatten() {
                let Some(i) = token else { continue };
                if self.seen.contains(&i) {
                    continue;
                }
                let src = self.edges[index].source.as_str();
                if self.distance.get(src).is_some_and(|&prev| prev <= d + 1) {
                    continue;
                }
                if d + 1 == self.depth && !self.tests.contains(src) {
                    continue;
                }
                let rank = (d, index, i);
                if best.is_none_or(|prev| rank < prev) {
                    best = Some(rank);
                }
            }
        }
        let (_, _, id) = best?;
        self.seen.insert(id);
        Some(id)
    }

    pub(super) fn requested(&self) -> usize {
        self.seen.len()
    }
}
