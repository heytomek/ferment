//! Dependency queries over the index's edge table: brew's
//! `select_includes` (direct) and `Dependency.expand` (recursive) with the
//! include and ignore rules of `DependenciesHelpers`.

use crate::api::DepTags;
use crate::index::{FormulaId, Index};
use std::collections::HashMap;

/// Which dependency kinds a query includes (`--include-build` etc.).
#[derive(Debug, Clone, Copy, Default)]
pub struct Includes {
    pub build: bool,
    pub test: bool,
    pub optional: bool,
    pub skip_recommended: bool,
}

impl Includes {
    /// brew's `includes`/`ignores` test for one edge. Test dependencies only
    /// count for the root formula of a recursive expansion.
    fn keeps(self, tags: DepTags, test_allowed: bool) -> bool {
        let build = tags.has(DepTags::BUILD);
        let test = tags.has(DepTags::TEST);
        let optional = tags.has(DepTags::OPTIONAL);
        let recommended = tags.has(DepTags::RECOMMENDED);
        if self.skip_recommended && recommended {
            return false;
        }
        let required = !build && !test && !optional && !recommended;
        required
            || recommended
            || (self.build && build)
            || (self.test && test && test_allowed)
            || (self.optional && optional)
    }
}

/// A dependency in a query result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dep {
    pub name: String,
    pub id: Option<FormulaId>,
    pub tags: DepTags,
}

fn target(index: &Index, name: &str, id: Option<FormulaId>) -> Option<FormulaId> {
    id.or_else(|| index.resolve_formula(name))
}

/// Direct dependencies of `id` that the includes keep, in declared order.
pub fn direct(index: &Index, id: FormulaId, includes: Includes) -> Vec<Dep> {
    let mut deps: Vec<Dep> = Vec::new();
    for edge in index.formula_deps(id) {
        if !includes.keeps(edge.tags, true) || deps.iter().any(|dep| dep.name == edge.name) {
            continue;
        }
        let target = target(index, edge.name, edge.id);
        let name = target.map_or(edge.name, |found| index.formula_name(found));
        deps.push(Dep {
            name: name.to_owned(),
            id: target,
            tags: edge.tags,
        });
    }
    deps
}

/// brew's `merge_tags`: build only when every occurrence is build-only,
/// test when any is, and the strongest necessity.
fn merge_tags(all: &[DepTags]) -> DepTags {
    let mut bits = 0;
    if all.iter().all(|tags| tags.has(DepTags::BUILD)) {
        bits |= DepTags::BUILD;
    }
    if all.iter().any(|tags| tags.has(DepTags::TEST)) {
        bits |= DepTags::TEST;
    }
    if !all
        .iter()
        .any(|tags| !tags.has(DepTags::RECOMMENDED) && !tags.has(DepTags::OPTIONAL))
    {
        bits |= if all.iter().any(|tags| tags.has(DepTags::RECOMMENDED)) {
            DepTags::RECOMMENDED
        } else {
            DepTags::OPTIONAL
        };
    }
    DepTags(bits)
}

/// brew's `merge_repeats`: one entry per name at its first position.
fn merge_repeats(all: Vec<Dep>) -> Vec<Dep> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, (Option<FormulaId>, Vec<DepTags>)> = HashMap::new();
    for dep in all {
        let group = groups.entry(dep.name.clone()).or_insert_with(|| {
            order.push(dep.name.clone());
            (dep.id, Vec::new())
        });
        group.1.push(dep.tags);
    }
    order
        .into_iter()
        .map(|name| {
            let (id, tags) = groups.remove(&name).expect("every name has a group");
            Dep {
                name,
                id,
                tags: merge_tags(&tags),
            }
        })
        .collect()
}

struct Expander<'a> {
    index: &'a Index,
    includes: Includes,
    root: FormulaId,
    stack: Vec<FormulaId>,
    memo: HashMap<FormulaId, Vec<Dep>>,
}

impl Expander<'_> {
    fn expand(&mut self, id: FormulaId) -> Vec<Dep> {
        if id != self.root
            && let Some(found) = self.memo.get(&id)
        {
            return found.clone();
        }
        self.stack.push(id);
        let mut expanded = Vec::new();
        let dependent = self.index.formula_name(id);
        for edge in self.index.formula_deps(id) {
            if edge.name == dependent || !self.includes.keeps(edge.tags, id == self.root) {
                continue;
            }
            let Some(target) = target(self.index, edge.name, edge.id) else {
                // Not a core formula: kept, but not expanded further.
                expanded.push(Dep {
                    name: edge.name.to_owned(),
                    id: None,
                    tags: edge.tags,
                });
                continue;
            };
            if self.stack.contains(&target) {
                continue;
            }
            expanded.extend(self.expand(target));
            expanded.push(Dep {
                name: self.index.formula_name(target).to_owned(),
                id: Some(target),
                tags: edge.tags,
            });
        }
        self.stack.pop();
        let merged = merge_repeats(expanded);
        if id != self.root {
            self.memo.insert(id, merged.clone());
        }
        merged
    }
}

/// Recursive dependencies of `root` in brew's order: each dependency after
/// its own dependencies, first occurrence kept (`deps -n` prints this order).
pub fn recursive(index: &Index, root: FormulaId, includes: Includes) -> Vec<Dep> {
    Expander {
        index,
        includes,
        root,
        stack: Vec::new(),
        memo: HashMap::new(),
    }
    .expand(root)
}

/// Recursive expansion that shares its memo across many roots (for
/// `uses --recursive` over every formula). Test dependencies are never
/// included for non-root formulae, so the memo stays valid across roots.
pub struct Recursive<'a> {
    expander: Expander<'a>,
}

impl<'a> Recursive<'a> {
    pub fn new(index: &'a Index, includes: Includes) -> Recursive<'a> {
        Recursive {
            expander: Expander {
                index,
                includes,
                root: u32::MAX,
                stack: Vec::new(),
                memo: HashMap::new(),
            },
        }
    }

    pub fn of(&mut self, root: FormulaId) -> Vec<Dep> {
        self.expander.root = root;
        self.expander.expand(root)
    }
}

/// `depends_on formula:` and `depends_on cask:` of a cask record.
pub fn cask_depends_on(index: &Index, id: crate::index::CaskId) -> (Vec<String>, Vec<String>) {
    let Ok(bytes) = index.cask_json(id) else {
        return (Vec::new(), Vec::new());
    };
    if memchr::memmem::find(&bytes, b"\":formula\"").is_none()
        && memchr::memmem::find(&bytes, b"\":cask\"").is_none()
    {
        return (Vec::new(), Vec::new());
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return (Vec::new(), Vec::new());
    };
    let list = |key: &str| -> Vec<String> {
        match value.pointer(&format!("/depends_on_args/{key}")) {
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_owned)
                .collect(),
            Some(serde_json::Value::String(one)) => vec![one.clone()],
            _ => Vec::new(),
        }
    };
    (list(":formula"), list(":cask"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_tags_keep_build_only_when_all_are_build() {
        let merged = merge_tags(&[DepTags(DepTags::BUILD), DepTags(0)]);
        assert!(!merged.has(DepTags::BUILD));
        let merged = merge_tags(&[
            DepTags(DepTags::BUILD),
            DepTags(DepTags::BUILD | DepTags::TEST),
        ]);
        assert!(merged.has(DepTags::BUILD) && merged.has(DepTags::TEST));
    }

    #[test]
    fn includes_follow_brew_defaults() {
        let default = Includes::default();
        assert!(default.keeps(DepTags(0), true));
        assert!(!default.keeps(DepTags(DepTags::BUILD), true));
        let with_test = Includes {
            test: true,
            ..Includes::default()
        };
        assert!(with_test.keeps(DepTags(DepTags::TEST), true));
        assert!(!with_test.keeps(DepTags(DepTags::TEST), false));
    }
}
