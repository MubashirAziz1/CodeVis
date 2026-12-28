//! Works out what the values extraction wrote down are: which module, function or class
//! a name means, what an attribute of it is, what calling it gives.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
};

use crate::{
    extract::{Extraction, RawUnit, UnitKind},
    value::{Ann, Import, Val},
};

/// Bound on how far a value is followed: past it nothing is known.
const DEEPEST: usize = 120;
/// Bound on the work one value takes: past it, a value cut short by one it is part of
/// is remembered as it is, so that knots of them cannot take forever.
const MOST_WORK: usize = 4000;
/// Most classes an unannotated parameter is taken to be one of, going by its callers.
const MOST_PASSED: usize = 4;

/// Something in the analyzed source that a value may be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Obj {
    /// A module or package, by its dotted path.
    Module(String),
    /// `receiver` is the instance or class a method is reached through.
    Function {
        unit: usize,
        receiver: Option<Receiver>,
    },
    Class(Receiver),
    Instance(Receiver),
    /// `super()` in a method of the class.
    Super(usize),
    /// Something holding these: iterating over, subscripting or entering it gives one.
    Holds(Vec<Obj>),
    Tuple(Vec<Vec<Obj>>),
}

/// A class, `exact` when it cannot be a subclass of it: what `Circle()` makes is a
/// `Circle`, what is annotated `Shape` may be anything that is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Receiver {
    pub(crate) class: usize,
    pub(crate) exact: bool,
}

/// What a value may be, and whether that is only what callers were seen to pass.
#[derive(Debug, Clone, Default)]
pub(crate) struct Found {
    pub(crate) objs: Vec<Obj>,
    pub(crate) guessed: bool,
}

impl Found {
    fn add(&mut self, other: Self) {
        for obj in other.objs {
            if !self.objs.contains(&obj) {
                self.objs.push(obj);
            }
        }
        self.guessed |= other.guessed;
    }
}

/// The arguments of a call, less those for `self`.
pub(crate) type Passed = Vec<(Option<String>, Rc<Val>)>;

pub(crate) struct Types<'a> {
    pub(crate) source: &'a Extraction,
    /// Every package a module is in, `__init__.py` or not.
    packages: HashSet<String>,
    /// Each class, then what it inherits from, nearest first.
    lineage: Vec<Vec<usize>>,
    /// Each class's subclasses, theirs included; for a protocol, what satisfies it.
    subclasses: Vec<Vec<usize>>,
    /// What each function was seen to be passed.
    pub(crate) passed: HashMap<usize, Vec<Passed>>,
    known: RefCell<HashMap<*const Val, Found>>,
    /// The values being worked out, and how deep each is.
    pending: RefCell<HashMap<*const Val, usize>>,
    depth: Cell<usize>,
    /// The outermost pending value the one being worked out ran into.
    cut: Cell<usize>,
    work: Cell<usize>,
}

impl<'a> Types<'a> {
    pub(crate) fn new(source: &'a Extraction) -> Self {
        let mut packages = HashSet::new();
        for path in source.by_path.keys() {
            let mut path = path.as_str();
            while let Some((around, _)) = path.rsplit_once('.') {
                packages.insert(around.to_owned());
                path = around;
            }
        }
        let mut types = Self {
            source,
            packages,
            lineage: (0..source.classes.len()).map(|c| vec![c]).collect(),
            subclasses: vec![Vec::new(); source.classes.len()],
            passed: HashMap::new(),
            known: RefCell::default(),
            pending: RefCell::default(),
            depth: Cell::new(0),
            cut: Cell::new(usize::MAX),
            work: Cell::new(0),
        };
        types.inherit();
        types
    }

    /// Forgets what was worked out, to work it out again knowing what is passed.
    pub(crate) fn learn(&mut self, passed: HashMap<usize, Vec<Passed>>) {
        self.passed = passed;
        self.known.borrow_mut().clear();
    }

    fn inherit(&mut self) {
        let bases: Vec<Vec<usize>> = self
            .source
            .classes
            .iter()
            .map(|class| {
                class
                    .bases
                    .iter()
                    .flat_map(|base| self.eval(&base.val).objs)
                    .filter_map(|obj| match obj {
                        Obj::Class(of) => Some(of.class),
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        for class in 0..bases.len() {
            // Depth first, a shared base after everything that inherits from it.
            let mut order = Vec::new();
            let mut stack = vec![class];
            let mut steps = 0;
            while let Some(at) = stack.pop() {
                steps += 1;
                if steps > 1000 {
                    break;
                }
                order.push(at);
                stack.extend(bases[at].iter().rev().filter(|b| **b != class));
            }
            let mut lineage: Vec<usize> = Vec::new();
            for at in order.into_iter().rev() {
                if !lineage.contains(&at) {
                    lineage.push(at);
                }
            }
            lineage.reverse();
            for &above in lineage.iter().skip(1) {
                self.subclasses[above].push(class);
            }
            self.lineage[class] = lineage;
        }
        self.satisfy_protocols();
        self.known.borrow_mut().clear();
    }

    /// A class with every method of a protocol is one, whether or not it says so.
    fn satisfy_protocols(&mut self) {
        let is_protocol = |class: usize| self.kind(class) == UnitKind::Protocol;
        let mut satisfied: Vec<(usize, usize)> = Vec::new();
        for protocol in (0..self.source.classes.len()).filter(|c| is_protocol(*c)) {
            let wanted: HashSet<&String> = self.lineage[protocol]
                .iter()
                .filter(|c| is_protocol(**c))
                .flat_map(|c| self.source.classes[*c].methods.keys())
                .collect();
            if wanted.is_empty() {
                continue;
            }
            for class in (0..self.source.classes.len()).filter(|c| !is_protocol(*c)) {
                let has = |name: &str| !self.method(class, name).is_empty();
                if !self.subclasses[protocol].contains(&class) && wanted.iter().all(|n| has(n)) {
                    satisfied.push((protocol, class));
                }
            }
        }
        for (protocol, class) in satisfied {
            self.subclasses[protocol].push(class);
        }
    }

    pub(crate) fn unit(&self, unit: usize) -> &'a RawUnit {
        &self.source.units[unit]
    }

    fn kind(&self, class: usize) -> UnitKind {
        self.unit(self.source.classes[class].unit).kind
    }

    /// A class and what it inherits from, nearest first.
    pub(crate) fn lineage(&self, class: usize) -> &[usize] {
        self.lineage.get(class).map_or(&[], Vec::as_slice)
    }

    // Methods.

    /// The method a class has by `name`: its own, or the nearest inherited.
    pub(crate) fn method(&self, class: usize, name: &str) -> &'a [usize] {
        self.lineage(class)
            .iter()
            .find_map(|c| self.source.classes[*c].methods.get(name))
            .map_or(&[], Vec::as_slice)
    }

    /// What calling method `name` on a value may run: the class's own and, unless it is
    /// that class exactly, whatever its subclasses define instead. One that only stands
    /// for theirs is left out.
    pub(crate) fn dispatch(&self, of: Receiver, name: &str) -> Vec<usize> {
        let mut units = self.method(of.class, name).to_vec();
        if of.exact {
            return units;
        }
        for &sub in &self.subclasses[of.class] {
            let own = self.source.classes[sub].methods.get(name);
            // What satisfies a protocol may do so with a method it inherits.
            let own = own.map_or_else(
                || {
                    if self.kind(of.class) == UnitKind::Protocol {
                        self.method(sub, name)
                    } else {
                        &[]
                    }
                },
                Vec::as_slice,
            );
            units.extend_from_slice(own);
        }
        units.sort_unstable();
        units.dedup();
        let runs = |unit: &usize| !self.unit(*unit).traits.placeholder;
        if units.iter().any(runs) {
            units.retain(runs);
        }
        units
    }

    /// What calling the method `unit` may run, for one found by where it is defined.
    pub(crate) fn overridden(&self, unit: usize) -> Vec<usize> {
        let raw = self.unit(unit);
        match raw.class {
            Some(class) if !raw.name.starts_with("__") => {
                let of = Receiver {
                    class,
                    exact: false,
                };
                let mut units = self.dispatch(of, &raw.name);
                if !units.contains(&unit) && !raw.traits.placeholder {
                    units.push(unit);
                }
                units
            }
            _ => vec![unit],
        }
    }

    /// What making an instance runs: `__init__`, or what a dataclass runs instead.
    pub(crate) fn constructor(&self, class: usize) -> Vec<usize> {
        ["__init__", "__new__", "__post_init__"]
            .iter()
            .map(|name| self.method(class, name))
            .find(|units| !units.is_empty())
            .map(<[usize]>::to_vec)
            .unwrap_or_default()
    }

    // Modules.

    fn exists(&self, path: &str) -> bool {
        self.source.by_path.contains_key(path) || self.packages.contains(path)
    }

    /// The module `path` names when imported in `from`: from where imports start, or
    /// from a directory around the file that is no package, as for a script's neighbours.
    pub(crate) fn module(&self, from: usize, path: &[String]) -> Option<String> {
        let dotted = path.join(".");
        if self.exists(&dotted) {
            return Some(dotted);
        }
        let importer = &self.source.modules.get(from)?.path;
        (1..importer.len()).rev().find_map(|kept| {
            let around = importer.get(..kept)?.join(".");
            let is_package = self
                .source
                .by_path
                .get(&around)
                .is_some_and(|m| self.source.modules[*m].package);
            let candidate = format!("{around}.{dotted}");
            (!is_package && self.exists(&candidate)).then_some(candidate)
        })
    }

    pub(crate) fn imported_module(&self, import: &Import) -> Option<String> {
        if import.level == 0 {
            return self.module(import.module, &import.path);
        }
        let from = self.source.modules.get(import.module)?;
        let up = import.level - usize::from(from.package);
        let around = from.path.get(..from.path.len().checked_sub(up)?)?;
        let path: Vec<&str> = around
            .iter()
            .chain(&import.path)
            .map(String::as_str)
            .collect();
        let path = path.join(".");
        self.exists(&path).then_some(path)
    }

    fn import(&self, import: &Import) -> Found {
        let Some(module) = self.imported_module(import) else {
            return Found::default();
        };
        match &import.name {
            None => one(Obj::Module(module)),
            Some(name) => self.member(&module, name),
        }
    }

    /// Whether a value is a module the project does not have, or something in one.
    pub(crate) fn is_outside(&self, val: &Rc<Val>) -> bool {
        match &**val {
            Val::Import(import) => {
                self.imported_module(import).is_none() && self.import(import).objs.is_empty()
            }
            Val::Attr(base, _) => self.is_outside(base),
            Val::Name { module, name } => {
                let bound = self.source.modules.get(*module);
                let bound = bound.and_then(|module| module.names.get(name));
                bound.is_some_and(|vals| {
                    let is_import = |val: &Rc<Val>| matches!(**val, Val::Import(_));
                    vals.iter()
                        .all(|val| is_import(val) && self.is_outside(val))
                })
            }
            _ => false,
        }
    }

    /// `name` in the module at `path`: what it binds, else the module inside it.
    fn member(&self, path: &str, name: &str) -> Found {
        if let Some(&module) = self.source.by_path.get(path) {
            let found = self.named(module, name, 0);
            if !found.objs.is_empty() {
                return found;
            }
        }
        let inside = format!("{path}.{name}");
        if self.exists(&inside) {
            one(Obj::Module(inside))
        } else {
            Found::default()
        }
    }

    /// What `name` is bound to in a module, by itself or by `from x import *`.
    pub(crate) fn named(&self, module: usize, name: &str, hops: usize) -> Found {
        let mut found = Found::default();
        let Some(source) = self.source.modules.get(module).filter(|_| hops < 16) else {
            return found;
        };
        if let Some(vals) = source.names.get(name) {
            for val in vals {
                found.add(self.eval(val));
            }
            return found;
        }
        for star in &source.stars {
            let from = self
                .imported_module(star)
                .and_then(|path| self.source.by_path.get(&path).copied());
            if let Some(from) = from.filter(|from| *from != module) {
                found = self.named(from, name, hops + 1);
                if !found.objs.is_empty() {
                    break;
                }
            }
        }
        found
    }

    // Values.

    pub(crate) fn eval(&self, val: &Rc<Val>) -> Found {
        let key = Rc::as_ptr(val);
        if let Some(known) = self.known.borrow().get(&key) {
            return known.clone();
        }
        let depth = self.depth.get();
        if depth == 0 {
            self.cut.set(usize::MAX);
            self.work.set(0);
        }
        self.work.set(self.work.get() + 1);
        if depth > DEEPEST {
            self.cut.set(0);
            return Found::default();
        }
        // A value worked out from itself (`node = node.next`) adds nothing to itself.
        if let Some(&at) = self.pending.borrow().get(&key) {
            self.cut.set(self.cut.get().min(at));
            return Found::default();
        }
        self.pending.borrow_mut().insert(key, depth);
        self.depth.set(depth + 1);
        let outer = self.cut.replace(usize::MAX);
        let found = self.work_out(val);
        self.depth.set(depth);
        self.pending.borrow_mut().remove(&key);
        // What ran into a value around it may be more once that one is known.
        let cut = self.cut.get();
        let whole = cut >= depth;
        if whole || self.work.get() > MOST_WORK {
            self.known.borrow_mut().insert(key, found.clone());
        }
        self.cut.set(if whole { outer } else { outer.min(cut) });
        found
    }

    fn work_out(&self, val: &Rc<Val>) -> Found {
        match &**val {
            Val::Unknown => Found::default(),
            Val::Name { module, name } => self.named(*module, name, 0),
            Val::Import(import) => self.import(import),
            Val::Function(unit) => one(Obj::Function {
                unit: *unit,
                receiver: None,
            }),
            Val::Class(class) => one(Obj::Class(Receiver {
                class: *class,
                exact: true,
            })),
            Val::This { class, instance } => {
                let of = Receiver {
                    class: *class,
                    exact: false,
                };
                one(if *instance {
                    Obj::Instance(of)
                } else {
                    Obj::Class(of)
                })
            }
            Val::Super(class) => one(Obj::Super(*class)),
            Val::Param {
                unit,
                index,
                name,
                default,
            } => self.parameter(*unit, *index, name, default.as_ref()),
            Val::Typed(ann) => self.annotated(ann),
            // What it stands for as a type, not a value of it.
            Val::Bounded(ann) => each(&self.annotated(ann), |obj| match obj {
                Obj::Instance(of) => one(Obj::Class(*of)),
                other => one(other.clone()),
            }),
            Val::Attr(base, name) => {
                let base = self.eval(base);
                each(&base, |obj| self.attribute(obj, name))
            }
            Val::Call(callee) => self.called(callee),
            Val::Elem(of) => {
                let of = self.eval(of);
                each(&of, |obj| self.element(obj))
            }
            Val::Nth(of, at) => {
                let of = self.eval(of);
                each(&of, |obj| match obj {
                    Obj::Tuple(each) => many(each.get(*at).cloned().unwrap_or_default()),
                    other => self.element(other),
                })
            }
            Val::Enter(of) => {
                let of = self.eval(of);
                each(&of, |obj| self.entered(obj))
            }
            Val::Holds(vals) => {
                let found = self.any(vals);
                Found {
                    objs: vec![Obj::Holds(found.objs)],
                    guessed: found.guessed,
                }
            }
            Val::Tuple(vals) => {
                let each: Vec<Found> = vals.iter().map(|v| self.eval(v)).collect();
                Found {
                    guessed: each.iter().any(|f| f.guessed),
                    objs: vec![Obj::Tuple(each.into_iter().map(|f| f.objs).collect())],
                }
            }
            Val::Any(vals) => self.any(vals),
        }
    }

    fn any(&self, vals: &[Rc<Val>]) -> Found {
        let mut found = Found::default();
        for val in vals {
            found.add(self.eval(val));
        }
        found
    }

    /// An unannotated parameter: its default, or what callers in the project pass.
    fn parameter(&self, unit: usize, index: usize, name: &str, default: Option<&Rc<Val>>) -> Found {
        let mut found = default.map(|d| self.eval(d)).unwrap_or_default();
        for passed in self.passed.get(&unit).into_iter().flatten() {
            let by_name = passed.iter().find(|(key, _)| key.as_deref() == Some(name));
            let by_place = passed.get(index).filter(|(key, _)| key.is_none());
            if let Some((_, val)) = by_name.or(by_place) {
                found.add(self.eval(val));
            }
        }
        if found.objs.len() > MOST_PASSED {
            return Found::default();
        }
        found.guessed = !found.objs.is_empty();
        found
    }

    /// The value of something annotated so.
    fn annotated(&self, ann: &Ann) -> Found {
        match ann {
            Ann::Nothing => Found::default(),
            Ann::Is(val) => instance_of(&self.eval(val)),
            Ann::Any(each) => {
                let mut found = Found::default();
                for ann in each {
                    found.add(self.annotated(ann));
                }
                found
            }
            Ann::Generic { name, base, args } => self.generic(name, base, args),
        }
    }

    fn generic(&self, name: &str, base: &Rc<Val>, args: &[Rc<Ann>]) -> Found {
        let ours = instance_of(&self.eval(base));
        if !ours.objs.is_empty() {
            return ours;
        }
        let argument = |at: usize| args.get(at).map(|a| self.annotated(a)).unwrap_or_default();
        let holding = |found: Found| Found {
            objs: vec![Obj::Holds(found.objs)],
            guessed: found.guessed,
        };
        match name {
            "Optional" | "Annotated" | "Final" | "ClassVar" | "Required" | "NotRequired"
            | "ReadOnly" | "Awaitable" | "InitVar" | "Mapped" => argument(0),
            "Coroutine" => argument(2),
            "Union" => {
                let mut found = Found::default();
                for at in 0..args.len() {
                    found.add(argument(at));
                }
                found
            }
            "type" | "Type" => each(&argument(0), |obj| match obj {
                Obj::Instance(of) => one(Obj::Class(*of)),
                _ => Found::default(),
            }),
            "dict" | "Dict" | "Mapping" | "MutableMapping" | "defaultdict" | "DefaultDict"
            | "OrderedDict" => holding(argument(1)),
            "tuple" | "Tuple" if !matches!(args.get(1).map(|a| &**a), Some(Ann::Nothing)) => one(
                Obj::Tuple((0..args.len()).map(|at| argument(at).objs).collect()),
            ),
            "tuple"
            | "Tuple"
            | "list"
            | "List"
            | "set"
            | "Set"
            | "frozenset"
            | "FrozenSet"
            | "deque"
            | "Deque"
            | "Sequence"
            | "MutableSequence"
            | "Collection"
            | "Iterable"
            | "Iterator"
            | "Generator"
            | "AsyncIterable"
            | "AsyncIterator"
            | "AsyncGenerator"
            | "AbstractSet"
            | "MutableSet"
            | "Reversible"
            | "ContextManager"
            | "AsyncContextManager"
            | "AbstractContextManager"
            | "AbstractAsyncContextManager" => holding(argument(0)),
            _ => Found::default(),
        }
    }

    fn attribute(&self, obj: &Obj, name: &str) -> Found {
        match obj {
            Obj::Module(path) => self.member(path, name),
            Obj::Instance(of) => {
                let units = self.dispatch(*of, name);
                if units.is_empty() {
                    return self.field(of.class, name, true);
                }
                let mut found = Found::default();
                for unit in units {
                    found.add(if self.unit(unit).traits.property {
                        self.returned(unit, Some(*of))
                    } else {
                        one(self.bound(unit, *of))
                    });
                }
                found
            }
            Obj::Class(of) => {
                let units = self.dispatch(*of, name);
                if units.is_empty() {
                    return self.field(of.class, name, false);
                }
                many(
                    units
                        .into_iter()
                        .map(|unit| {
                            if self.unit(unit).traits.class_method {
                                self.bound(unit, *of)
                            } else {
                                Obj::Function {
                                    unit,
                                    receiver: None,
                                }
                            }
                        })
                        .collect(),
                )
            }
            Obj::Super(class) => {
                let mut above = self.lineage(*class).iter().skip(1);
                let units = above.find_map(|c| self.source.classes[*c].methods.get(name));
                let of = Receiver {
                    class: *class,
                    exact: false,
                };
                many(
                    units
                        .into_iter()
                        .flatten()
                        .map(|unit| self.bound(*unit, of))
                        .collect(),
                )
            }
            _ => Found::default(),
        }
    }

    fn bound(&self, unit: usize, of: Receiver) -> Obj {
        Obj::Function {
            unit,
            receiver: (!self.unit(unit).traits.is_static).then_some(of),
        }
    }

    /// A field: what it is annotated with, else whatever is assigned to it.
    fn field(&self, class: usize, name: &str, instance: bool) -> Found {
        for &at in self.lineage(class) {
            let class = &self.source.classes[at];
            if let Some(declared) = class.declared.get(name) {
                return self.eval(declared);
            }
            if let Some(assigned) = class.assigned.get(name) {
                let found = self.any(assigned);
                let is_enum = class
                    .bases
                    .iter()
                    .any(|b| b.name.ends_with("Enum") || b.name.ends_with("Flag"));
                if is_enum && !instance && found.objs.is_empty() {
                    // `Color.RED` is a `Color`.
                    return one(Obj::Instance(Receiver {
                        class: at,
                        exact: true,
                    }));
                }
                return found;
            }
        }
        Found::default()
    }

    fn called(&self, callee: &Rc<Val>) -> Found {
        // A list's or dict's own methods give back what it holds.
        if let Val::Attr(base, name) = &**callee {
            let base = self.eval(base);
            let held = each(&base, |obj| match obj {
                Obj::Holds(held) => match name.as_str() {
                    "copy" | "values" | "union" | "__iter__" => one(obj.clone()),
                    "get" | "pop" | "popleft" | "setdefault" | "__next__" => many(held.clone()),
                    "items" => one(Obj::Holds(vec![Obj::Tuple(vec![Vec::new(), held.clone()])])),
                    _ => Found::default(),
                },
                _ => Found::default(),
            });
            if !held.objs.is_empty() {
                return held;
            }
        }
        let callee = self.eval(callee);
        each(&callee, |obj| match obj {
            Obj::Function { unit, receiver } => self.returned(*unit, *receiver),
            Obj::Class(of) => one(Obj::Instance(*of)),
            Obj::Instance(of) => self.method_returns(*of, "__call__"),
            _ => Found::default(),
        })
    }

    fn method_returns(&self, of: Receiver, name: &str) -> Found {
        let mut found = Found::default();
        for unit in self.dispatch(of, name) {
            found.add(self.returned(unit, Some(of)));
        }
        found
    }

    /// What calling a function gives: what it declares, else what its `return`s do.
    pub(crate) fn returned(&self, unit: usize, receiver: Option<Receiver>) -> Found {
        let raw = self.unit(unit);
        let gives = raw
            .returns
            .as_ref()
            .map_or(raw.returned.as_slice(), std::slice::from_ref);
        let mut found = Found::default();
        for val in gives {
            // `return self`, or `-> Self`: whatever it was called on.
            if let (Some(of), true) = (receiver, is_self(val)) {
                found.add(one(Obj::Instance(of)));
            } else {
                found.add(self.eval(val));
            }
        }
        if raw.traits.generator && raw.returns.is_none() {
            found.objs = vec![Obj::Holds(found.objs)];
        }
        found
    }

    fn element(&self, obj: &Obj) -> Found {
        match obj {
            Obj::Holds(held) => many(held.clone()),
            Obj::Tuple(each) => many(each.iter().flatten().cloned().collect()),
            // `Repository[User]` is still `Repository`.
            Obj::Class(_) => one(obj.clone()),
            Obj::Instance(of) => {
                let mut found = self.method_returns(*of, "__getitem__");
                for name in ["__iter__", "__aiter__"] {
                    let iterator = self.method_returns(*of, name);
                    found.add(each(&iterator, |obj| match obj {
                        Obj::Holds(held) => many(held.clone()),
                        Obj::Instance(of) => {
                            let mut next = self.method_returns(*of, "__next__");
                            next.add(self.method_returns(*of, "__anext__"));
                            next
                        }
                        _ => Found::default(),
                    }));
                }
                found
            }
            _ => Found::default(),
        }
    }

    fn entered(&self, obj: &Obj) -> Found {
        match obj {
            Obj::Holds(held) => many(held.clone()),
            Obj::Instance(of) => {
                let runs = |name: &str| !self.dispatch(*of, name).is_empty();
                if runs("__enter__") {
                    self.method_returns(*of, "__enter__")
                } else if runs("__aenter__") {
                    self.method_returns(*of, "__aenter__")
                } else {
                    // Entered by what it inherits from outside: most give themselves.
                    one(obj.clone())
                }
            }
            _ => Found::default(),
        }
    }
}

fn one(obj: Obj) -> Found {
    many(vec![obj])
}

fn many(objs: Vec<Obj>) -> Found {
    let mut found = Found::default();
    found.add(Found {
        objs,
        guessed: false,
    });
    found
}

fn is_self(val: &Val) -> bool {
    match val {
        Val::This { instance, .. } => *instance,
        Val::Typed(ann) => matches!(&**ann, Ann::Is(val) if matches!(**val, Val::This { .. })),
        _ => false,
    }
}

/// What each of `of` gives, a guess if `of` was one.
fn each(of: &Found, what: impl Fn(&Obj) -> Found) -> Found {
    let mut found = Found::default();
    for obj in &of.objs {
        found.add(what(obj));
    }
    found.guessed |= of.guessed && !found.objs.is_empty();
    found
}

fn instance_of(class: &Found) -> Found {
    each(class, |obj| match obj {
        Obj::Class(of) => one(Obj::Instance(Receiver {
            class: of.class,
            exact: false,
        })),
        Obj::Holds(_) | Obj::Tuple(_) => one(obj.clone()),
        _ => Found::default(),
    })
}
