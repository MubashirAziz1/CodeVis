//! Content hashes over a unit's own tokens, insensitive to formatting, comments and
//! docstrings. Indentation is not a token, yet it is what tells `if a: b(); c()` from
//! `if a: b()` followed by `c()`, so where each block opens and closes is hashed too.

use codeviz_ir::ContentHash;
use tree_sitter::Node;

use crate::syntax::docstring_node;

pub(crate) const ALGORITHM: &str = "codeviz-tokens-python-blake3";

pub(crate) fn content_hash(node: Node<'_>, source: &[u8]) -> ContentHash {
    enum Visit<'t> {
        Node(Node<'t>),
        Close,
    }
    let docstring = node
        .child_by_field_name("body")
        .and_then(docstring_node)
        .map(|n| n.id());
    let mut hasher = blake3::Hasher::new();
    let mut stack = vec![Visit::Node(node)];
    while let Some(visit) = stack.pop() {
        let Visit::Node(current) = visit else {
            hasher.update(b"\x02");
            continue;
        };
        if current.kind() == "comment" || Some(current.id()) == docstring {
            continue;
        }
        // The text of a string sits between its escapes, in no leaf of its own.
        let plain_string = current.kind() == "string_content";
        if current.child_count() == 0 || plain_string {
            if let Some(token) = source.get(current.start_byte()..current.end_byte()) {
                hasher.update(token);
                hasher.update(b" ");
            }
            continue;
        }
        if current.kind() == "block" {
            hasher.update(b"\x01");
            stack.push(Visit::Close);
        }
        let mut cursor = current.walk();
        let children: Vec<Node<'_>> = current.children(&mut cursor).collect();
        stack.extend(children.into_iter().rev().map(Visit::Node));
    }
    ContentHash {
        algo: ALGORITHM.to_owned(),
        value: hasher.finalize().to_hex().to_string(),
    }
}
