//! Cross-file pass: finds what each call runs and assembles the IR document.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    rc::Rc,
};

use codeviz_ir::{CallKey, Certainty, Dispatch, Document, Invocation, Mode, Target, Unit, UnitId};

use crate::{
    entries,
    extract::{Extraction, RawCall, Site, UnitKind},
    flow::{self, Flow},
    raises::Raises,
    server::{Answer, Answers},
    types::{Obj, Passed, Types},
    value::Val,
};

pub(crate) const SCHEME: &str = "python";
/// How often what callers pass is worked out from what is known of their own callers.
const ROUNDS: usize = 3;

pub(crate) fn id(path: &[String]) -> UnitId {
    UnitId::from_parts(SCHEME, &path.join("."))
}

/// What a call was found to run.
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub(crate) units: Vec<usize>,
    pub(crate) certainty: Certainty,
    /// Whether it is a call at all: `x.total` is only when `total` is a property.
    pub(crate) kept: bool,
    /// Whether a type checker may know better: see [`unsettled`].
    open: bool,
}

/// A function a call may run, and whether what it is reached through is its first
/// argument.
type Callable = (usize, bool);

/// The calls a type checker may know more about than the syntax does, by unit: those it
/// leaves open, or guesses at, or has more than one candidate for. The rest it follows
/// from definition to use, and a type checker says the same.
pub(crate) fn unsettled(extraction: &Extraction) -> Vec<Vec<bool>> {
    let (_, resolved) = settle(extraction, None);
    resolved
        .iter()
        .map(|calls| calls.iter().map(|found| found.open).collect())
        .collect()
}

pub(crate) fn assemble(
    extraction: &Extraction,
    scripts: &[crate::discover::Script],
    answers: Option<&Answers>,
    document: &mut Document,
) {
    let semantic = answers.map(|answers| Semantic::new(answers, extraction));
    let (types, resolved) = settle(extraction, semantic.as_ref());
    let raises = Raises::new(extraction, &types, &resolved);
    let dropped = idle_scripts(extraction, &resolved);
    for (at, _) in extraction.units.iter().enumerate() {
        if !dropped.contains(&at) {
            document
                .units
                .push(unit(extraction, at, &resolved, &raises));
        }
    }
    document.entries = entries::entries(extraction, &types, &resolved, scripts, &dropped);
}

/// Resolves every call, going back over them as what callers pass becomes known.
fn settle<'a>(
    extraction: &'a Extraction,
    semantic: Option<&Semantic<'_>>,
) -> (Types<'a>, Vec<Vec<Resolved>>) {
    let mut types = Types::new(extraction);
    let mut resolved = resolve(extraction, &types, semantic);
    for _ in 1..ROUNDS {
        let passed = passed(extraction, &types, &resolved);
        let same = passed.len() == types.passed.len()
            && passed
                .iter()
                .all(|(unit, calls)| types.passed.get(unit).map(Vec::len) == Some(calls.len()));
        if same {
            break;
        }
        types.learn(passed);
        resolved = resolve(extraction, &types, semantic);
    }
    (types, resolved)
}

fn resolve(
    extraction: &Extraction,
    types: &Types<'_>,
    semantic: Option<&Semantic<'_>>,
) -> Vec<Vec<Resolved>> {
    let resolver = Resolver { types, semantic };
    extraction
        .units
        .iter()
        .map(|unit| unit.calls.iter().map(|call| resolver.call(call)).collect())
        .collect()
}

/// What the type checker said, tied to the extracted units.
struct Semantic<'a> {
    answers: &'a Answers,
    functions: HashMap<(&'a str, u32, u32), usize>,
    classes: HashMap<(&'a str, u32, u32), usize>,
}

/// What the type checker says a name is.
enum Said {
    Function(usize),
    Class(usize),
    /// Something the project does not define.
    Outside,
}

impl<'a> Semantic<'a> {
    fn new(answers: &'a Answers, extraction: &'a Extraction) -> Self {
        let place = |unit: usize, at: Option<(u32, u32)>| {
            let (line, column) = at?;
            let uri = &extraction.units[unit].location.as_ref()?.uri;
            Some((uri.as_str(), line, column))
        };
        Self {
            answers,
            functions: extraction
                .units
                .iter()
                .enumerate()
                .filter_map(|(at, unit)| Some((place(at, unit.name_at)?, at)))
                .collect(),
            classes: extraction
                .classes
                .iter()
                .enumerate()
                .filter_map(|(at, class)| Some((place(class.unit, class.name_at)?, at)))
                .collect(),
        }
    }

    /// `None` when it does not know, or names a variable, which says nothing about
    /// what is in it.
    fn said(&self, call: &RawCall) -> Option<Vec<Said>> {
        let (line, column) = call.name_at?;
        let position = (call.location.uri.clone(), line, column);
        match self.answers.get(&position)? {
            Answer::Outside => Some(vec![Said::Outside]),
            Answer::At(places) => places
                .iter()
                .map(|(uri, line, column)| {
                    let place = (uri.as_str(), *line, *column);
                    let function = self.functions.get(&place).copied().map(Said::Function);
                    function.or_else(|| self.classes.get(&place).copied().map(Said::Class))
                })
                .collect(),
        }
    }
}

struct Resolver<'a> {
    types: &'a Types<'a>,
    semantic: Option<&'a Semantic<'a>>,
}

impl Resolver<'_> {
    fn call(&self, call: &RawCall) -> Resolved {
        let syntax = callables(self.types, call);
        let said = self.semantic.and_then(|semantic| semantic.said(call));
        // It loses sight of a function behind `@lru_cache`, and of one that a subclass
        // of ours puts in place of a dependency's: what the syntax followed stands.
        let said = said.filter(|said| {
            let outside = said.iter().all(|s| matches!(s, Said::Outside));
            !outside || syntax.guessed || syntax.units.is_empty()
        });
        let (mut units, certainty, constructs) = match said {
            Some(said) => {
                let (units, constructs) = self.checked(call, &said, &syntax);
                (units, Certainty::Exact, constructs)
            }
            None => (
                syntax.units.iter().map(|(unit, _)| *unit).collect(),
                if syntax.guessed {
                    Certainty::Inferred
                } else {
                    Certainty::Exact
                },
                syntax.constructs,
            ),
        };
        // What a bare name means is written in the file. So is that `os.path.join` is
        // no function of ours, and that `Order()` runs nothing: only what an attribute
        // of some value is may take knowing the value's type.
        let open = match &*call.callee {
            Val::Attr(base, _) if units.is_empty() => !constructs && !self.types.is_outside(base),
            Val::Attr(..) => certainty != Certainty::Exact || units.len() > 1,
            _ => false,
        };
        // Candidates in source order keep documents deterministic.
        units.sort_unstable();
        units.dedup();
        let kept = match call.site {
            // Making an instance of a class of ours with no code of its own to run is
            // no call, as `Order { .. }` is none in Rust.
            Site::Call => !(units.is_empty() && constructs),
            _ => !units.is_empty(),
        };
        Resolved {
            units,
            certainty,
            kept,
            open,
        }
    }

    /// What the type checker's answer means a call runs, and whether it makes an
    /// instance.
    fn checked(&self, call: &RawCall, said: &[Said], syntax: &Callables) -> (Vec<usize>, bool) {
        let mut units = Vec::new();
        let mut constructs = false;
        for said in said {
            match *said {
                Said::Outside => {}
                Said::Class(class) => {
                    constructs = true;
                    if call.site != Site::Reference {
                        units.extend(self.types.constructor(class));
                    }
                }
                Said::Function(unit) => {
                    // For a property with a setter it may name either.
                    let unit = accessed(self.types, unit, call.site);
                    let raw = self.types.unit(unit);
                    let wanted = match call.site {
                        Site::Load => raw.traits.property,
                        Site::Store => raw.name.ends_with(SETTER),
                        Site::Reference => !raw.traits.property,
                        Site::Call | Site::Implied => true,
                    };
                    if !wanted {
                        continue;
                    }
                    // The syntax may know more: that it is a `Circle`, not any `Shape`.
                    if syntax.units.iter().any(|(known, _)| *known == unit) {
                        units.extend(syntax.units.iter().map(|(unit, _)| *unit));
                    } else {
                        units.extend(self.types.overridden(unit));
                    }
                }
            }
        }
        (units, constructs)
    }
}

/// What a property's setter is called: `total.setter`.
const SETTER: &str = ".setter";

/// Which of a property's functions runs at `site`, given any of them.
fn accessed(types: &Types<'_>, unit: usize, site: Site) -> usize {
    let raw = types.unit(unit);
    let Some(class) = raw.class else { return unit };
    let property = raw.name.split('.').next().unwrap_or_default();
    let wanted = match site {
        Site::Store => format!("{property}{SETTER}"),
        _ => property.to_owned(),
    };
    types
        .method(class, &wanted)
        .first()
        .copied()
        .unwrap_or(unit)
}

/// What the syntax says a call may run.
#[derive(Default)]
struct Callables {
    units: Vec<Callable>,
    guessed: bool,
    /// Whether what is called is a class of the project's.
    constructs: bool,
}

fn callables(types: &Types<'_>, call: &RawCall) -> Callables {
    let mut found = Callables::default();
    if matches!(call.site, Site::Load | Site::Store) {
        // Reading a property gives what it returns: what runs is on the class.
        if let Val::Attr(base, name) = &*call.callee {
            let store = call.site == Site::Store;
            let name = if store {
                format!("{name}{SETTER}")
            } else {
                name.clone()
            };
            let base = types.eval(base);
            found.guessed = base.guessed;
            for obj in &base.objs {
                if let Obj::Instance(of) = obj {
                    let units = types.dispatch(*of, &name).into_iter();
                    let properties =
                        units.filter(|unit| store || types.unit(*unit).traits.property);
                    found.units.extend(properties.map(|unit| (unit, true)));
                }
            }
        }
        return found;
    }
    let callee = types.eval(&call.callee);
    found.guessed = callee.guessed;
    for obj in &callee.objs {
        match obj {
            Obj::Function { unit, receiver } => found.units.push((*unit, receiver.is_some())),
            // A class passed along is a value, though `map(Order, rows)` makes some.
            Obj::Class(_) | Obj::Instance(_) if call.site == Site::Reference => {}
            Obj::Class(of) => {
                found.constructs = true;
                let units = types.constructor(of.class).into_iter();
                found.units.extend(units.map(|unit| (unit, true)));
            }
            Obj::Instance(of) => {
                let units = types.dispatch(*of, "__call__").into_iter();
                found.units.extend(units.map(|unit| (unit, true)));
            }
            _ => {}
        }
    }
    found
}

/// What each function is seen to be passed, for its parameters with no annotation.
fn passed(
    extraction: &Extraction,
    types: &Types<'_>,
    resolved: &[Vec<Resolved>],
) -> HashMap<usize, Vec<Passed>> {
    let unknown = Rc::new(Val::Unknown);
    let mut passed: HashMap<usize, Vec<Passed>> = HashMap::new();
    for (unit, resolved) in extraction.units.iter().zip(resolved) {
        for (call, resolved) in unit.calls.iter().zip(resolved) {
            if !matches!(call.site, Site::Call | Site::Implied) || call.arguments.is_empty() {
                continue;
            }
            let syntax = callables(types, call);
            for &to in &resolved.units {
                let raw = types.unit(to);
                let bound = syntax
                    .units
                    .iter()
                    .find(|(unit, _)| *unit == to)
                    .map_or(raw.class.is_some() && !raw.traits.is_static, |(_, b)| *b);
                let own = bound.then(|| (None, Rc::clone(&unknown)));
                let arguments = own.into_iter().chain(call.arguments.iter().cloned());
                passed.entry(to).or_default().push(arguments.collect());
            }
        }
    }
    // A decorator is passed what it decorates.
    for (at, unit) in extraction.units.iter().enumerate() {
        for decorator in &unit.decorators {
            for obj in types.eval(decorator).objs {
                if let Obj::Function { unit, .. } = obj {
                    let decorated = vec![(None, Rc::new(Val::Function(at)))];
                    passed.entry(unit).or_default().push(decorated);
                }
            }
        }
    }
    passed
}

/// The units of modules that run nothing of the project's when imported: what is left
/// is `app = FastAPI()`, which says nothing about how the project works.
fn idle_scripts(extraction: &Extraction, resolved: &[Vec<Resolved>]) -> HashSet<usize> {
    let mut called = HashSet::new();
    for (at, resolved) in resolved.iter().enumerate() {
        let own: HashSet<usize> = resolved.iter().flat_map(|r| r.units.clone()).collect();
        let is_script = extraction.units[at].kind == UnitKind::Script;
        // Its own lambda is no more than an expression of it.
        called.extend(
            own.into_iter()
                .filter(|unit| !(is_script && extraction.units[*unit].kind == UnitKind::Lambda)),
        );
    }
    let reaches = |unit: usize| {
        resolved[unit].iter().flat_map(|r| &r.units).any(|to| {
            extraction.units[*to].kind != UnitKind::Lambda || extraction.units[*to].parent.is_none()
        })
    };
    let mut dropped = HashSet::new();
    for module in &extraction.modules {
        let Some(script) = module.script else {
            continue;
        };
        let mut inside = vec![script];
        for (at, unit) in extraction.units.iter().enumerate().skip(script + 1) {
            if unit.kind == UnitKind::Lambda && unit.parent.is_some_and(|p| inside.contains(&p)) {
                inside.push(at);
            }
        }
        let busy = module.main.is_some()
            || inside.iter().any(|unit| reaches(*unit))
            || inside.iter().skip(1).any(|unit| called.contains(unit));
        if !busy {
            dropped.extend(inside);
        }
    }
    dropped
}

fn unit(
    extraction: &Extraction,
    at: usize,
    resolved: &[Vec<Resolved>],
    raises: &Raises<'_>,
) -> Unit {
    let raw = &extraction.units[at];
    let resolved = &resolved[at];
    let mut unit = Unit::new(id(&raw.path), &raw.name, raw.kind.label(), raw.kind.role());
    unit.parent = raw.parent.map(|p| id(&extraction.units[p].path));
    unit.location.clone_from(&raw.location);
    unit.content_hash.clone_from(&raw.content_hash);
    unit.doc.clone_from(&raw.doc);
    unit.attributes.clone_from(&raw.attributes);
    let Some(body) = &raw.body else {
        return unit;
    };

    let caught: Vec<bool> = raw
        .raises
        .iter()
        .map(|(raised, guard)| raises.caught(raised, guard.as_deref()))
        .collect();
    // Which calls are left once what cannot be reached is gone, and then their keys,
    // which count the calls written the same way before them.
    let mut keys: Vec<Option<CallKey>> = resolved
        .iter()
        .enumerate()
        .map(|(at, r)| r.kept.then(|| CallKey::for_text("", at)))
        .collect();
    let first = Flow {
        keys: &keys,
        caught: &caught,
    }
    .steps(body);
    let mut reached = HashSet::new();
    flow::called(&first, &mut reached);
    let mut written: HashMap<&str, usize> = HashMap::new();
    let renamed: Vec<Option<CallKey>> = keys
        .iter()
        .zip(&raw.calls)
        .map(|(key, call)| {
            key.as_ref().filter(|key| reached.contains(key))?;
            let count = written.entry(call.text.as_str()).or_default();
            let key = CallKey::for_text(&call.text, *count);
            *count += 1;
            Some(key)
        })
        .collect();
    keys = renamed;
    unit.body = Some(
        Flow {
            keys: &keys,
            caught: &caught,
        }
        .steps(body),
    );

    let target = |to: usize| id(&extraction.units[to].path);
    for ((call, key), found) in raw.calls.iter().zip(&keys).zip(resolved) {
        let Some(key) = key else { continue };
        let via = call
            .via
            .and_then(|via| match resolved.get(via)?.units.as_slice() {
                [only] => Some(target(*only)),
                _ => None,
            });
        unit.calls.push(Invocation {
            key: key.clone(),
            text: call.text.clone(),
            targets: found
                .units
                .iter()
                .map(|to| Target {
                    unit: target(*to),
                    certainty: found.certainty,
                })
                .collect(),
            dispatch: Dispatch::One,
            mode: call.mode,
            via,
            propagates: call.mode == Mode::Call
                && raises.passes_on(&found.units, call.guard.as_deref()),
            location: Some(call.location.clone()),
        });
    }
    unit
}

/// Definitions repeated under conditions share a path, and so does a class with the
/// module beside it. Modules keep theirs; what else has one already taken gets a
/// `{variant#n}` suffix, in source order, and so does everything in it.
pub(crate) fn disambiguate(extraction: &mut Extraction) {
    let is_module = |kind: UnitKind| matches!(kind, UnitKind::Package | UnitKind::Module);
    let units = &mut extraction.units;
    let mut seen: HashMap<Vec<String>, usize> = units
        .iter()
        .filter(|u| is_module(u.kind))
        .map(|u| (u.path.clone(), 1))
        .collect();
    for at in 0..units.len() {
        if is_module(units[at].kind) {
            continue;
        }
        let around = units[at].parent.map(|p| units[p].path.clone());
        let unit = &mut units[at];
        if let (Some(mut path), Some(last)) = (around, unit.path.last()) {
            path.push(last.clone());
            unit.path = path;
        }
        let count = seen.entry(unit.path.clone()).or_default();
        if *count > 0
            && let Some(last) = unit.path.last_mut()
        {
            let _ = write!(last, "{{variant#{count}}}");
        }
        *count += 1;
    }
}
