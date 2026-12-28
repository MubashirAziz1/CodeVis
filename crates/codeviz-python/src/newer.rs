//! Python newer than the grammar this parses with, put in words it knows.
//!
//! Each rewrite keeps every byte where it was, since call sites are told apart, and
//! asked about, by where they are written.

use tree_sitter::Node;

/// `source` with what the grammar lacks replaced, if there is any: `lazy import x`
/// (3.15) means `import x` here, and `t"{x}"` (3.14) evaluates what `f"{x}"` does.
pub(crate) fn in_older_words(source: &[u8], root: Node<'_>) -> Option<Vec<u8>> {
    let mut known = source.to_vec();
    let mut start = 0;
    for line in source.split_inclusive(|byte| *byte == b'\n') {
        let indent = line.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let statement = line.get(indent..).unwrap_or_default();
        if let Some(import) = statement.strip_prefix(b"lazy ")
            && (import.starts_with(b"import ") || import.starts_with(b"from "))
        {
            // The names move to where `lazy` was, and the space goes after them, unless
            // the statement goes on below: `lazy from x import (`.
            let text = import.trim_ascii_end();
            let from = start + indent;
            known[from..from + text.len()].copy_from_slice(text);
            known[from + text.len()..from + text.len() + 5].fill(b' ');
        }
        start += line.len();
    }
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if !node.has_error() && !node.is_error() && node.kind() != "identifier" {
            continue;
        }
        let end = node.end_byte();
        let prefix = source.get(node.start_byte()..end).unwrap_or_default();
        let is_template = node.kind() == "identifier"
            && matches!(
                prefix,
                b"t" | b"T" | b"rt" | b"tr" | b"rT" | b"Rt" | b"RT" | b"tR" | b"Tr" | b"TR"
            )
            && matches!(source.get(end), Some(b'"' | b'\''));
        if is_template && let Some(at) = prefix.iter().position(|b| matches!(b, b't' | b'T')) {
            known[node.start_byte() + at] = b'f';
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    (known != source).then_some(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_syntax_parses_and_keeps_its_place() {
        let source = "lazy import json\nif x:\n    lazy from a import (b,\n        c)  # it\n\
                      y = t\"{f(1)}\" + rt'{g()}'\ntry:\n    f()\nexcept A, B:\n    pass\n\
                      print('t', \"a t\")\n";
        let mut parser = tree_sitter::Parser::new();
        assert!(
            parser
                .set_language(&tree_sitter_python::LANGUAGE.into())
                .is_ok()
        );
        let parse = |parser: &mut tree_sitter::Parser, text: &[u8]| parser.parse(text, None);
        let Some(tree) = parse(&mut parser, source.as_bytes()) else {
            panic!("no tree");
        };
        assert!(tree.root_node().has_error(), "the grammar knows it now");
        let known = in_older_words(source.as_bytes(), tree.root_node()).unwrap_or_default();
        let text = String::from_utf8_lossy(&known);
        assert_eq!(text.len(), source.len());
        assert_eq!(text.find("f(1)"), source.find("f(1)"));
        assert!(text.ends_with("print('t', \"a t\")\n"), "{text}");
        let tree = parse(&mut parser, &known);
        let sexp = tree.map(|t| t.root_node().to_sexp()).unwrap_or_default();
        assert!(!sexp.contains("ERROR"), "{text}\n{sexp}");
    }
}
