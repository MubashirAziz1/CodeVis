//! Writing down how an expression's value comes about, and what an annotation names.

use std::rc::Rc;

use tree_sitter::Node;

use super::Walker;
use crate::{
    syntax::{keyword, last_name, named, positional, string_value, text},
    value::{Ann, Val, either},
};

/// Longest chain of calls and attributes followed; what is past it is unknown.
const DEEPEST: usize = 200;

impl<'t> Walker<'_, '_, 't> {
    pub(super) fn value(&self, node: Node<'t>) -> Rc<Val> {
        self.value_at(node, 0)
    }

    fn name(&self, name: &str) -> Rc<Val> {
        if let Some(val) = self.locals.get(name) {
            return Rc::clone(val);
        }
        if let super::Frame::Class(class) = self.frame
            && let Some(class) = self.ex.out.classes.get(class)
            && (class.assigned.contains_key(name) || class.methods.contains_key(name))
        {
            let at = Rc::new(Val::Class(self.class_index(class.unit)));
            return Rc::new(Val::Attr(at, name.to_owned()));
        }
        Rc::new(Val::Name {
            module: self.file.module,
            name: name.to_owned(),
        })
    }

    fn class_index(&self, unit: usize) -> usize {
        let classes = &self.ex.out.classes;
        classes
            .iter()
            .rposition(|c| c.unit == unit)
            .unwrap_or(classes.len())
    }

    fn value_at(&self, node: Node<'t>, depth: usize) -> Rc<Val> {
        if depth > DEEPEST {
            return Rc::new(Val::Unknown);
        }
        let deeper = |n: Node<'t>| self.value_at(n, depth + 1);
        let field = |name: &str| node.child_by_field_name(name).map(deeper);
        let unknown = || Rc::new(Val::Unknown);
        let val = match node.kind() {
            "identifier" => return self.name(self.text(node)),
            "attribute" => {
                let (Some(object), Some(name)) =
                    (field("object"), node.child_by_field_name("attribute"))
                else {
                    return unknown();
                };
                Val::Attr(object, self.text(name).to_owned())
            }
            "call" => return self.call_value(node, depth),
            "await" | "parenthesized_expression" | "keyword_argument" => {
                let inner = field("value").or_else(|| node.named_child(0).map(deeper));
                return inner.unwrap_or_else(unknown);
            }
            "named_expression" => return field("value").unwrap_or_else(unknown),
            "conditional_expression" => {
                let parts = named(node);
                return match parts.as_slice() {
                    [value, _, otherwise] => either(&deeper(*value), &deeper(*otherwise)),
                    _ => unknown(),
                };
            }
            // `a or b`; and `A | B`, which between classes is a type.
            "boolean_operator" | "binary_operator" => {
                let is_union = node.kind() == "boolean_operator"
                    || node
                        .child_by_field_name("operator")
                        .is_some_and(|o| self.text(o) == "|");
                return match (field("left"), field("right")) {
                    (Some(left), Some(right)) if is_union => either(&left, &right),
                    _ => unknown(),
                };
            }
            "subscript" => match field("value") {
                Some(value) => Val::Elem(value),
                None => return unknown(),
            },
            "list" | "set" => Val::Holds(
                named(node)
                    .into_iter()
                    .filter(|n| n.kind() != "list_splat")
                    .map(deeper)
                    .collect(),
            ),
            "tuple" | "expression_list" => {
                Val::Tuple(named(node).into_iter().map(deeper).collect())
            }
            "dictionary" => Val::Holds(
                named(node)
                    .into_iter()
                    .filter_map(|pair| pair.child_by_field_name("value"))
                    .map(deeper)
                    .collect(),
            ),
            // Its names are out of scope by now: what it holds is worked out from the
            // body where that is a call of something else (`[Order(r) for r in rows]`).
            "list_comprehension" | "set_comprehension" | "generator_expression" => {
                return self.comprehension_value(node, depth);
            }
            "dictionary_comprehension" => {
                let value = node
                    .child_by_field_name("body")
                    .and_then(|pair| pair.child_by_field_name("value"));
                Val::Holds(value.map(deeper).into_iter().collect())
            }
            "lambda" => match self.lambda_units.get(&node.id()) {
                Some(&unit) => Val::Function(unit),
                None => return unknown(),
            },
            _ => return unknown(),
        };
        Rc::new(val)
    }

    fn comprehension_value(&self, node: Node<'t>, depth: usize) -> Rc<Val> {
        let Some(body) = node.child_by_field_name("body") else {
            return Rc::new(Val::Unknown);
        };
        // `[x for x in xs if ..]` holds what `xs` does.
        let clause = named(node)
            .into_iter()
            .find(|c| c.kind() == "for_in_clause");
        if let Some(clause) = clause
            && let (Some(left), Some(right)) = (
                clause.child_by_field_name("left"),
                clause.child_by_field_name("right"),
            )
            && self.text(left) == self.text(body)
        {
            let over = self.value_at(right, depth + 1);
            return Rc::new(Val::Holds(vec![Rc::new(Val::Elem(over))]));
        }
        Rc::new(Val::Holds(vec![self.value_at(body, depth + 1)]))
    }

    fn call_value(&self, node: Node<'t>, depth: usize) -> Rc<Val> {
        let Some(function) = node.child_by_field_name("function") else {
            return Rc::new(Val::Unknown);
        };
        let name = last_name(function, self.file.source);
        let given = positional(node);
        let first = || {
            given
                .first()
                .map_or_else(|| Rc::new(Val::Unknown), |n| self.value_at(*n, depth + 1))
        };
        if function.kind() == "identifier" && !self.locals.contains_key(name) {
            match name {
                "super" => {
                    return Rc::new(self.class.map_or(Val::Unknown, Val::Super));
                }
                "list" | "tuple" | "set" | "frozenset" | "sorted" | "reversed" | "iter"
                | "deepcopy" | "copy" | "replace" => return first(),
                "filter" => {
                    return given
                        .get(1)
                        .map_or_else(|| Rc::new(Val::Unknown), |n| self.value_at(*n, depth + 1));
                }
                "next" | "min" | "max" if !given.is_empty() => {
                    return Rc::new(Val::Elem(first()));
                }
                "enumerate" => {
                    let item = Rc::new(Val::Elem(first()));
                    let pair = Val::Tuple(vec![Rc::new(Val::Unknown), item]);
                    return Rc::new(Val::Holds(vec![Rc::new(pair)]));
                }
                "zip" => {
                    let each = given
                        .iter()
                        .map(|n| Rc::new(Val::Elem(self.value_at(*n, depth + 1))))
                        .collect();
                    return Rc::new(Val::Holds(vec![Rc::new(Val::Tuple(each))]));
                }
                _ => {}
            }
        }
        match name {
            "partial" => return first(),
            "cast" => {
                if let Some(ty) = given.first() {
                    return Rc::new(Val::Typed(self.annotation(*ty)));
                }
            }
            "TypeVar" => {
                let bound = keyword(node, "bound", self.file.source);
                return Rc::new(bound.map_or(Val::Unknown, |b| Val::Bounded(self.annotation(b))));
            }
            _ => {}
        }
        Rc::new(Val::Call(self.value_at(function, depth + 1)))
    }

    /// What an annotation names.
    pub(super) fn annotation(&self, node: Node<'t>) -> Rc<Ann> {
        self.annotation_in(node, self.file.source, 0)
    }

    /// `source` is the file's, or what a quoted annotation says.
    fn annotation_in(&self, node: Node<'_>, source: &[u8], depth: usize) -> Rc<Ann> {
        let nothing = || Rc::new(Ann::Nothing);
        if depth > 32 {
            return nothing();
        }
        let inner = |n: Node<'_>| self.annotation_in(n, source, depth + 1);
        match node.kind() {
            "type" | "parenthesized_expression" => node.named_child(0).map_or_else(nothing, inner),
            "identifier" | "attribute" => {
                let name = text(node, source);
                match (name, self.class) {
                    ("Self" | "typing.Self" | "typing_extensions.Self", Some(class)) => {
                        // An instance of the class, as `self` is.
                        let this = Val::This {
                            class,
                            instance: false,
                        };
                        Rc::new(Ann::Is(Rc::new(this)))
                    }
                    _ => Rc::new(Ann::Is(self.type_name(node, source))),
                }
            }
            "string" => match string_value(node, source) {
                Some(quoted) => self.quoted(&quoted, depth),
                None => nothing(),
            },
            "tuple" | "union_type" => {
                Rc::new(Ann::Any(named(node).into_iter().map(inner).collect()))
            }
            "binary_operator" => {
                let sides = [
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ];
                Rc::new(Ann::Any(sides.into_iter().flatten().map(inner).collect()))
            }
            "subscript" => {
                let Some(base) = node.child_by_field_name("value") else {
                    return nothing();
                };
                let mut cursor = node.walk();
                let args: Vec<Node<'_>> = node
                    .children_by_field_name("subscript", &mut cursor)
                    .filter(Node::is_named)
                    .collect();
                self.generic(base, &args, source, depth)
            }
            "generic_type" => {
                let parts = named(node);
                let [base, list] = parts.as_slice() else {
                    return nothing();
                };
                self.generic(*base, &named(*list), source, depth)
            }
            _ => nothing(),
        }
    }

    fn generic(&self, base: Node<'_>, args: &[Node<'_>], source: &[u8], depth: usize) -> Rc<Ann> {
        let name = last_name(base, source).to_owned();
        if name == "Literal" {
            return Rc::new(Ann::Nothing);
        }
        Rc::new(Ann::Generic {
            name,
            base: self.type_name(base, source),
            args: args
                .iter()
                .map(|a| self.annotation_in(*a, source, depth + 1))
                .collect(),
        })
    }

    /// A name or dotted path, looked up like any other value.
    fn type_name(&self, node: Node<'_>, source: &[u8]) -> Rc<Val> {
        match node.kind() {
            "identifier" => self.name(text(node, source)),
            "attribute" => {
                let (Some(object), Some(name)) = (
                    node.child_by_field_name("object"),
                    node.child_by_field_name("attribute"),
                ) else {
                    return Rc::new(Val::Unknown);
                };
                let object = self.type_name(object, source);
                Rc::new(Val::Attr(object, text(name, source).to_owned()))
            }
            _ => Rc::new(Val::Unknown),
        }
    }

    /// `"Store"`, an annotation in quotes.
    fn quoted(&self, quoted: &str, depth: usize) -> Rc<Ann> {
        let mut parser = tree_sitter::Parser::new();
        let parsed = parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .ok()
            .and_then(|()| parser.parse(quoted, None));
        parsed
            .and_then(|tree| {
                let expression = tree.root_node().named_child(0)?.named_child(0)?;
                Some(self.annotation_in(expression, quoted.as_bytes(), depth + 1))
            })
            .unwrap_or_else(|| Rc::new(Ann::Nothing))
    }
}
