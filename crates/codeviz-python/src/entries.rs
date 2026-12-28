//! The document's entry points, once names are known: each program's `main`, HTTP
//! routes under the prefixes they are mounted at, commands and task consumers.

use std::{collections::HashSet, rc::Rc};

use codeviz_ir::{Entry, Mode, UnitId};

use crate::{
    discover::Script,
    extract::{Extraction, UnitKind},
    resolve::{Resolved, id},
    routes::{HTTP_METHODS, Include, Route, join},
    types::{Obj, Receiver, Types},
    value::{Import, Val},
};

/// Routers included in one another more deeply than this are including themselves.
const DEEPEST: usize = 8;

/// A router: the module-level name it is bound to, or the module itself in Django.
type Mount = (usize, Option<String>);

pub(crate) fn entries(
    extraction: &Extraction,
    types: &Types<'_>,
    resolved: &[Vec<Resolved>],
    scripts: &[Script],
    dropped: &HashSet<usize>,
) -> Vec<Entry> {
    let found = Entries { extraction, types };
    let mut entries = Vec::new();
    found.programs(resolved, scripts, dropped, &mut entries);
    for route in &extraction.routes.http {
        found.route(route, &mut entries);
    }
    for named in &extraction.routes.named {
        entries.push(found.entry(named.unit, named.label.clone(), named.kind));
    }
    entries.sort_by(|a, b| (&a.unit, &a.label).cmp(&(&b.unit, &b.label)));
    entries.dedup_by(|a, b| a.unit == b.unit && a.label == b.label);
    entries
}

struct Entries<'a> {
    extraction: &'a Extraction,
    types: &'a Types<'a>,
}

impl Entries<'_> {
    fn entry(&self, unit: usize, label: String, kind: &str) -> Entry {
        Entry {
            unit: id(&self.extraction.units[unit].path),
            label,
            kind: kind.to_owned(),
            chain: self.wrappers(unit),
        }
    }

    /// What a function's decorators run around it, outermost first: for one of ours,
    /// the function it returns.
    fn wrappers(&self, unit: usize) -> Vec<UnitId> {
        let functions = |objs: Vec<Obj>| {
            objs.into_iter().filter_map(|obj| match obj {
                Obj::Function { unit, .. } => Some(unit),
                _ => None,
            })
        };
        self.extraction.units[unit]
            .decorators
            .iter()
            .flat_map(|decorator| functions(self.types.eval(decorator).objs))
            .flat_map(|decorator| {
                let returned: Vec<usize> =
                    functions(self.types.returned(decorator, None).objs).collect();
                // `@requires("admin")` returns the decorator, which returns the wrapper.
                let inner: Vec<usize> = returned
                    .iter()
                    .flat_map(|unit| functions(self.types.returned(*unit, None).objs))
                    .collect();
                if inner.is_empty() { returned } else { inner }
            })
            .filter(|wrapper| *wrapper != unit)
            .map(|wrapper| id(&self.extraction.units[wrapper].path))
            .collect()
    }

    // Programs.

    fn programs(
        &self,
        resolved: &[Vec<Resolved>],
        scripts: &[Script],
        dropped: &HashSet<usize>,
        entries: &mut Vec<Entry>,
    ) {
        let mut mains = HashSet::new();
        for script in scripts {
            let module = self.types.module(0, &script.module);
            let module = module.and_then(|path| self.extraction.by_path.get(&path));
            let Some(&module) = module else { continue };
            let objs = self.types.named(module, &script.function, 0).objs;
            for obj in objs {
                if let Obj::Function { unit, .. } = obj {
                    entries.push(self.entry(unit, format!("{} main", script.name), "main"));
                    mains.insert(unit);
                }
            }
        }
        for module in &self.extraction.modules {
            let (Some(script), Some(main)) = (module.script, &module.main) else {
                continue;
            };
            if dropped.contains(&script) {
                continue;
            }
            // `if __name__ == "__main__": main()` starts at `main`.
            let calls = &self.extraction.units[script].calls;
            let mut runs: Vec<usize> = main
                .clone()
                .filter(|at| calls.get(*at).is_some_and(|c| c.mode == Mode::Call))
                .filter_map(|at| resolved[script].get(at))
                .flat_map(|found| found.units.iter().copied())
                .filter(|unit| self.extraction.units[*unit].kind != UnitKind::Lambda)
                .collect();
            runs.sort_unstable();
            runs.dedup();
            let start = match runs.as_slice() {
                [only] => *only,
                _ => script,
            };
            if mains.insert(start) {
                let label = format!("{} main", module.path.join("."));
                entries.push(self.entry(start, label, "main"));
            }
        }
    }

    // Routes.

    fn route(&self, route: &Route, entries: &mut Vec<Entry>) {
        let mut handlers: Vec<(usize, Vec<String>)> = Vec::new();
        for obj in self.types.eval(&route.handler).objs {
            match obj {
                Obj::Function { unit, .. } => handlers.push((unit, route.methods.clone())),
                // A class-based view: a method for each HTTP method it answers.
                Obj::Class(Receiver { class, .. }) => {
                    for method in HTTP_METHODS {
                        for &unit in self.types.method(class, method) {
                            handlers.push((unit, vec![method.to_uppercase()]));
                        }
                    }
                }
                _ => {}
            }
        }
        if handlers.is_empty() {
            return;
        }
        let mount = route.router.as_ref().and_then(|r| self.mount(r, 0));
        let prefixes = mount.map_or_else(|| vec![String::new()], |m| self.prefixes(&m, 0));
        for (unit, methods) in handlers {
            for method in methods {
                for prefix in &prefixes {
                    let label = format!("{method} {}", join(prefix, &route.path));
                    entries.push(self.entry(unit, label, "http"));
                }
            }
        }
    }

    /// Every path a router's routes are under, going by what includes it.
    fn prefixes(&self, mount: &Mount, depth: usize) -> Vec<String> {
        let own = self
            .extraction
            .routes
            .routers
            .iter()
            .rfind(|r| r.module == mount.0 && Some(&r.name) == mount.1.as_ref())
            .map_or("", |r| r.prefix.as_str());
        if depth > DEEPEST {
            return vec![own.to_owned()];
        }
        let mut prefixes = Vec::new();
        for include in &self.extraction.routes.includes {
            if self.mount(&include.router, 0).as_ref() != Some(mount) {
                continue;
            }
            for outer in self.around(include, depth) {
                let mut prefix = glue(&outer, &include.prefix);
                if !include.replaces {
                    prefix = glue(&prefix, own);
                }
                if !prefixes.contains(&prefix) {
                    prefixes.push(prefix);
                }
            }
        }
        if prefixes.is_empty() {
            prefixes.push(own.to_owned());
        }
        prefixes
    }

    fn around(&self, include: &Include, depth: usize) -> Vec<String> {
        include
            .into
            .as_ref()
            .and_then(|into| self.mount(into, 0))
            .map_or_else(
                || vec![String::new()],
                |into| self.prefixes(&into, depth + 1),
            )
    }

    /// Follows a value to the module-level name it is bound to.
    fn mount(&self, val: &Rc<Val>, hops: usize) -> Option<Mount> {
        if hops > DEEPEST {
            return None;
        }
        match &**val {
            Val::Name { module, name } => self.bound(*module, name, hops),
            Val::Import(import) => self.imported(import, hops),
            Val::Attr(base, name) => match self.mount(base, hops + 1)? {
                (module, None) => self.bound(module, name, hops).or_else(|| {
                    // `api.users`: a module in the package, which binds no such name.
                    let mut path = self.extraction.modules[module].path.clone();
                    path.push(name.clone());
                    let inside = self.extraction.by_path.get(&path.join("."))?;
                    Some((*inside, None))
                }),
                _ => None,
            },
            _ => None,
        }
    }

    fn bound(&self, module: usize, name: &str, hops: usize) -> Option<Mount> {
        let vals = self.extraction.modules.get(module)?.names.get(name)?;
        let elsewhere = vals
            .iter()
            .filter(|v| matches!(***v, Val::Name { .. } | Val::Import(_) | Val::Attr(..)))
            .find_map(|v| self.mount(v, hops + 1));
        Some(elsewhere.unwrap_or_else(|| (module, Some(name.to_owned()))))
    }

    fn imported(&self, import: &Import, hops: usize) -> Option<Mount> {
        let path = self.types.imported_module(import)?;
        let module = self.extraction.by_path.get(&path).copied();
        let Some(name) = &import.name else {
            return Some((module?, None));
        };
        module
            .and_then(|module| self.bound(module, name, hops))
            .or_else(|| {
                let inside = self.extraction.by_path.get(&format!("{path}.{name}"))?;
                Some((*inside, None))
            })
    }
}

/// `/api` and `/users` → `/api/users`; nothing and nothing → nothing.
fn glue(prefix: &str, path: &str) -> String {
    if path.is_empty() {
        prefix.to_owned()
    } else {
        join(prefix, path)
    }
}
