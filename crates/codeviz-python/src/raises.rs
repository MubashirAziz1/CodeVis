//! Which calls can end their caller with an exception.
//!
//! Rust marks these with `?`; in Python any call may raise, and nothing says so where it
//! is made. A call is taken to pass on an exception when what it calls has a `raise`
//! that no `try` on the way catches. What a dependency may raise is not known, and is
//! not guessed at.

use std::collections::HashSet;

use codeviz_ir::{ExitKind, Mode};

use crate::{
    extract::{Exception, Extraction, Guard, RawStep},
    resolve::Resolved,
    types::{Obj, Types},
};

/// An exception's type, as far as it is known.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Raised {
    /// One the project defines.
    Ours(usize),
    /// One it does not, by name.
    Named(String),
    /// `raise error`, for an error made elsewhere.
    Unknown,
}

/// The builtin exceptions with another than `Exception` above them.
const BUILTIN: [(&str, &str); 52] = [
    ("SystemExit", "BaseException"),
    ("KeyboardInterrupt", "BaseException"),
    ("GeneratorExit", "BaseException"),
    ("CancelledError", "BaseException"),
    ("Exception", "BaseException"),
    ("FloatingPointError", "ArithmeticError"),
    ("OverflowError", "ArithmeticError"),
    ("ZeroDivisionError", "ArithmeticError"),
    ("ModuleNotFoundError", "ImportError"),
    ("IndexError", "LookupError"),
    ("KeyError", "LookupError"),
    ("UnboundLocalError", "NameError"),
    ("BlockingIOError", "OSError"),
    ("ChildProcessError", "OSError"),
    ("ConnectionError", "OSError"),
    ("BrokenPipeError", "ConnectionError"),
    ("ConnectionAbortedError", "ConnectionError"),
    ("ConnectionRefusedError", "ConnectionError"),
    ("ConnectionResetError", "ConnectionError"),
    ("FileExistsError", "OSError"),
    ("FileNotFoundError", "OSError"),
    ("InterruptedError", "OSError"),
    ("IsADirectoryError", "OSError"),
    ("NotADirectoryError", "OSError"),
    ("PermissionError", "OSError"),
    ("ProcessLookupError", "OSError"),
    ("TimeoutError", "OSError"),
    ("IOError", "OSError"),
    ("EnvironmentError", "OSError"),
    ("NotImplementedError", "RuntimeError"),
    ("RecursionError", "RuntimeError"),
    ("BrokenBarrierError", "RuntimeError"),
    ("IndentationError", "SyntaxError"),
    ("TabError", "IndentationError"),
    ("UnicodeError", "ValueError"),
    ("UnicodeDecodeError", "UnicodeError"),
    ("UnicodeEncodeError", "UnicodeError"),
    ("UnicodeTranslateError", "UnicodeError"),
    ("JSONDecodeError", "ValueError"),
    ("BytesWarning", "Warning"),
    ("DeprecationWarning", "Warning"),
    ("EncodingWarning", "Warning"),
    ("FutureWarning", "Warning"),
    ("ImportWarning", "Warning"),
    ("PendingDeprecationWarning", "Warning"),
    ("ResourceWarning", "Warning"),
    ("RuntimeWarning", "Warning"),
    ("SyntaxWarning", "Warning"),
    ("UnicodeWarning", "Warning"),
    ("UserWarning", "Warning"),
    ("RequestValidationError", "ValidationError"),
    ("Http404", "Exception"),
];

pub(crate) struct Raises<'a> {
    types: &'a Types<'a>,
    /// What each function may end its caller with.
    escaping: Vec<HashSet<Raised>>,
}

impl<'a> Raises<'a> {
    pub(crate) fn new(
        source: &Extraction,
        types: &'a Types<'a>,
        resolved: &[Vec<Resolved>],
    ) -> Self {
        let mut raises = Self {
            types,
            escaping: Vec::new(),
        };
        raises.escaping = source
            .units
            .iter()
            .map(|unit| {
                let errors = errors(unit.body.as_deref().unwrap_or_default());
                unit.raises
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| errors.contains(at))
                    .filter(|(_, (raised, guard))| !raises.caught(raised, guard.as_deref()))
                    .map(|(_, (raised, _))| raises.raised(raised))
                    .collect()
            })
            .collect();
        loop {
            let mut changed = false;
            for (at, unit) in source.units.iter().enumerate() {
                let mut more = Vec::new();
                for (call, resolved) in unit.calls.iter().zip(&resolved[at]) {
                    if call.mode != Mode::Call {
                        continue;
                    }
                    for raised in resolved.units.iter().flat_map(|to| &raises.escaping[*to]) {
                        if !raises.escaping[at].contains(raised)
                            && !raises.catches(call.guard.as_deref(), raised)
                        {
                            more.push(raised.clone());
                        }
                    }
                }
                changed |= !more.is_empty();
                raises.escaping[at].extend(more);
            }
            if !changed {
                return raises;
            }
        }
    }

    /// Whether a call of any of `units` may end its caller, written inside `guard`.
    pub(crate) fn passes_on(&self, units: &[usize], guard: Option<&Guard>) -> bool {
        units
            .iter()
            .flat_map(|unit| &self.escaping[*unit])
            .any(|raised| !self.catches(guard, raised))
    }

    /// Whether a `raise` written inside `guard` never leaves the function.
    pub(crate) fn caught(&self, raised: &Exception, guard: Option<&Guard>) -> bool {
        self.catches(guard, &self.raised(raised))
    }

    fn raised(&self, exception: &Exception) -> Raised {
        let ours = self
            .types
            .eval(&exception.val)
            .objs
            .into_iter()
            .find_map(|obj| match obj {
                Obj::Class(of) | Obj::Instance(of) => Some(of.class),
                _ => None,
            });
        match ours {
            Some(class) => Raised::Ours(class),
            None if exception.name.is_empty() => Raised::Unknown,
            None => Raised::Named(exception.name.clone()),
        }
    }

    fn catches(&self, mut guard: Option<&Guard>, raised: &Raised) -> bool {
        while let Some(at) = guard {
            let caught = at.catches.as_ref().is_none_or(|types| {
                types
                    .iter()
                    .any(|handler| self.is_a(raised, &self.raised(handler)))
            });
            if caught {
                return true;
            }
            guard = at.outer.as_deref();
        }
        false
    }

    /// Whether `raised` is a `handler`.
    fn is_a(&self, raised: &Raised, handler: &Raised) -> bool {
        match (raised, handler) {
            (_, Raised::Named(name)) if name == "BaseException" => true,
            (Raised::Unknown, Raised::Named(name)) => name == "Exception",
            (Raised::Ours(class), Raised::Ours(handler)) => {
                self.types.lineage(*class).contains(handler)
            }
            (Raised::Ours(class), Raised::Named(handler)) => {
                let above: Vec<&str> = self
                    .types
                    .lineage(*class)
                    .iter()
                    .flat_map(|c| &self.types.source.classes[*c].bases)
                    .filter(|base| self.types.eval(&base.val).objs.is_empty())
                    .map(|base| base.name.as_str())
                    .collect();
                above.is_empty() && handler == "Exception"
                    || above.iter().any(|name| named_is_a(name, handler))
            }
            (Raised::Named(raised), Raised::Named(handler)) => named_is_a(raised, handler),
            _ => false,
        }
    }
}

fn named_is_a(raised: &str, handler: &str) -> bool {
    let mut at = raised;
    loop {
        if at == handler {
            return true;
        }
        at = match BUILTIN.iter().find(|(name, _)| *name == at) {
            Some((_, above)) => above,
            None if at == "BaseException" => return false,
            None => "Exception",
        };
    }
}

/// The `raise`s in a body that are errors: a panic passes every call on its own.
fn errors(steps: &[RawStep]) -> HashSet<usize> {
    let mut found = HashSet::new();
    let mut stack: Vec<&RawStep> = steps.iter().collect();
    while let Some(step) = stack.pop() {
        match step {
            RawStep::Exit {
                kind: ExitKind::Error,
                raises: Some(at),
                ..
            } => {
                found.insert(*at);
            }
            RawStep::Call(_) | RawStep::Exit { .. } => {}
            RawStep::Branch { arms, .. } => stack.extend(arms.iter().flat_map(|(_, arm)| arm)),
            RawStep::Loop { body, .. } => stack.extend(body),
            RawStep::Together(each) => stack.extend(each.iter().flatten()),
            RawStep::Try {
                body,
                handlers,
                otherwise,
                finally,
            } => {
                stack.extend(body.iter().chain(otherwise).chain(finally));
                stack.extend(handlers.iter().flat_map(|(_, body)| body));
            }
        }
    }
    found
}
