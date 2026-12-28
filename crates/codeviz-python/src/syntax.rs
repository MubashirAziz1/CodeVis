//! Small tree-sitter helpers shared by the extraction passes.

use codeviz_ir::{Location, Range};
use tree_sitter::Node;

pub(crate) fn text<'s>(node: Node<'_>, source: &'s [u8]) -> &'s str {
    node.utf8_text(source).unwrap_or_default()
}

/// A node's named children, comments left out.
pub(crate) fn named(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|c| !c.is_extra() && c.kind() != "comment")
        .collect()
}

/// A node's children under `field`, of which there may be several.
pub(crate) fn fields<'t>(node: Node<'t>, field: &str) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    node.children_by_field_name(field, &mut cursor)
        .filter(|c| c.is_named() && c.kind() != "comment")
        .collect()
}

pub(crate) fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    named(node).into_iter().find(|c| c.kind() == kind)
}

pub(crate) fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Collapses whitespace and truncates, for guard and arm labels.
pub(crate) fn label(node: Node<'_>, source: &[u8]) -> String {
    const MAX: usize = 80;
    let collapsed = collapse(text(node, source));
    match collapsed.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &collapsed[..cut]),
        None => collapsed,
    }
}

pub(crate) fn location(uri: &str, node: Node<'_>) -> Location {
    let (start, end) = (node.start_position(), node.end_position());
    let to_u32 = |value: usize| u32::try_from(value + 1).unwrap_or(u32::MAX);
    Location {
        uri: uri.to_owned(),
        range: Some(Range {
            start_line: to_u32(start.row),
            start_col: to_u32(start.column),
            end_line: to_u32(end.row),
            end_col: to_u32(end.column),
        }),
    }
}

/// Where `node` starts: its zero-based line and byte column.
pub(crate) fn start(node: Node<'_>) -> (u32, u32) {
    let point = node.start_position();
    let to_u32 = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
    (to_u32(point.row), to_u32(point.column))
}

/// `a.b.c` → its names. `None` for anything that is not names joined by dots.
pub(crate) fn dotted<'s>(node: Node<'_>, source: &'s [u8]) -> Option<Vec<&'s str>> {
    match node.kind() {
        "identifier" => Some(vec![text(node, source)]),
        "dotted_name" => Some(named(node).into_iter().map(|n| text(n, source)).collect()),
        "attribute" => {
            let mut names = dotted(node.child_by_field_name("object")?, source)?;
            names.push(text(node.child_by_field_name("attribute")?, source));
            Some(names)
        }
        _ => None,
    }
}

/// The last name of a callee: `f`, or the `m` of `x.m`.
pub(crate) fn last_name<'s>(node: Node<'_>, source: &'s [u8]) -> &'s str {
    match node.kind() {
        "identifier" => text(node, source),
        "attribute" => node
            .child_by_field_name("attribute")
            .map_or("", |n| text(n, source)),
        "parenthesized_expression" => node
            .named_child(0)
            .map_or("", |inner| last_name(inner, source)),
        _ => "",
    }
}

/// The identifier that names what a call invokes: `f`, or the `m` of `x.m`.
pub(crate) fn name_node(node: Node<'_>) -> Option<Node<'_>> {
    match node.kind() {
        "identifier" => Some(node),
        "attribute" => node.child_by_field_name("attribute"),
        "parenthesized_expression" => name_node(node.named_child(0)?),
        _ => None,
    }
}

/// What is inside a call's parentheses.
pub(crate) fn arguments(call: Node<'_>) -> Vec<Node<'_>> {
    match call.child_by_field_name("arguments") {
        // `f(x for x in xs)`: the generator is the one argument.
        Some(list) if list.kind() == "generator_expression" => vec![list],
        Some(list) => named(list),
        None => Vec::new(),
    }
}

/// The value given to keyword `name` in a call.
pub(crate) fn keyword<'t>(call: Node<'t>, name: &str, source: &[u8]) -> Option<Node<'t>> {
    arguments(call).into_iter().find_map(|argument| {
        let is_it = argument.kind() == "keyword_argument"
            && argument
                .child_by_field_name("name")
                .is_some_and(|n| text(n, source) == name);
        is_it
            .then(|| argument.child_by_field_name("value"))
            .flatten()
    })
}

/// A call's arguments given by position.
pub(crate) fn positional(call: Node<'_>) -> Vec<Node<'_>> {
    arguments(call)
        .into_iter()
        .take_while(|a| !matches!(a.kind(), "list_splat" | "dictionary_splat"))
        .filter(|a| a.kind() != "keyword_argument")
        .collect()
}

/// What a plain string literal says: `None` for an f-string with something in it.
pub(crate) fn string_value(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "string" => {
            let mut out = String::new();
            for part in named(node) {
                match part.kind() {
                    "string_content" => out.push_str(text(part, source)),
                    "interpolation" => return None,
                    _ => {}
                }
            }
            Some(out)
        }
        "concatenated_string" => named(node)
            .into_iter()
            .map(|part| string_value(part, source))
            .collect(),
        "parenthesized_expression" => string_value(node.named_child(0)?, source),
        _ => None,
    }
}

/// The string statement a body starts with.
pub(crate) fn docstring_node(body: Node<'_>) -> Option<Node<'_>> {
    let first = named(body).into_iter().next()?;
    let inner = first.named_child(0)?;
    (first.kind() == "expression_statement"
        && matches!(inner.kind(), "string" | "concatenated_string"))
    .then_some(first)
}

pub(crate) fn docstring(body: Node<'_>, source: &[u8]) -> Option<String> {
    let value = string_value(docstring_node(body)?.named_child(0)?, source)?;
    let doc = collapse(&value);
    (!doc.is_empty()).then_some(doc)
}
