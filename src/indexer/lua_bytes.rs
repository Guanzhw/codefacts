//! Lua string values are byte sequences. Preserve their exact offsets and
//! hashes, without interpreting an encoding or treating bad source as text.
use super::CodeParser;
use crate::types::Language;
use streaming_iterator::StreamingIterator as _;
use tree_sitter::{Parser, QueryCursor, Tree};

/// Only the exceptional non-UTF-8 path pays for this additional validation.
/// Bytes are allowed in literal or comment contents, never in an identity
/// capture (including dotted calls and literal require specifiers).
pub(super) fn parse(bytes: &[u8]) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_lua::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(bytes, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }

    let mut offset = 0;
    let mut checked_until = 0;
    for chunk in bytes.utf8_chunks() {
        offset += chunk.valid().len();
        let start = offset;
        offset += chunk.invalid().len();
        if start == offset || offset <= checked_until {
            continue;
        }
        let token = root.descendant_for_byte_range(start, offset)?;
        match (token.kind(), token.parent()?.kind()) {
            ("string_content", "string") | ("comment_content", "comment") => {}
            _ => return None,
        }
        checked_until = token.end_byte();
    }

    let query = CodeParser::cached_query(Language::Lua).ok()?;
    let mut cursor = QueryCursor::new();
    {
        let mut matches = cursor.matches(&query, root, bytes);
        while let Some(m) = matches.next() {
            for c in m.captures {
                if query.capture_names()[c.index as usize] == "name" {
                    c.node.utf8_text(bytes).ok()?;
                }
            }
        }
    }
    (!cursor.did_exceed_match_limit()).then_some(tree)
}
