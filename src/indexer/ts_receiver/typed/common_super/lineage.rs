//! Walk the lexical superclass of a method, never the runtime receiver.
//! The same bounded lookup drives resolution and its explanation.
use super::{CodeNode, NodeKind, Owner, Site, Targets, SLOT};
use std::fmt::Write;

const LIMIT: usize = 4;
const TRAIL_LIMIT: usize = 2048;

struct Step<'a> {
    file: &'a str,
    name: &'a str,
    owner: &'a Owner,
}

struct Lookup<'a> {
    id: &'a str,
    steps: Vec<Step<'a>>,
    review: bool,
}

impl Lookup<'_> {
    fn trail(&self, caller: &str, site: &Site) -> Option<String> {
        let mut s = String::new();
        let mut hop = site;
        let mut file = caller;
        for step in &self.steps {
            if !s.is_empty() {
                s.push_str(" → ");
            }
            write!(
                s,
                "{} extends {} L{}, required L{} from {} (exports {} L{})",
                hop.child, hop.base, hop.extends, hop.import, step.file, step.name, step.owner.line
            )
            .ok()?;
            write_reason(&mut s, file, &hop.child, hop.helper.as_ref(), hop.exposed)?;
            if s.len() > TRAIL_LIMIT {
                return None;
            }
            let Some(next) = &step.owner.lineage else {
                break;
            };
            hop = &next.link;
            file = step.file;
        }
        let last = self.steps.last()?;
        write_reason(
            &mut s,
            last.file,
            last.name,
            last.owner.helper.as_ref(),
            last.owner.exposed,
        )?;
        if let Some(at) = last.owner.unresolved {
            write!(
                s,
                ", unresolved parent of {} at {}:{at}",
                last.name, last.file
            )
            .ok()?;
        }
        (s.len() <= TRAIL_LIMIT).then_some(s)
    }
}

fn write_reason(
    s: &mut String,
    file: &str,
    class: &str,
    helper: Option<&(String, u32)>,
    exposed: Option<u32>,
) -> Option<()> {
    if let Some((helper, at)) = helper {
        write!(s, ", {class} passed to {helper} at {file}:{at}").ok()?;
    }
    if let Some(at) = exposed {
        write!(s, ", this.constructor passed at {file}:{at}").ok()?;
    }
    Some(())
}

impl Targets {
    fn common_class<'a>(&'a self, caller: &str, file: &str, method: &str) -> Option<Step<'a>> {
        if !caller.ends_with(".js")
            || !file.ends_with(".js")
            || file == caller
            || self.bare_supers.contains(file)
            || self.overrides.super_mutated(caller, method)
            || self.overrides.super_mutated(file, method)
        {
            return None;
        }
        let (path, facts) = self.typed.owners.get_key_value(file)?;
        if facts.owners.len() != 1 {
            return None;
        }
        let (name, owner) = facts.owners.iter().next()?;
        if owner.super_export.as_deref() != Some(SLOT) {
            return None;
        }
        Some(Step {
            file: path,
            name,
            owner,
        })
    }

    // An instance constructed in another file needs an own method.
    // It may not use a lexical super trail to skip a constructor.
    pub(in crate::indexer::ts_receiver::typed) fn common_owner<'a>(
        &'a self,
        caller: &str,
        file: &str,
        method: &str,
    ) -> Option<(&'a str, &'a str, &'a Owner)> {
        let step = self.common_class(caller, file, method)?;
        Some((step.owner.methods.get(method)?, step.name, step.owner))
    }

    fn lookup<'a>(&'a self, caller: &str, site: &Site, method: &str) -> Option<Lookup<'a>> {
        let mut steps = Vec::<Step<'a>>::with_capacity(2);
        let mut file = &site.module;
        let mut review = site.helper.is_some() || site.exposed.is_some();
        for _ in 0..LIMIT {
            let step = self.common_class(caller, file, method)?;
            if steps.iter().any(|prev| prev.file == step.file) {
                return None;
            }
            let owner = step.owner;
            review |=
                owner.helper.is_some() || owner.exposed.is_some() || owner.unresolved.is_some();
            steps.push(step);
            if owner.lineage.as_ref().is_some_and(|p| {
                p.link.module == caller || steps.iter().any(|v| v.file == p.link.module)
            }) {
                return None;
            }
            if let Some(id) = owner.methods.get(method) {
                let hit = Lookup { id, steps, review };
                if (hit.review || hit.steps.len() > 1) && hit.trail(caller, site).is_none() {
                    return None;
                }
                return Some(hit);
            }
            let parent = owner.lineage.as_ref()?;
            if parent
                .shadow
                .binary_search_by(|k| k.as_str().cmp(method))
                .is_ok()
            {
                return None;
            }
            file = &parent.link.module;
        }
        None
    }

    pub(in crate::indexer) fn super_id(
        &self,
        caller: &str,
        raw: &str,
        method: &str,
        review: bool,
    ) -> Option<&str> {
        let site: Site = serde_json::from_str(raw).ok()?;
        let hit = self.lookup(caller, &site, method)?;
        (hit.review == review).then_some(hit.id)
    }

    pub(in crate::indexer) fn super_label(
        &self,
        caller: &str,
        raw: &str,
        target: &CodeNode,
    ) -> Option<String> {
        let site: Site = serde_json::from_str(raw).ok()?;
        if target.file_path == site.module {
            return Some("javascript_commonjs_super".into());
        }
        let hit = self.lookup(caller, &site, &target.name)?;
        if hit.review || target.id != hit.id {
            return None;
        }
        Some(format!(
            "javascript_commonjs_ancestor {}",
            hit.trail(caller, &site)?
        ))
    }

    pub(in crate::indexer) fn super_hint(
        &self,
        caller: &str,
        raw: &str,
        target: &CodeNode,
    ) -> Option<String> {
        if target.kind != NodeKind::Method {
            return None;
        }
        let site: Site = serde_json::from_str(raw).ok()?;
        let hit = self.lookup(caller, &site, &target.name)?;
        if !hit.review || hit.id != target.id {
            return None;
        }
        serde_json::to_string(&super::super::Hint {
            origin: super::super::Origin::SuperHelper,
            assigned: None,
            line: site.extends,
            binding: hit.trail(caller, &site)?,
            field: None,
        })
        .ok()
    }
}
