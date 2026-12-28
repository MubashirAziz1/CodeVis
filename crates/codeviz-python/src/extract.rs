//! Syntax-only pass: modules, classes, functions, call sites and control flow, with no
//! cross-file knowledge. Resolution happens in [`crate::resolve`].

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    rc::Rc,
};

use codeviz_ir::{ContentHash, ExitKind, Location, Mode, Role, Scalar};
use tree_sitter::Parser;

use crate::{
    Error, body, discover::SourceFile, newer, routes::Routes, syntax::docstring, value::Val,
};

/// How a call site was written, which says what counts as it calling something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Site {
    /// `f(..)`: a call whatever it resolves to.
    Call,
    /// A call only worth showing when it reaches the project's own code: raising an
    /// exception runs its `__init__`, `with` runs `__enter__`, `make()()` whatever
    /// `make` returned.
    Implied,
    /// `x.total` read: a call when `total` is a property.
    Load,
    /// `x.total = 1`: a call when `total` is a property with a setter.
    Store,
    /// A name passed along, as in `map(price, orders)`: a call when it is a function.
    Reference,
}

#[derive(Debug)]
pub(crate) struct RawCall {
    pub(crate) text: String,
    pub(crate) site: Site,
    /// What is called.
    pub(crate) callee: Rc<Val>,
    pub(crate) mode: Mode,
    /// For a function handed over: the call it was passed to, by index.
    pub(crate) via: Option<usize>,
    /// What is passed, with its keyword; nothing past a `*args`.
    pub(crate) arguments: Vec<(Option<String>, Rc<Val>)>,
    pub(crate) location: Location,
    /// Where the name of what it calls is written, as [`crate::syntax::start`] gives it.
    pub(crate) name_at: Option<(u32, u32)>,
    /// The `try`s it is written in, which may catch what it raises.
    pub(crate) guard: Option<Rc<Guard>>,
}

/// An exception's type, as written.
#[derive(Debug, Clone)]
pub(crate) struct Exception {
    pub(crate) val: Rc<Val>,
    /// Its last name; empty when it is not a name: `raise make_error()`.
    pub(crate) name: String,
}

/// What a `try` around a statement catches, and the `try` around that one.
#[derive(Debug)]
pub(crate) struct Guard {
    /// The types its `except`s name; `None` catches everything.
    pub(crate) catches: Option<Vec<Exception>>,
    pub(crate) outer: Option<Rc<Guard>>,
}

/// Control flow as extracted: like the IR's steps, but a `try` is kept whole, since
/// what it catches is only known once every class is.
#[derive(Debug)]
pub(crate) enum RawStep {
    Call(usize),
    Branch {
        guard: Option<String>,
        arms: Vec<(String, Vec<RawStep>)>,
    },
    Loop {
        label: String,
        body: Vec<RawStep>,
    },
    /// Each runs at the same time as the others.
    Together(Vec<Vec<RawStep>>),
    Try {
        body: Vec<RawStep>,
        handlers: Vec<(String, Vec<RawStep>)>,
        otherwise: Vec<RawStep>,
        finally: Vec<RawStep>,
    },
    Exit {
        kind: ExitKind,
        label: Option<String>,
        /// For `raise`: what is raised, by index into the unit's `raises`.
        raises: Option<usize>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitKind {
    Package,
    Module,
    Class,
    Protocol,
    Function {
        is_async: bool,
        is_method: bool,
    },
    Lambda,
    /// What a module runs when it is imported or run as a script.
    Script,
}

impl UnitKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Module => "module",
            Self::Class => "class",
            Self::Protocol => "protocol",
            Self::Function {
                is_method: true, ..
            } => "method",
            Self::Function { is_async: true, .. } => "async_fn",
            Self::Function { .. } => "fn",
            Self::Lambda => "closure",
            Self::Script => "script",
        }
    }

    pub(crate) fn role(self) -> Role {
        match self {
            Self::Package | Self::Module | Self::Class | Self::Protocol => Role::Group,
            Self::Function { .. } | Self::Lambda | Self::Script => Role::Invocable,
        }
    }
}

/// What a function's decorators and body say about calling it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "independent facts")]
pub(crate) struct Traits {
    pub(crate) property: bool,
    /// Called without the instance it is reached through.
    pub(crate) is_static: bool,
    pub(crate) class_method: bool,
    /// Its body is a placeholder: `@abstractmethod`, `...`, `raise NotImplementedError`.
    pub(crate) placeholder: bool,
    /// `yield`s, so calling it gives something to iterate over (or enter).
    pub(crate) generator: bool,
}

#[derive(Debug)]
pub(crate) struct RawUnit {
    /// Id path, e.g. `["shop", "models", "User", "save"]`.
    pub(crate) path: Vec<String>,
    /// The unit it is in, by index.
    pub(crate) parent: Option<usize>,
    pub(crate) name: String,
    pub(crate) kind: UnitKind,
    pub(crate) module: usize,
    /// For a method, its class.
    pub(crate) class: Option<usize>,
    pub(crate) location: Option<Location>,
    /// Where its name is written, as [`crate::syntax::start`] gives it.
    pub(crate) name_at: Option<(u32, u32)>,
    pub(crate) content_hash: Option<ContentHash>,
    pub(crate) doc: Option<String>,
    pub(crate) attributes: BTreeMap<String, Scalar>,
    pub(crate) calls: Vec<RawCall>,
    pub(crate) body: Option<Vec<RawStep>>,
    pub(crate) raises: Vec<(Exception, Option<Rc<Guard>>)>,
    pub(crate) parameters: Vec<String>,
    pub(crate) traits: Traits,
    /// The declared return type, as the value it stands for.
    pub(crate) returns: Option<Rc<Val>>,
    /// What its `return`s give (or its `yield`s, for a generator).
    pub(crate) returned: Vec<Rc<Val>>,
    pub(crate) decorators: Vec<Rc<Val>>,
}

impl RawUnit {
    pub(crate) fn new(
        path: Vec<String>,
        kind: UnitKind,
        module: usize,
        parent: Option<usize>,
    ) -> Self {
        Self {
            name: path.last().cloned().unwrap_or_default(),
            path,
            parent,
            kind,
            module,
            class: None,
            location: None,
            name_at: None,
            content_hash: None,
            doc: None,
            attributes: BTreeMap::new(),
            calls: Vec::new(),
            body: None,
            raises: Vec::new(),
            parameters: Vec::new(),
            traits: Traits::default(),
            returns: None,
            returned: Vec::new(),
            decorators: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Class {
    pub(crate) unit: usize,
    pub(crate) bases: Vec<Exception>,
    /// Methods by name, a property's setter as `total.setter`; more than one when
    /// defined under conditions.
    pub(crate) methods: HashMap<String, Vec<usize>>,
    /// Fields annotated with a type, on the class or on `self`.
    pub(crate) declared: HashMap<String, Rc<Val>>,
    /// What is assigned to fields: `self.store = Store()`, `store = Store()`.
    pub(crate) assigned: HashMap<String, Vec<Rc<Val>>>,
    pub(crate) name_at: Option<(u32, u32)>,
}

#[derive(Debug)]
pub(crate) struct Module {
    pub(crate) path: Vec<String>,
    /// Whether it is a package's `__init__.py`, which relative imports count from.
    pub(crate) package: bool,
    /// What its names are bound to; more than one when bound under conditions.
    pub(crate) names: HashMap<String, Vec<Rc<Val>>>,
    /// `from x import *`.
    pub(crate) stars: Vec<crate::value::Import>,
    /// The unit of what it runs itself, and which of its calls are the program's:
    /// those under `if __name__ == "__main__"`, or all of a `__main__.py`'s.
    pub(crate) script: Option<usize>,
    pub(crate) main: Option<std::ops::Range<usize>>,
}

#[derive(Debug, Default)]
pub(crate) struct Extraction {
    pub(crate) units: Vec<RawUnit>,
    pub(crate) classes: Vec<Class>,
    pub(crate) modules: Vec<Module>,
    /// Dotted path to module, aliases included.
    pub(crate) by_path: HashMap<String, usize>,
    pub(crate) routes: Routes,
    /// Files with something in them that does not parse.
    pub(crate) broken: Vec<String>,
}

pub(crate) struct Extractor {
    pub(crate) parser: Parser,
    pub(crate) out: Extraction,
    /// Dotted path to the unit of the module or package there.
    groups: HashMap<String, usize>,
}

pub(crate) struct File<'t> {
    pub(crate) source: &'t [u8],
    pub(crate) uri: &'t str,
    pub(crate) module: usize,
}

impl Extractor {
    pub(crate) fn new() -> Result<Self, Error> {
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_python::LANGUAGE.into())?;
        Ok(Self {
            parser,
            out: Extraction::default(),
            groups: HashMap::new(),
        })
    }

    pub(crate) fn extract(&mut self, source: &[u8], file: &SourceFile) -> Result<(), Error> {
        let mut parse = |source: &[u8]| {
            let tree = self.parser.parse(source, None);
            tree.ok_or_else(|| Error::Parse(file.path.clone()))
        };
        let mut tree = parse(source)?;
        let mut source = Cow::Borrowed(source);
        if tree.root_node().has_error()
            && let Some(known) = newer::in_older_words(&source, tree.root_node())
        {
            tree = parse(&known)?;
            source = Cow::Owned(known);
        }
        let source = &*source;
        let root = tree.root_node();
        if root.has_error() {
            self.out.broken.push(file.uri.clone());
        }
        let module = self.out.modules.len();
        self.out.modules.push(Module {
            path: file.module.clone(),
            package: file.package,
            names: HashMap::new(),
            stars: Vec::new(),
            script: None,
            main: None,
        });
        for path in std::iter::once(&file.module).chain(&file.alias) {
            self.out.by_path.entry(path.join(".")).or_insert(module);
        }

        let unit = self.group(&file.module, module, file.package);
        if let Some(unit) = self.out.units.get_mut(unit) {
            unit.module = module;
            unit.doc = docstring(root, source);
            unit.location = Some(Location {
                uri: file.uri.clone(),
                range: None,
            });
        }
        let file = File {
            source,
            uri: &file.uri,
            module,
        };
        body::module(self, &file, unit, root);
        Ok(())
    }

    /// The unit of the module or package at `path`, made with those around it if need be.
    fn group(&mut self, path: &[String], module: usize, package: bool) -> usize {
        let key = path.join(".");
        let kind = if package {
            UnitKind::Package
        } else {
            UnitKind::Module
        };
        if let Some(&unit) = self.groups.get(&key) {
            return unit;
        }
        let parent = path
            .split_last()
            .map(|(_, around)| around)
            .filter(|around| !around.is_empty())
            .map(|around| self.group(around, module, true));
        let unit = self.push(RawUnit::new(path.to_vec(), kind, module, parent));
        self.groups.insert(key, unit);
        unit
    }

    pub(crate) fn push(&mut self, unit: RawUnit) -> usize {
        self.out.units.push(unit);
        self.out.units.len() - 1
    }

    pub(crate) fn finish(self) -> Extraction {
        self.out
    }
}
