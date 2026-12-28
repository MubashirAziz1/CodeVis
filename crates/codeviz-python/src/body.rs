//! Walks module, class and function bodies in evaluation order, producing units, call
//! sites and the control flow over them.

use std::{collections::HashMap, rc::Rc};

use codeviz_ir::{ExitKind, Mode, Scalar};
use tree_sitter::Node;

use crate::{
    extract::{
        Class, Exception, Extractor, File, Guard, RawCall, RawStep, RawUnit, Site, Traits, UnitKind,
    },
    hash::content_hash,
    syntax::{
        arguments, child_of_kind, collapse, docstring, dotted, fields, keyword, label, last_name,
        location, name_node, named, positional, start, string_value, text,
    },
    value::{Import, Val, either},
};

mod handoff;
mod register;
mod values;

use handoff::{WRAPPERS, handoff_mode, is_spawner, keyword_mode};

type Locals = HashMap<String, Rc<Val>>;
type Steps = Vec<RawStep>;

/// Exceptions that say the program itself is wrong, or end it: Rust's `panic!`.
const PANICS: [&str; 4] = [
    "NotImplementedError",
    "AssertionError",
    "SystemExit",
    "KeyboardInterrupt",
];

/// Where a statement's definitions and assignments go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    Module,
    Class(usize),
    Function,
}

/// Extracts everything in a module.
pub(crate) fn module(ex: &mut Extractor, file: &File<'_>, unit: usize, root: Node<'_>) {
    let path = ex.out.units[unit].path.clone();
    let mut script_path = path.clone();
    script_path.push("<module>".to_owned());
    let script = ex.push(RawUnit::new(
        script_path,
        UnitKind::Script,
        file.module,
        Some(unit),
    ));
    let mut walker = Walker {
        frame: Frame::Module,
        // What a module defines sits in the module, not in the unit of what it runs.
        path,
        parent: unit,
        ..Walker::new(ex, file, script)
    };
    let mut steps = Vec::new();
    walker.block(root, false, &mut steps);
    let (calls, raises, main) = (walker.calls, walker.raises, walker.main);
    let total = calls.len();
    if let Some(raw) = ex.out.units.get_mut(script) {
        raw.calls = calls;
        raw.raises = raises;
        raw.body = Some(steps);
        raw.location = Some(location(file.uri, root));
    }
    if let Some(module) = ex.out.modules.get_mut(file.module) {
        module.script = Some(script);
        let is_main = module.path.last().is_some_and(|name| name == "__main__");
        module.main = main.or_else(|| is_main.then_some(0..total));
    }
}

struct Walker<'a, 'b, 't> {
    ex: &'a mut Extractor,
    file: &'b File<'t>,
    /// The unit its calls belong to.
    unit: usize,
    /// Id path and unit that what it defines goes under.
    path: Vec<String>,
    parent: usize,
    frame: Frame,
    /// The class whose `self` it sees.
    class: Option<usize>,
    /// What its instance is called: `self`.
    this: Option<String>,
    /// What names are bound to so far, enclosing functions' included.
    locals: Locals,
    calls: Vec<RawCall>,
    raises: Vec<(Exception, Option<Rc<Guard>>)>,
    returned: Vec<Rc<Val>>,
    yielded: Vec<Rc<Val>>,
    generator: bool,
    guard: Option<Rc<Guard>>,
    /// What the `except` being walked caught, for a bare `raise`.
    handling: Vec<Exception>,
    /// How many conditions deep the statement is, so that a second definition of a
    /// name adds to the first rather than replacing it.
    conditional: usize,
    /// The conditions the definitions of a module or class are under, for telling apart
    /// a function defined once for each.
    conditions: Vec<String>,
    lambdas: usize,
    /// Lambda node → its unit.
    lambda_units: HashMap<usize, usize>,
    /// The calls made under `if __name__ == "__main__"`.
    main: Option<std::ops::Range<usize>>,
}

impl<'a, 'b, 't> Walker<'a, 'b, 't> {
    fn new(ex: &'a mut Extractor, file: &'b File<'t>, unit: usize) -> Self {
        Self {
            ex,
            file,
            unit,
            path: Vec::new(),
            parent: unit,
            frame: Frame::Function,
            class: None,
            this: None,
            locals: HashMap::new(),
            calls: Vec::new(),
            raises: Vec::new(),
            returned: Vec::new(),
            yielded: Vec::new(),
            generator: false,
            guard: None,
            handling: Vec::new(),
            conditional: 0,
            conditions: Vec::new(),
            lambdas: 0,
            lambda_units: HashMap::new(),
            main: None,
        }
    }

    fn text(&self, node: Node<'_>) -> &'t str {
        text(node, self.file.source)
    }

    fn label(&self, node: Node<'_>) -> String {
        label(node, self.file.source)
    }

    // Names.

    fn bind(&mut self, name: &str, val: Rc<Val>) {
        let conditional = self.conditional > 0;
        match self.frame {
            Frame::Function => {
                self.locals.insert(name.to_owned(), val);
            }
            Frame::Module => {
                if let Some(module) = self.ex.out.modules.get_mut(self.file.module) {
                    let bound = module.names.entry(name.to_owned()).or_default();
                    if !conditional {
                        bound.clear();
                    }
                    bound.push(val);
                }
            }
            Frame::Class(class) => {
                if let Some(class) = self.ex.out.classes.get_mut(class) {
                    class.assigned.entry(name.to_owned()).or_default().push(val);
                }
            }
        }
    }

    /// Binds an assignment's target, a `for`'s or a `with`'s, to `val`.
    fn bind_target(&mut self, target: Node<'t>, val: &Rc<Val>) {
        match target.kind() {
            "identifier" => self.bind(self.text(target), Rc::clone(val)),
            "pattern_list" | "tuple_pattern" | "list_pattern" | "tuple" | "list"
            | "expression_list" => {
                for (at, part) in named(target).into_iter().enumerate() {
                    self.bind_target(part, &Rc::new(Val::Nth(Rc::clone(val), at)));
                }
            }
            "list_splat_pattern" | "list_splat" => {
                if let Some(rest) = target.named_child(0) {
                    self.bind_target(rest, &Rc::new(Val::Unknown));
                }
            }
            "as_pattern_target" | "parenthesized_expression" => {
                if let Some(inner) = target.named_child(0) {
                    self.bind_target(inner, val);
                }
            }
            "attribute" => {
                if let Some((class, field)) = self.own_field(target)
                    && let Some(class) = self.ex.out.classes.get_mut(class)
                {
                    let assigned = class.assigned.entry(field.to_owned()).or_default();
                    assigned.push(Rc::clone(val));
                }
            }
            _ => {}
        }
    }

    /// `self.name` → the class and `name`.
    fn own_field(&self, node: Node<'_>) -> Option<(usize, &'t str)> {
        let object = node.child_by_field_name("object")?;
        let is_self = object.kind() == "identifier"
            && self.this.as_deref() == Some(self.text(object))
            && node.kind() == "attribute";
        let field = node.child_by_field_name("attribute")?;
        is_self.then_some((self.class?, self.text(field)))
    }

    /// Runs `work` as one arm of a branch: names bound in it are put aside, to be
    /// joined with the other arms' by [`Self::join`].
    fn arm<T>(&mut self, before: &Locals, work: impl FnOnce(&mut Self) -> T) -> (T, Locals) {
        self.locals.clone_from(before);
        self.conditional += 1;
        let result = work(self);
        self.conditional -= 1;
        (result, std::mem::take(&mut self.locals))
    }

    /// [`Self::arm`], saying what `condition` the definitions in it are under.
    fn arm_when<T>(
        &mut self,
        condition: String,
        before: &Locals,
        work: impl FnOnce(&mut Self) -> T,
    ) -> (T, Locals) {
        self.conditions.push(condition);
        let result = self.arm(before, work);
        self.conditions.pop();
        result
    }

    /// Marks a definition with the conditions it is under.
    fn conditioned(&self, raw: &mut RawUnit) {
        if self.frame != Frame::Function && !self.conditions.is_empty() {
            let conditions = Scalar::from(self.conditions.join(", "));
            raw.attributes.insert("cfg".to_owned(), conditions);
        }
    }

    /// After a branch a name is whatever any arm left it as.
    fn join(&mut self, arms: Vec<Locals>) {
        let mut joined: Locals = HashMap::new();
        for arm in arms {
            for (name, val) in arm {
                joined
                    .entry(name)
                    .and_modify(|known| {
                        if !Rc::ptr_eq(known, &val) {
                            *known = either(known, &val);
                        }
                    })
                    .or_insert(val);
            }
        }
        self.locals = joined;
    }

    // Statements.

    fn body(&mut self, node: Option<Node<'t>>, tail: bool) -> Steps {
        let mut steps = Vec::new();
        if let Some(node) = node {
            self.block(node, tail, &mut steps);
        }
        steps
    }

    /// `tail` is whether the function ends after the block, so that a `return` that
    /// ends it is no early exit.
    fn block(&mut self, node: Node<'t>, tail: bool, steps: &mut Steps) {
        let statements = named(node);
        let last = statements.len().saturating_sub(1);
        for (at, statement) in statements.into_iter().enumerate() {
            self.statement(statement, tail && at == last, steps);
        }
    }

    fn statement(&mut self, node: Node<'t>, tail: bool, steps: &mut Steps) {
        match node.kind() {
            "expression_statement" => {
                for child in named(node) {
                    match child.kind() {
                        "assignment" => {
                            self.assignment(child, steps);
                        }
                        "augmented_assignment" => self.augmented_assignment(child, steps),
                        _ => self.expr(child, steps),
                    }
                }
            }
            "return_statement" => self.return_statement(node, tail, steps),
            "raise_statement" => self.raise_statement(node, steps),
            "assert_statement" => self.assert_statement(node, steps),
            "if_statement" => self.if_statement(node, tail, steps),
            "for_statement" => self.for_statement(node, steps),
            "while_statement" => self.while_statement(node, steps),
            "try_statement" => self.try_statement(node, tail, steps),
            "with_statement" => self.with_statement(node, tail, steps),
            "match_statement" => self.match_statement(node, tail, steps),
            "function_definition" => self.function(node, &[], node, steps),
            "class_definition" => self.class_definition(node, steps),
            "decorated_definition" => self.decorated(node, steps),
            "import_statement" => self.import(node),
            "import_from_statement" => self.import_from(node),
            "delete_statement" | "print_statement" | "exec_statement" => {
                for child in named(node) {
                    self.expr(child, steps);
                }
            }
            "type_alias_statement" => self.type_alias(node),
            _ => {}
        }
    }

    /// Returns the value assigned, for `a = b = value`.
    fn assignment(&mut self, node: Node<'t>, steps: &mut Steps) -> Rc<Val> {
        let left = node.child_by_field_name("left");
        let right = node.child_by_field_name("right");
        let mut val = match right {
            Some(inner) if inner.kind() == "assignment" => self.assignment(inner, steps),
            Some(value) => {
                self.expr(value, steps);
                self.value(value)
            }
            None => Rc::new(Val::Unknown),
        };
        let Some(left) = left else { return val };
        if let Some(value) = right
            && left.kind() == "identifier"
        {
            self.router(self.text(left), value);
            if self.text(left) == "urlpatterns" {
                self.url_patterns(value, None);
            }
        }
        if let Some(annotation) = node.child_by_field_name("type") {
            let declared = Rc::new(Val::Typed(self.annotation(annotation)));
            let field = match self.frame {
                Frame::Class(class) if left.kind() == "identifier" => {
                    Some((class, self.text(left)))
                }
                _ => self.own_field(left),
            };
            if let Some((class, name)) = field
                && let Some(class) = self.ex.out.classes.get_mut(class)
            {
                class.declared.insert(name.to_owned(), Rc::clone(&declared));
            }
            val = declared;
        }
        self.target_calls(left, steps);
        self.bind_target(left, &val);
        val
    }

    /// The calls in an assignment's target: `cache[key()] = ..`, `find().name = ..`.
    fn target_calls(&mut self, target: Node<'t>, steps: &mut Steps) {
        match target.kind() {
            "identifier" => {}
            "attribute" => {
                if let Some(object) = target.child_by_field_name("object") {
                    self.expr(object, steps);
                }
                let callee = self.value(target);
                self.record(target, callee, Site::Store, Mode::Call, steps);
            }
            _ => {
                for child in named(target) {
                    self.target_calls_or_expr(child, steps);
                }
            }
        }
    }

    fn target_calls_or_expr(&mut self, node: Node<'t>, steps: &mut Steps) {
        match node.kind() {
            "identifier" | "attribute" | "pattern_list" | "tuple_pattern" | "list_pattern"
            | "list_splat_pattern" => self.target_calls(node, steps),
            _ => self.expr(node, steps),
        }
    }

    fn augmented_assignment(&mut self, node: Node<'t>, steps: &mut Steps) {
        let (left, right) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        );
        if let Some(right) = right {
            self.expr(right, steps);
            if left.is_some_and(|l| self.text(l) == "urlpatterns") {
                self.url_patterns(right, None);
            }
        }
        if let Some(left) = left {
            self.target_calls(left, steps);
        }
    }

    fn return_statement(&mut self, node: Node<'t>, tail: bool, steps: &mut Steps) {
        if let Some(value) = node.named_child(0) {
            self.expr(value, steps);
            let val = self.value(value);
            self.returned.push(val);
        }
        // `return sys.exit(1)` has already ended.
        if !tail && !matches!(steps.last(), Some(RawStep::Exit { .. })) {
            steps.push(exit(ExitKind::Return, None));
        }
    }

    fn raise_statement(&mut self, node: Node<'t>, steps: &mut Steps) {
        let cause = node.child_by_field_name("cause").map(|c| c.id());
        let raised = named(node).into_iter().find(|c| Some(c.id()) != cause);
        let Some(raised) = raised else {
            // A bare `raise` passes on what the `except` around it caught.
            let caught = self.handling.first().cloned().unwrap_or(Exception {
                val: Rc::new(Val::Unknown),
                name: "Exception".to_owned(),
            });
            let what = format!("raise {}", caught.name);
            self.raise(caught, Some(what.trim().to_owned()), steps);
            return;
        };
        let (class, name) = if raised.kind() == "call" {
            self.implied_call(raised, steps);
            let function = raised.child_by_field_name("function").unwrap_or(raised);
            let name = last_name(function, self.file.source);
            // `raise make_error()` raises what the function returns.
            if name.starts_with(char::is_uppercase) || name.is_empty() {
                (self.value(function), name)
            } else {
                (self.value(raised), "")
            }
        } else {
            self.expr(raised, steps);
            let name = last_name(raised, self.file.source);
            let class = name.starts_with(char::is_uppercase);
            (self.value(raised), if class { name } else { "" })
        };
        let exception = Exception {
            val: class,
            name: name.to_owned(),
        };
        self.raise(exception, Some(self.label(raised)), steps);
    }

    fn raise(&mut self, exception: Exception, label: Option<String>, steps: &mut Steps) {
        let kind = if PANICS.contains(&exception.name.as_str()) {
            ExitKind::Panic
        } else {
            ExitKind::Error
        };
        self.raises.push((exception, self.guard.clone()));
        steps.push(RawStep::Exit {
            kind,
            label,
            raises: Some(self.raises.len() - 1),
        });
    }

    fn assert_statement(&mut self, node: Node<'t>, steps: &mut Steps) {
        let parts = named(node);
        for part in &parts {
            self.expr(*part, steps);
        }
        if parts.first().is_some_and(|c| c.kind() == "false") {
            steps.push(exit(ExitKind::Panic, Some(self.label(node))));
        }
    }

    fn if_statement(&mut self, node: Node<'t>, tail: bool, steps: &mut Steps) {
        let alternatives = fields(node, "alternative");
        self.if_chain(node, &alternatives, tail, steps);
    }

    /// `node` is an `if` or an `elif`; what is left of the chain is its `else`.
    fn if_chain(
        &mut self,
        node: Node<'t>,
        alternatives: &[Node<'t>],
        tail: bool,
        steps: &mut Steps,
    ) {
        let condition = node.child_by_field_name("condition");
        if let Some(condition) = condition {
            self.expr(condition, steps);
        }
        let is_main = self.frame == Frame::Module
            && condition.is_some_and(|c| {
                let condition = self.text(c);
                condition.contains("__name__") && condition.contains("__main__")
            });
        let first = self.calls.len();
        let before = self.locals.clone();
        let consequence = node.child_by_field_name("consequence");
        let written = condition.map(|c| self.label(c)).unwrap_or_default();
        let (then, after_then) = self.arm_when(written.clone(), &before, |w| {
            if let Some(condition) = condition {
                w.narrow(condition);
            }
            w.body(consequence, tail)
        });
        if is_main {
            self.main = Some(first..self.calls.len());
        }
        let (otherwise, after_else) = self.arm_when(format!("not({written})"), &before, |w| {
            let mut otherwise = Vec::new();
            match alternatives.split_first() {
                Some((clause, rest)) if clause.kind() == "elif_clause" => {
                    w.if_chain(*clause, rest, tail, &mut otherwise);
                }
                Some((clause, _)) => {
                    otherwise = w.body(clause.child_by_field_name("body"), tail);
                }
                None => {}
            }
            otherwise
        });
        // An arm that always leaves binds nothing for what follows.
        let mut after = Vec::new();
        if !leaves(&then) {
            after.push(after_then);
        }
        if !leaves(&otherwise) || after.is_empty() {
            after.push(after_else);
        }
        self.join(after);
        steps.push(RawStep::Branch {
            guard: condition.map(|c| self.label(c)),
            arms: vec![("then".to_owned(), then), ("else".to_owned(), otherwise)],
        });
    }

    /// `if isinstance(shape, Circle):` says what `shape` is inside.
    fn narrow(&mut self, condition: Node<'t>) {
        if condition.kind() == "boolean_operator" {
            let is_and = condition
                .child_by_field_name("operator")
                .is_some_and(|o| self.text(o) == "and");
            if is_and {
                for side in named(condition) {
                    self.narrow(side);
                }
            }
            return;
        }
        let is_check = condition.kind() == "call"
            && condition
                .child_by_field_name("function")
                .is_some_and(|f| self.text(f) == "isinstance");
        if !is_check {
            return;
        }
        if let [value, class] = positional(condition).as_slice()
            && value.kind() == "identifier"
            && self.frame == Frame::Function
        {
            let ty = self.annotation(*class);
            self.bind(self.text(*value), Rc::new(Val::Typed(ty)));
        }
    }

    fn for_statement(&mut self, node: Node<'t>, steps: &mut Steps) {
        let (left, right) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        );
        if let Some(right) = right {
            self.expr(right, steps);
        }
        if let (Some(left), Some(right)) = (left, right) {
            let item = Rc::new(Val::Elem(self.value(right)));
            self.bind_target(left, &item);
        }
        let named_as = |part: Option<Node<'_>>| part.map(|p| self.label(p)).unwrap_or_default();
        let label = format!("for {} in {}", named_as(left), named_as(right));
        self.conditional += 1;
        let body = self.body(node.child_by_field_name("body"), false);
        self.conditional -= 1;
        steps.push(RawStep::Loop { label, body });
        self.loop_else(node, steps);
    }

    fn while_statement(&mut self, node: Node<'t>, steps: &mut Steps) {
        let condition = node.child_by_field_name("condition");
        let label = format!(
            "while {}",
            condition.map(|c| self.label(c)).unwrap_or_default()
        );
        let mut body = Vec::new();
        if let Some(condition) = condition {
            self.expr(condition, &mut body);
        }
        self.conditional += 1;
        body.extend(self.body(node.child_by_field_name("body"), false));
        self.conditional -= 1;
        steps.push(RawStep::Loop { label, body });
        self.loop_else(node, steps);
    }

    fn loop_else(&mut self, node: Node<'t>, steps: &mut Steps) {
        if let Some(clause) = node.child_by_field_name("alternative") {
            let otherwise = self.body(clause.child_by_field_name("body"), false);
            steps.extend(otherwise);
        }
    }

    fn try_statement(&mut self, node: Node<'t>, tail: bool, steps: &mut Steps) {
        let clauses = named(node);
        let handlers: Vec<Node<'t>> = clauses
            .iter()
            .copied()
            .filter(|c| c.kind() == "except_clause" || c.kind() == "except_group_clause")
            .collect();
        let orelse = clauses.iter().find(|c| c.kind() == "else_clause");
        let last = clauses.iter().find(|c| c.kind() == "finally_clause");

        let caught: Vec<Option<Vec<Exception>>> =
            handlers.iter().map(|h| self.exceptions(*h)).collect();
        let outer = self.guard.clone();
        if !handlers.is_empty() {
            // One `except:` catches everything.
            let catches = caught.iter().cloned().collect::<Option<Vec<_>>>();
            let catches = catches.map(|each| each.into_iter().flatten().collect());
            self.guard = Some(Rc::new(Guard {
                catches,
                outer: outer.clone(),
            }));
        }
        self.conditional += 1;
        let body = self.body(node.child_by_field_name("body"), tail && orelse.is_none());
        self.conditional -= 1;
        self.guard = outer;

        let after_body = self.locals.clone();
        let (otherwise, after_else) = self.arm(&after_body, |w| {
            w.body(orelse.and_then(|c| c.child_by_field_name("body")), tail)
        });
        let mut after = vec![after_else];
        let mut arms = Vec::new();
        for (handler, caught) in handlers.iter().zip(caught) {
            let label = self.handler_label(*handler);
            let (steps, locals) = self.arm_when(label.clone(), &after_body, |w| {
                w.handler(*handler, caught, tail)
            });
            if !leaves(&steps) {
                after.push(locals);
            }
            arms.push((label, steps));
        }
        self.join(after);
        let finally = self.body(last.and_then(|c| child_of_kind(*c, "block")), tail);
        steps.push(RawStep::Try {
            body,
            handlers: arms,
            otherwise,
            finally,
        });
    }

    /// `except (KeyError, ValueError) as error` → the types, and the name.
    fn handler_parts(handler: Node<'t>) -> (Vec<Node<'t>>, Option<Node<'t>>) {
        let mut types = fields(handler, "value");
        let mut alias = handler.child_by_field_name("alias");
        if types.is_empty() {
            types = named(handler)
                .into_iter()
                .filter(|c| c.kind() != "block")
                .collect();
        }
        if let [only] = types.as_slice()
            && only.kind() == "as_pattern"
        {
            alias = only.child_by_field_name("alias");
            types = only.named_child(0).into_iter().collect();
        }
        types.retain(|t| Some(t.id()) != alias.map(|a| a.id()));
        let types = types
            .into_iter()
            .flat_map(|t| match t.kind() {
                "tuple" | "parenthesized_expression" => named(t),
                _ => vec![t],
            })
            .collect();
        (types, alias)
    }

    /// What an `except` catches; `None` for everything.
    fn exceptions(&mut self, handler: Node<'t>) -> Option<Vec<Exception>> {
        let (types, _) = Self::handler_parts(handler);
        let caught: Vec<Exception> = types
            .into_iter()
            .map(|ty| Exception {
                val: self.value(ty),
                name: last_name(ty, self.file.source).to_owned(),
            })
            .collect();
        (!caught.is_empty()).then_some(caught)
    }

    fn handler_label(&self, handler: Node<'t>) -> String {
        let end = child_of_kind(handler, "block").map_or(handler.end_byte(), |b| b.start_byte());
        let header = self
            .file
            .source
            .get(handler.start_byte()..end)
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        let header = header.split('#').next().unwrap_or_default();
        collapse(header).trim_end_matches(':').trim().to_owned()
    }

    fn handler(&mut self, handler: Node<'t>, caught: Option<Vec<Exception>>, tail: bool) -> Steps {
        let caught = caught.unwrap_or_else(|| {
            vec![Exception {
                val: Rc::new(Val::Unknown),
                name: "Exception".to_owned(),
            }]
        });
        if let (_, Some(alias)) = Self::handler_parts(handler) {
            let types = caught
                .iter()
                .map(|e| Rc::new(crate::value::Ann::Is(Rc::clone(&e.val))))
                .collect();
            let val = Rc::new(Val::Typed(Rc::new(crate::value::Ann::Any(types))));
            self.bind_target(alias, &val);
        }
        let outer = std::mem::replace(&mut self.handling, caught);
        let steps = self.body(child_of_kind(handler, "block"), tail);
        self.handling = outer;
        steps
    }

    fn with_statement(&mut self, node: Node<'t>, tail: bool, steps: &mut Steps) {
        let items: Vec<Node<'t>> = child_of_kind(node, "with_clause")
            .map(named)
            .unwrap_or_default()
            .into_iter()
            .flat_map(|item| match item.child_by_field_name("value") {
                // `with (a as b, c as d):`, which the grammar reads as one tuple.
                Some(value) if value.kind() == "tuple" => named(value),
                Some(value) => vec![value],
                None => Vec::new(),
            })
            .collect();
        let is_async = node.child(0).is_some_and(|c| c.kind() == "async");
        let (enter, leave) = if is_async {
            ("__aenter__", "__aexit__")
        } else {
            ("__enter__", "__exit__")
        };
        let mut entered = Vec::new();
        let mut suppressed = Vec::new();
        for item in items {
            let (value, alias) = if item.kind() == "as_pattern" {
                (item.named_child(0), item.child_by_field_name("alias"))
            } else {
                (Some(item), None)
            };
            let Some(value) = value else { continue };
            self.expr(value, steps);
            let val = self.value(value);
            if value.kind() == "call"
                && let Some(function) = value.child_by_field_name("function")
                && last_name(function, self.file.source) == "suppress"
            {
                suppressed.extend(positional(value).into_iter().map(|ty| (ty, item)));
            }
            self.implied_method(value, &val, enter, steps);
            if let Some(alias) = alias {
                self.bind_target(alias, &Rc::new(Val::Enter(Rc::clone(&val))));
            }
            entered.push((value, val));
        }

        let outer = self.guard.clone();
        if !suppressed.is_empty() {
            let catches = suppressed
                .iter()
                .map(|(ty, _)| Exception {
                    val: self.value(*ty),
                    name: last_name(*ty, self.file.source).to_owned(),
                })
                .collect();
            self.guard = Some(Rc::new(Guard {
                catches: Some(catches),
                outer: outer.clone(),
            }));
        }
        // Leaving runs `__exit__`, so a `return` at the end is not the end.
        let body = self.body(node.child_by_field_name("body"), tail);
        self.guard = outer;
        let mut finally = Vec::new();
        for (value, val) in entered.into_iter().rev() {
            self.implied_method(value, &val, leave, &mut finally);
        }
        let handlers = suppressed
            .first()
            .map(|(_, item)| (self.label(*item), Vec::new()))
            .into_iter()
            .collect();
        steps.push(RawStep::Try {
            body,
            handlers,
            otherwise: Vec::new(),
            finally,
        });
    }

    fn match_statement(&mut self, node: Node<'t>, tail: bool, steps: &mut Steps) {
        let subjects = fields(node, "subject");
        for subject in &subjects {
            self.expr(*subject, steps);
        }
        let written: Vec<String> = subjects.iter().map(|s| self.label(*s)).collect();
        let guard = format!("match {}", written.join(", "));
        let before = self.locals.clone();
        let mut after = Vec::new();
        let mut arms = Vec::new();
        let mut exhaustive = false;
        let cases = node
            .child_by_field_name("body")
            .map(named)
            .unwrap_or_default();
        for case in cases.into_iter().filter(|c| c.kind() == "case_clause") {
            let patterns: Vec<Node<'t>> = named(case)
                .into_iter()
                .filter(|c| c.kind() == "case_pattern")
                .collect();
            let condition = case.child_by_field_name("guard");
            let mut label: String = patterns
                .iter()
                .map(|p| self.label(*p))
                .collect::<Vec<_>>()
                .join(", ");
            if let Some(condition) = condition {
                label = format!("{label} {}", self.label(condition));
            } else if label == "_" || label.chars().all(|c| c.is_alphanumeric() || c == '_') {
                // `_`, or a bare name, matches anything; a constant's name has a dot.
                let literal = patterns.first().and_then(|p| p.named_child(0));
                exhaustive |= literal.is_none_or(|l| l.kind() == "dotted_name");
            }
            let (body, locals) = self.arm(&before, |w| {
                if let ([subject], [pattern]) = (subjects.as_slice(), patterns.as_slice()) {
                    w.narrow_case(*subject, *pattern);
                }
                let mut body = Vec::new();
                if let Some(condition) = condition {
                    w.expr(condition, &mut body);
                }
                body.extend(w.body(case.child_by_field_name("consequence"), tail));
                body
            });
            if !leaves(&body) {
                after.push(locals);
            }
            arms.push((label, body));
        }
        if !exhaustive {
            after.push(before);
            arms.push(("no match".to_owned(), Vec::new()));
        }
        if after.is_empty() {
            after.push(HashMap::new());
        }
        self.join(after);
        // A single arm always runs.
        if arms.len() == 1 {
            steps.extend(arms.into_iter().flat_map(|(_, body)| body));
        } else {
            steps.push(RawStep::Branch {
                guard: Some(guard),
                arms,
            });
        }
    }

    /// `case Circle(r=r):` says what the subject is, and `as c` names it.
    fn narrow_case(&mut self, subject: Node<'t>, pattern: Node<'t>) {
        let Some(inner) = pattern.named_child(0) else {
            return;
        };
        let (class, alias) = match inner.kind() {
            "as_pattern" => (
                inner.named_child(0).and_then(|p| p.named_child(0)),
                inner.child_by_field_name("alias"),
            ),
            _ => (Some(inner), None),
        };
        let Some(name) = class
            .filter(|c| c.kind() == "class_pattern")
            .and_then(|c| c.named_child(0))
        else {
            return;
        };
        let val = Rc::new(Val::Typed(self.annotation(name)));
        if subject.kind() == "identifier" && self.frame == Frame::Function {
            self.bind(self.text(subject), Rc::clone(&val));
        }
        if let Some(alias) = alias {
            self.bind_target(alias, &val);
        }
    }

    // Imports.

    fn import(&mut self, node: Node<'t>) {
        for name in fields(node, "name") {
            let (path, alias) = self.imported(name);
            let Some(first) = path.first().cloned() else {
                continue;
            };
            // `import a.b` binds `a`; `import a.b as c` binds `a.b`.
            let (bound, path) = match alias {
                Some(alias) => (alias, path),
                None => (first.clone(), vec![first]),
            };
            let import = Import {
                module: self.file.module,
                level: 0,
                path,
                name: None,
            };
            self.bind(&bound, Rc::new(Val::Import(import)));
        }
    }

    fn import_from(&mut self, node: Node<'t>) {
        let Some(from) = node.child_by_field_name("module_name") else {
            return;
        };
        let (level, path) = if from.kind() == "relative_import" {
            let level = child_of_kind(from, "import_prefix")
                .map_or(0, |p| self.text(p).matches('.').count());
            let path = child_of_kind(from, "dotted_name").and_then(|n| dotted(n, self.file.source));
            (level, path.unwrap_or_default())
        } else {
            (0, dotted(from, self.file.source).unwrap_or_default())
        };
        let import = |name: Option<String>| Import {
            module: self.file.module,
            level,
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            name,
        };
        if child_of_kind(node, "wildcard_import").is_some() {
            let star = import(None);
            if let Some(module) = self.ex.out.modules.get_mut(self.file.module) {
                module.stars.push(star);
            }
            return;
        }
        let names: Vec<(String, Import)> = fields(node, "name")
            .into_iter()
            .filter_map(|name| {
                let (path, alias) = self.imported(name);
                let name = path.last()?.clone();
                Some((alias.unwrap_or_else(|| name.clone()), import(Some(name))))
            })
            .collect();
        for (bound, import) in names {
            self.bind(&bound, Rc::new(Val::Import(import)));
        }
    }

    /// `a.b as c` → `["a", "b"]` and `c`.
    fn imported(&self, node: Node<'t>) -> (Vec<String>, Option<String>) {
        let (path, alias) = if node.kind() == "aliased_import" {
            (
                node.child_by_field_name("name"),
                node.child_by_field_name("alias"),
            )
        } else {
            (Some(node), None)
        };
        let path = path
            .and_then(|p| dotted(p, self.file.source))
            .unwrap_or_default();
        (
            path.into_iter().map(str::to_owned).collect(),
            alias.map(|a| self.text(a).to_owned()),
        )
    }

    fn type_alias(&mut self, node: Node<'t>) {
        let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) else {
            return;
        };
        let name = self.text(left).split('[').next().unwrap_or_default();
        let val = Rc::new(Val::Bounded(self.annotation(right)));
        self.bind(name, val);
    }

    // Definitions.

    fn decorated(&mut self, node: Node<'t>, steps: &mut Steps) {
        let decorators: Vec<Node<'t>> = named(node)
            .into_iter()
            .filter(|c| c.kind() == "decorator")
            .filter_map(|d| d.named_child(0))
            .collect();
        let Some(definition) = node.child_by_field_name("definition") else {
            return;
        };
        if definition.kind() == "class_definition" {
            self.class_definition(definition, steps);
        } else {
            self.function(definition, &decorators, node, steps);
        }
    }

    fn class_definition(&mut self, node: Node<'t>, steps: &mut Steps) {
        let Some(name_at) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_at).to_owned();
        let bases: Vec<Exception> = node
            .child_by_field_name("superclasses")
            .map(named)
            .unwrap_or_default()
            .into_iter()
            .filter(|b| b.kind() != "keyword_argument")
            .map(|base| {
                // `Repository[User]` is a `Repository`.
                let base = match base.kind() {
                    "subscript" => base.child_by_field_name("value").unwrap_or(base),
                    _ => base,
                };
                Exception {
                    val: self.value(base),
                    name: last_name(base, self.file.source).to_owned(),
                }
            })
            .collect();
        let protocol = bases.iter().any(|b| b.name == "Protocol");
        let kind = if protocol {
            UnitKind::Protocol
        } else {
            UnitKind::Class
        };
        let mut path = self.path.clone();
        path.push(name.clone());
        let mut raw = RawUnit::new(path.clone(), kind, self.file.module, Some(self.parent));
        raw.location = Some(location(self.file.uri, node));
        raw.content_hash = Some(content_hash(node, self.file.source));
        let body = node.child_by_field_name("body");
        raw.doc = body.and_then(|b| docstring(b, self.file.source));
        if !bases.is_empty() {
            let names: Vec<&str> = bases.iter().map(|b| b.name.as_str()).collect();
            raw.attributes
                .insert("bases".to_owned(), Scalar::from(names.join(", ")));
        }
        self.conditioned(&mut raw);
        let unit = self.ex.push(raw);
        let class = self.ex.out.classes.len();
        self.ex.out.classes.push(Class {
            unit,
            bases,
            methods: HashMap::new(),
            declared: HashMap::new(),
            assigned: HashMap::new(),
            name_at: Some(start(name_at)),
        });
        self.bind(&name, Rc::new(Val::Class(class)));

        // A class's body runs where the class is defined.
        let frame = std::mem::replace(&mut self.frame, Frame::Class(class));
        let outer_path = std::mem::replace(&mut self.path, path);
        let outer_parent = std::mem::replace(&mut self.parent, unit);
        let conditional = std::mem::take(&mut self.conditional);
        if let Some(body) = body {
            self.block(body, false, steps);
        }
        self.conditional = conditional;
        self.parent = outer_parent;
        self.path = outer_path;
        self.frame = frame;
    }

    #[allow(clippy::too_many_lines, reason = "one definition, start to end")]
    fn function(
        &mut self,
        node: Node<'t>,
        decorators: &[Node<'t>],
        whole: Node<'t>,
        steps: &mut Steps,
    ) {
        let source = self.file.source;
        let (Some(name_at), Some(body)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("body"),
        ) else {
            return;
        };
        let decorator_name = |d: &Node<'t>| {
            let callee = d.child_by_field_name("function").unwrap_or(*d);
            last_name(callee, source)
        };
        let marked = |names: &[&str]| {
            decorators
                .iter()
                .any(|d| names.contains(&decorator_name(d)))
        };
        if marked(&["overload"]) {
            // Declares a signature; the undecorated definition is what runs.
            return;
        }
        if self.frame == Frame::Function {
            for decorator in decorators {
                self.expr(*decorator, steps);
            }
        }

        let bound = self.text(name_at).to_owned();
        let accessor = decorators.iter().map(decorator_name).find(|name| {
            matches!(*name, "setter" | "deleter") && matches!(self.frame, Frame::Class(_))
        });
        let name = accessor.map_or_else(|| bound.clone(), |a| format!("{bound}.{a}"));
        let mut path = self.path.clone();
        path.push(name.clone());
        let class = match self.frame {
            Frame::Class(class) => Some(class),
            _ => None,
        };
        let is_async = node.child(0).is_some_and(|c| c.kind() == "async");

        let mut raw = RawUnit::new(
            path.clone(),
            UnitKind::Function {
                is_async,
                is_method: class.is_some(),
            },
            self.file.module,
            Some(self.parent),
        );
        raw.name.clone_from(&name);
        raw.class = class;
        raw.location = Some(location(self.file.uri, whole));
        raw.name_at = Some(start(name_at));
        raw.content_hash = Some(content_hash(whole, source));
        raw.doc = docstring(body, source);
        let header = source
            .get(node.start_byte()..body.start_byte())
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        let signature = collapse(&header);
        raw.attributes.insert(
            "signature".to_owned(),
            Scalar::from(signature.trim_end_matches(':').trim_end()),
        );
        if !decorators.is_empty() {
            let written: Vec<String> = decorators
                .iter()
                .map(|d| format!("@{}", self.label(*d)))
                .collect();
            raw.attributes
                .insert("decorators".to_owned(), Scalar::from(written.join(" ")));
        }
        raw.traits = Traits {
            property: marked(&["property", "cached_property", "hybrid_property"]),
            is_static: marked(&["staticmethod"]),
            class_method: marked(&["classmethod"])
                || matches!(bound.as_str(), "__new__" | "__init_subclass__"),
            placeholder: marked(&["abstractmethod"]) || self.is_placeholder(body),
            generator: false,
        };
        let traits = raw.traits;
        raw.decorators = decorators
            .iter()
            .map(|d| self.value(d.child_by_field_name("function").unwrap_or(*d)))
            .collect();
        self.conditioned(&mut raw);
        let unit = self.ex.push(raw);
        let val = Rc::new(Val::Function(unit));
        if let Some(class) = class {
            if let Some(class) = self.ex.out.classes.get_mut(class) {
                let methods = class.methods.entry(name).or_default();
                if self.conditional == 0 {
                    methods.clear();
                }
                methods.push(unit);
            }
        } else {
            self.bind(&bound, Rc::clone(&val));
        }
        self.registered(unit, &bound, decorators);

        // A nested function sees the names of those around it, itself among them.
        let locals = self.locals.clone();
        let (outer_class, outer_this) = (self.class, self.this.clone());
        let mut walker = Walker {
            path,
            class: class.or(outer_class),
            this: outer_this,
            locals,
            ..Walker::new(self.ex, self.file, unit)
        };
        let mut steps = Vec::new();
        walker.type_parameters(node);
        let parameters = walker.parameters(
            node.child_by_field_name("parameters"),
            class.filter(|_| !traits.is_static),
            traits.class_method,
            &mut steps,
        );
        let returns = node
            .child_by_field_name("return_type")
            .map(|ty| Rc::new(Val::Typed(walker.annotation(ty))));
        walker.block(body, true, &mut steps);
        walker.store(steps, parameters, returns);
    }

    /// Whether a body says only that something else is to run: a docstring, `...`,
    /// `raise NotImplementedError`.
    fn is_placeholder(&self, body: Node<'t>) -> bool {
        let statements: Vec<Node<'t>> = named(body)
            .into_iter()
            .filter(|s| {
                !(s.kind() == "expression_statement"
                    && s.named_child(0).is_some_and(|c| c.kind() == "string"))
            })
            .collect();
        match statements.as_slice() {
            [] => true,
            [only] => match only.kind() {
                "expression_statement" => {
                    only.named_child(0).is_some_and(|c| c.kind() == "ellipsis")
                }
                "raise_statement" => self.text(*only).contains("NotImplementedError"),
                _ => false,
            },
            _ => false,
        }
    }

    /// Puts what was walked into the unit it was walked for.
    fn store(self, steps: Steps, parameters: Vec<String>, returns: Option<Rc<Val>>) {
        let Some(raw) = self.ex.out.units.get_mut(self.unit) else {
            return;
        };
        raw.calls = self.calls;
        raw.raises = self.raises;
        raw.body = Some(steps);
        raw.parameters = parameters;
        raw.returns = returns;
        raw.traits.generator = self.generator;
        raw.returned = if self.generator {
            self.yielded
        } else {
            self.returned
        };
    }

    /// `def f[T: Shape](..)`: `T` stands for its bound.
    fn type_parameters(&mut self, node: Node<'t>) {
        let Some(list) = node.child_by_field_name("type_parameters") else {
            return;
        };
        for parameter in named(list) {
            let inner = parameter.named_child(0).unwrap_or(parameter);
            if inner.kind() == "constrained_type"
                && let [name, bound] = named(inner).as_slice()
            {
                let val = Rc::new(Val::Bounded(self.annotation(*bound)));
                self.bind(self.text(*name), val);
            }
        }
    }

    /// Binds a signature's names, and records what a framework calls to fill them
    /// (`Depends(get_db)`). Returns the names in order.
    fn parameters(
        &mut self,
        node: Option<Node<'t>>,
        method_of: Option<usize>,
        class_method: bool,
        steps: &mut Steps,
    ) -> Vec<String> {
        let mut names = Vec::new();
        for (index, parameter) in node.map(named).unwrap_or_default().into_iter().enumerate() {
            let annotation = parameter.child_by_field_name("type");
            let default = parameter.child_by_field_name("value");
            let (name, splat) = match parameter.kind() {
                "identifier" => (Some(parameter), false),
                "default_parameter" | "typed_default_parameter" => {
                    (parameter.child_by_field_name("name"), false)
                }
                "typed_parameter" => match parameter.named_child(0) {
                    Some(inner) if inner.kind() != "identifier" => (inner.named_child(0), true),
                    inner => (inner, false),
                },
                "list_splat_pattern" | "dictionary_splat_pattern" => {
                    (parameter.named_child(0), true)
                }
                // `/` and `*` alone.
                _ => (None, true),
            };
            let Some(name) = name else { continue };
            let name = self.text(name).to_owned();
            for part in annotation.into_iter().chain(default) {
                self.dependency(part, steps);
            }
            let val = match (method_of, annotation) {
                (Some(class), None) if index == 0 => {
                    self.class = Some(class);
                    self.this = (!class_method).then(|| name.clone());
                    Val::This {
                        class,
                        instance: !class_method,
                    }
                }
                (_, Some(_)) if splat => {
                    let each = annotation.map(|a| self.annotation(a));
                    Val::Holds(each.map(|a| Rc::new(Val::Typed(a))).into_iter().collect())
                }
                (_, Some(annotation)) => Val::Typed(self.annotation(annotation)),
                _ if splat => Val::Unknown,
                _ => Val::Param {
                    unit: self.unit,
                    index,
                    name: name.clone(),
                    default: default.map(|d| self.value(d)),
                },
            };
            self.locals.insert(name.clone(), Rc::new(val));
            names.push(name);
        }
        names
    }

    /// `db = Depends(get_db)`: the framework calls `get_db` before the function.
    fn dependency(&mut self, node: Node<'t>, steps: &mut Steps) {
        if node.kind() == "call" {
            let name = node
                .child_by_field_name("function")
                .map_or("", |f| last_name(f, self.file.source));
            if matches!(name, "Depends" | "Security")
                && let Some(function) = positional(node)
                    .first()
                    .copied()
                    .or_else(|| keyword(node, "dependency", self.file.source))
            {
                let callee = self.value(function);
                self.record(function, callee, Site::Implied, Mode::Call, steps);
            }
            return;
        }
        if matches!(node.kind(), "lambda" | "string") {
            return;
        }
        for child in named(node) {
            self.dependency(child, steps);
        }
    }

    // Expressions.

    fn expr(&mut self, node: Node<'t>, steps: &mut Steps) {
        match node.kind() {
            "call" => self.call(node, Mode::Call, steps),
            "attribute" => {
                if let Some(object) = node.child_by_field_name("object") {
                    self.expr(object, steps);
                }
                let callee = self.value(node);
                self.record(node, callee, Site::Load, Mode::Call, steps);
            }
            "conditional_expression" => self.conditional_expression(node, steps),
            "lambda" => {
                self.lambda(node);
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => self.comprehension(node, steps),
            "named_expression" => {
                if let (Some(name), Some(value)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("value"),
                ) {
                    self.expr(value, steps);
                    let val = self.value(value);
                    self.bind_target(name, &val);
                }
            }
            "yield" => {
                self.generator = true;
                let from = node.child(1).is_some_and(|c| c.kind() == "from");
                for child in named(node) {
                    self.expr(child, steps);
                    let val = self.value(child);
                    self.yielded
                        .push(if from { Rc::new(Val::Elem(val)) } else { val });
                }
            }
            "keyword_argument" => {
                if let Some(value) = node.child_by_field_name("value") {
                    self.expr(value, steps);
                }
            }
            "identifier" | "type" => {}
            _ => {
                for child in named(node) {
                    self.expr(child, steps);
                }
            }
        }
    }

    /// `a if c else b`.
    fn conditional_expression(&mut self, node: Node<'t>, steps: &mut Steps) {
        let parts = named(node);
        let [value, condition, otherwise] = parts.as_slice() else {
            return;
        };
        self.expr(*condition, steps);
        let (mut then, mut other) = (Vec::new(), Vec::new());
        self.expr(*value, &mut then);
        self.expr(*otherwise, &mut other);
        steps.push(RawStep::Branch {
            guard: Some(self.label(*condition)),
            arms: vec![("then".to_owned(), then), ("else".to_owned(), other)],
        });
    }

    /// `[f(x) for x in xs if g(x)]` is a loop over `xs`.
    fn comprehension(&mut self, node: Node<'t>, steps: &mut Steps) {
        let outer = self.locals.clone();
        let clauses: Vec<Node<'t>> = named(node)
            .into_iter()
            .filter(|c| matches!(c.kind(), "for_in_clause" | "if_clause"))
            .collect();
        self.clauses(&clauses, node.child_by_field_name("body"), steps);
        self.locals = outer;
    }

    fn clauses(&mut self, clauses: &[Node<'t>], body: Option<Node<'t>>, steps: &mut Steps) {
        let Some((clause, rest)) = clauses.split_first() else {
            if let Some(body) = body {
                self.expr(body, steps);
            }
            return;
        };
        let mut inside = Vec::new();
        if clause.kind() == "if_clause" {
            let Some(condition) = clause.named_child(0) else {
                return;
            };
            self.expr(condition, steps);
            self.clauses(rest, body, &mut inside);
            if !inside.is_empty() {
                steps.push(RawStep::Branch {
                    guard: Some(self.label(condition)),
                    arms: vec![("then".to_owned(), inside), ("else".to_owned(), Vec::new())],
                });
            }
            return;
        }
        let over = fields(*clause, "right");
        for each in &over {
            self.expr(*each, steps);
        }
        let left = clause.child_by_field_name("left");
        if let (Some(left), Some(right)) = (left, over.first()) {
            let item = Rc::new(Val::Elem(self.value(*right)));
            // A comprehension's names are its own, whatever it is written in.
            let frame = std::mem::replace(&mut self.frame, Frame::Function);
            self.bind_target(left, &item);
            self.frame = frame;
        }
        self.clauses(rest, body, &mut inside);
        if !inside.is_empty() {
            let named_as = |n: Option<&Node<'_>>| n.map(|n| self.label(*n)).unwrap_or_default();
            steps.push(RawStep::Loop {
                label: format!(
                    "for {} in {}",
                    named_as(left.as_ref()),
                    named_as(over.first())
                ),
                body: inside,
            });
        }
    }

    /// Builds a lambda as its own unit, in this one.
    fn lambda(&mut self, node: Node<'t>) -> usize {
        if let Some(&unit) = self.lambda_units.get(&node.id()) {
            return unit;
        }
        let mut path = self
            .ex
            .out
            .units
            .get(self.unit)
            .map(|u| u.path.clone())
            .unwrap_or_default();
        path.push(format!("{{lambda#{}}}", self.lambdas));
        self.lambdas += 1;
        let mut raw = RawUnit::new(
            path.clone(),
            UnitKind::Lambda,
            self.file.module,
            Some(self.unit),
        );
        raw.location = Some(location(self.file.uri, node));
        raw.content_hash = Some(content_hash(node, self.file.source));
        let unit = self.ex.push(raw);
        self.lambda_units.insert(node.id(), unit);

        let mut walker = Walker {
            path,
            class: self.class,
            this: self.this.clone(),
            locals: self.locals.clone(),
            ..Walker::new(self.ex, self.file, unit)
        };
        let mut steps = Vec::new();
        let parameters = walker.parameters(
            node.child_by_field_name("parameters"),
            None,
            false,
            &mut steps,
        );
        if let Some(body) = node.child_by_field_name("body") {
            walker.expr(body, &mut steps);
            let val = walker.value(body);
            walker.returned.push(val);
        }
        walker.store(steps, parameters, None);
        unit
    }

    /// Records a call written at `node`, and returns its index.
    fn record(
        &mut self,
        node: Node<'t>,
        callee: Rc<Val>,
        site: Site,
        mode: Mode,
        steps: &mut Steps,
    ) -> usize {
        let mut function = node.child_by_field_name("function").unwrap_or(node);
        while function.kind() == "parenthesized_expression"
            && let Some(inner) = function.named_child(0)
        {
            function = inner;
        }
        let text = match dotted(function, self.file.source) {
            Some(names) => names.join("."),
            None => match function.kind() {
                "attribute" => format!(".{}", last_name(function, self.file.source)),
                _ => self.label(function).split_whitespace().collect(),
            },
        };
        self.push_call(node, text, callee, site, mode, steps)
    }

    fn push_call(
        &mut self,
        node: Node<'t>,
        text: String,
        callee: Rc<Val>,
        site: Site,
        mode: Mode,
        steps: &mut Steps,
    ) -> usize {
        let function = node.child_by_field_name("function").unwrap_or(node);
        steps.push(RawStep::Call(self.calls.len()));
        self.calls.push(RawCall {
            text,
            site,
            callee,
            mode,
            via: None,
            arguments: Vec::new(),
            location: location(self.file.uri, node),
            name_at: name_node(function).map(start),
            guard: self.guard.clone(),
        });
        self.calls.len() - 1
    }

    /// `with` and the like calling a method that is not written.
    fn implied_method(&mut self, node: Node<'t>, val: &Rc<Val>, method: &str, steps: &mut Steps) {
        let callee = Rc::new(Val::Attr(Rc::clone(val), method.to_owned()));
        let index = self.push_call(
            node,
            format!(".{method}"),
            callee,
            Site::Implied,
            Mode::Call,
            steps,
        );
        if let Some(call) = self.calls.get_mut(index) {
            // What is written there is not the method's name.
            call.name_at = None;
        }
    }

    /// `raise AppError(..)`: the arguments, then the class's own `__init__` if it has one.
    fn implied_call(&mut self, node: Node<'t>, steps: &mut Steps) {
        let before = self.calls.len();
        self.call(node, Mode::Call, steps);
        let function = node.child_by_field_name("function").unwrap_or(node);
        let is_class = last_name(function, self.file.source).starts_with(char::is_uppercase);
        let own = name_node(function).map(start);
        for call in self.calls.iter_mut().skip(before) {
            if is_class && call.site == Site::Call && call.name_at == own {
                call.site = Site::Implied;
            }
        }
    }

    #[allow(clippy::too_many_lines, reason = "one call, start to end")]
    fn call(&mut self, node: Node<'t>, mode: Mode, steps: &mut Steps) {
        let source = self.file.source;
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        let name = last_name(function, source);
        if name == "super" && function.kind() == "identifier" {
            return;
        }
        match function.kind() {
            "identifier" => {}
            "attribute" => {
                if let Some(object) = function.child_by_field_name("object") {
                    self.expr(object, steps);
                }
            }
            _ => self.expr(function, steps),
        }
        if self.ends_program(function, node, steps) {
            return;
        }
        self.route_call(node, function, name);

        if name == "gather" {
            let together: Vec<Node<'t>> = arguments(node);
            if together.len() > 1 && together.iter().all(|a| a.kind() == "call") {
                let nodes = together
                    .into_iter()
                    .map(|each| {
                        let mut steps = Vec::new();
                        self.expr(each, &mut steps);
                        steps
                    })
                    .collect();
                steps.push(RawStep::Together(nodes));
                let callee = self.value(function);
                self.record(node, callee, Site::Call, mode, steps);
                return;
            }
        }

        let spawns = is_spawner(name);
        let by_default = handoff_mode(name);
        let mut handoffs: Vec<(Node<'t>, Mode)> = Vec::new();
        let mut spawned: Vec<Node<'t>> = Vec::new();
        for argument in arguments(node) {
            let (key, value) = if argument.kind() == "keyword_argument" {
                (
                    argument.child_by_field_name("name").map(|n| self.text(n)),
                    argument.child_by_field_name("value"),
                )
            } else {
                (None, Some(argument))
            };
            let Some(value) = value else { continue };
            let handed = keyword_mode(key, by_default);
            match value.kind() {
                "lambda" => {
                    self.lambda(value);
                    handoffs.push((value, handed));
                }
                "identifier" => handoffs.push((value, handed)),
                "attribute" => {
                    self.expr(value, steps);
                    handoffs.push((value, handed));
                }
                // `create_task(refresh())`: the call makes what then runs on its own.
                "call" if spawns && self.wrapped(value).is_none() => spawned.push(value),
                "call" => match self.wrapped(value) {
                    Some(inner) => {
                        for rest in arguments(value).into_iter().skip(1) {
                            self.expr(rest, steps);
                        }
                        if inner.kind() == "lambda" {
                            self.lambda(inner);
                        }
                        handoffs.push((inner, handed));
                    }
                    None => self.expr(value, steps),
                },
                _ => self.expr(value, steps),
            }
        }
        for call in spawned {
            self.call(call, Mode::Spawn, steps);
        }

        // `send_email.delay(user)` queues the task it is called on.
        if matches!(name, "delay" | "apply_async" | "send" | "kiq" | "defer")
            && function.kind() == "attribute"
            && let Some(task) = function.child_by_field_name("object")
        {
            let callee = self.value(task);
            self.record(task, callee, Site::Reference, Mode::Spawn, steps);
        }

        let callee = self.value(function);
        let written_out = matches!(function.kind(), "identifier" | "attribute")
            || (function.kind() == "parenthesized_expression" && !name.is_empty());
        // What a computed callee is (`make()()`, `handlers[i]()`) is seldom known.
        let site = if written_out {
            Site::Call
        } else {
            Site::Implied
        };
        let index = self.record(node, callee, site, mode, steps);
        let passed = self.passed(node);
        if let Some(call) = self.calls.get_mut(index) {
            call.arguments = passed;
        }
        if handoff::NEVER_CALLS.contains(&name) && function.kind() == "identifier" {
            return;
        }
        for (passed, mode) in handoffs {
            let callee = self.value(passed);
            let text = match passed.kind() {
                "lambda" => match self.lambda_units.get(&passed.id()) {
                    Some(&unit) => self.ex.out.units[unit].name.clone(),
                    None => continue,
                },
                _ => self.text(passed).split_whitespace().collect(),
            };
            let at = self.push_call(passed, text, callee, Site::Reference, mode, steps);
            if let Some(call) = self.calls.get_mut(at) {
                call.via = Some(index);
            }
        }
    }

    /// What a call passes, for telling what an unannotated parameter is.
    fn passed(&mut self, node: Node<'t>) -> Vec<(Option<String>, Rc<Val>)> {
        let mut passed = Vec::new();
        for argument in arguments(node) {
            match argument.kind() {
                "list_splat" => break,
                "dictionary_splat" => {}
                "keyword_argument" => {
                    if let (Some(name), Some(value)) = (
                        argument.child_by_field_name("name"),
                        argument.child_by_field_name("value"),
                    ) {
                        passed.push((Some(self.text(name).to_owned()), self.value(value)));
                    }
                }
                _ => passed.push((None, self.value(argument))),
            }
        }
        passed
    }

    /// `partial(f, x)` and the like stand for `f`.
    fn wrapped(&self, call: Node<'t>) -> Option<Node<'t>> {
        let function = call.child_by_field_name("function")?;
        WRAPPERS
            .contains(&last_name(function, self.file.source))
            .then(|| positional(call).first().copied())
            .flatten()
            .filter(|f| matches!(f.kind(), "identifier" | "attribute" | "lambda"))
    }

    /// `sys.exit(1)` ends the program; `sys.exit(main())` ends it well.
    fn ends_program(&mut self, function: Node<'t>, node: Node<'t>, steps: &mut Steps) -> bool {
        let written = self.text(function);
        let builtin = matches!(written, "exit" | "quit") && !self.locals.contains_key(written);
        if !(builtin || matches!(written, "sys.exit" | "os._exit" | "os.abort")) {
            return false;
        }
        let code = arguments(node).first().copied();
        if let Some(code) = code {
            self.expr(code, steps);
        }
        let fails = match code.map(|c| (c.kind(), self.text(c))) {
            None => written == "os.abort",
            Some(("integer", code)) => code != "0",
            Some(("string" | "concatenated_string" | "unary_operator", _)) => true,
            Some(_) => false,
        };
        let label = Some(self.label(node));
        if fails {
            let exits = Exception {
                val: Rc::new(Val::Unknown),
                name: "SystemExit".to_owned(),
            };
            self.raise(exits, label, steps);
        } else {
            steps.push(exit(ExitKind::Return, label));
        }
        true
    }

    fn string(&self, node: Node<'_>) -> Option<String> {
        string_value(node, self.file.source)
    }
}

fn exit(kind: ExitKind, label: Option<String>) -> RawStep {
    RawStep::Exit {
        kind,
        label,
        raises: None,
    }
}

/// Whether steps end by leaving the function, whatever way they go.
fn leaves(steps: &[RawStep]) -> bool {
    match steps.last() {
        Some(RawStep::Exit { .. }) => true,
        Some(RawStep::Branch { arms, .. }) => arms.iter().all(|(_, arm)| leaves(arm)),
        _ => false,
    }
}
