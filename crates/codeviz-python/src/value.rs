//! What an expression's value is known to be, as far as the source says.
//!
//! Extraction reads one file at a time, so it writes down *how* a value comes about
//! (`the result of calling Store`, `the attribute orders of that`) and leaves what that
//! is to [`crate::resolve`], which sees every file.

use std::rc::Rc;

/// An `import`, as written, in the module that writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Import {
    /// The module it is written in.
    pub(crate) module: usize,
    /// How many dots it starts with: 0 for an absolute import.
    pub(crate) level: usize,
    pub(crate) path: Vec<String>,
    /// The name taken out of the module; `None` for the module itself.
    pub(crate) name: Option<String>,
}

#[derive(Debug)]
pub(crate) enum Val {
    /// Nothing is known: a call into a dependency, a number, a shadowed name.
    Unknown,
    /// A name no function around it binds, looked up in its module.
    Name {
        module: usize,
        name: String,
    },
    Import(Import),
    /// A function, method or lambda, by its unit.
    Function(usize),
    Class(usize),
    /// `self` in a method of the class, or `cls` when not `instance`.
    This {
        class: usize,
        instance: bool,
    },
    /// `super()` in a method of the class.
    Super(usize),
    /// An unannotated parameter: whatever callers pass, by its place in the signature
    /// (`self` counted) and its name, or its default.
    Param {
        unit: usize,
        index: usize,
        name: String,
        default: Option<Rc<Val>>,
    },
    /// A value annotated with a type.
    Typed(Rc<Ann>),
    Attr(Rc<Val>, String),
    /// What calling it returns. `await` leaves it as it is.
    Call(Rc<Val>),
    /// What iterating over it or subscripting it gives.
    Elem(Rc<Val>),
    /// The nth value of unpacking it.
    Nth(Rc<Val>, usize),
    /// What `with .. as` binds.
    Enter(Rc<Val>),
    /// A list, set, dict or generator holding these.
    Holds(Vec<Rc<Val>>),
    Tuple(Vec<Rc<Val>>),
    /// One of these: `a or b`, or a name bound differently in two arms.
    Any(Vec<Rc<Val>>),
    /// `TypeVar("T", bound=..)`.
    Bounded(Rc<Ann>),
}

/// A type annotation.
#[derive(Debug)]
pub(crate) enum Ann {
    Is(Rc<Val>),
    /// `base[args]`, with the last name of `base`.
    Generic {
        name: String,
        base: Rc<Val>,
        args: Vec<Rc<Ann>>,
    },
    Any(Vec<Rc<Ann>>),
    /// `None`, `...`, a literal.
    Nothing,
}

/// One value for a name bound differently in two arms.
pub(crate) fn either(a: &Rc<Val>, b: &Rc<Val>) -> Rc<Val> {
    fn flat(val: &Rc<Val>, out: &mut Vec<Rc<Val>>) {
        match &**val {
            Val::Any(vals) => vals.iter().for_each(|v| flat(v, out)),
            Val::Unknown => {}
            _ if out.iter().any(|v| Rc::ptr_eq(v, val)) => {}
            _ => out.push(Rc::clone(val)),
        }
    }
    let mut vals = Vec::new();
    flat(a, &mut vals);
    flat(b, &mut vals);
    match vals.len() {
        0 => Rc::new(Val::Unknown),
        1 => vals.remove(0),
        _ => Rc::new(Val::Any(vals)),
    }
}
