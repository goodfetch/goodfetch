//! Iterative ordered-JSON parser and masked emitter for [`super::Masks::json_text`].
//!
//! Stores JSON nodes in a flat heap arena and walks them with explicit frame
//! stacks so deeply nested documents neither overflow small thread stacks
//! (for example 2 MiB `aarch64` debug stacks) nor recurse on [`Drop`] (issue 2394).

use std::borrow::Cow;

use indexmap::IndexMap;
use serde_json::Value;

use super::{Automaton, utf8};

/// Flat-arena representation of a parsed JSON document preserving each object's
/// member order (keeping the first member's place with the later value on
/// duplicate names).
pub(super) struct OrderedArena {
    nodes: Vec<OrderedNode>,
    root: usize,
}

impl OrderedArena {
    pub(super) fn parse(input: &str) -> Option<Self> {
        let (nodes, root) = parse_ordered_arena(input)?;
        Some(Self { nodes, root })
    }

    pub(super) fn emit(&self, automaton: Option<&Automaton>, capacity_hint: usize) -> String {
        emit_ordered_arena(&self.nodes, self.root, automaton, capacity_hint)
    }
}

enum OrderedNode {
    Scalar(Value),
    String(String),
    Array(Vec<usize>),
    Object(IndexMap<String, usize>),
}

enum ParseFrame {
    Array(Vec<usize>),
    Object {
        entries: IndexMap<String, usize>,
        key: Option<String>,
    },
}

enum ParsedStep {
    Node(usize),
    Descend,
}

fn skip_json_ws(bytes: &[u8], pos: &mut usize) {
    while let Some(&byte) = bytes.get(*pos) {
        if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
            *pos += 1;
        } else {
            break;
        }
    }
}

fn scan_json_string(input: &str, pos: &mut usize) -> Option<String> {
    let bytes = input.as_bytes();
    if bytes.get(*pos) != Some(&b'"') {
        return None;
    }
    let start = *pos;
    *pos += 1;
    while let Some(&byte) = bytes.get(*pos) {
        *pos += 1;
        if byte == b'\\' {
            if *pos >= bytes.len() {
                return None;
            }
            *pos += 1;
        } else if byte == b'"' {
            return serde_json::from_str(input.get(start..*pos)?).ok();
        }
    }
    None
}

fn scan_json_scalar(input: &str, pos: &mut usize) -> Option<Value> {
    let bytes = input.as_bytes();
    let start = *pos;
    while let Some(&byte) = bytes.get(*pos) {
        if matches!(
            byte,
            b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b':'
        ) {
            break;
        }
        *pos += 1;
    }
    if *pos == start {
        return None;
    }
    serde_json::from_str(input.get(start..*pos)?).ok()
}

fn scan_object_key(input: &str, pos: &mut usize) -> Option<String> {
    let bytes = input.as_bytes();
    let key = scan_json_string(input, pos)?;
    skip_json_ws(bytes, pos);
    if bytes.get(*pos) != Some(&b':') {
        return None;
    }
    *pos += 1;
    Some(key)
}

fn parse_next_node(
    input: &str,
    pos: &mut usize,
    arena: &mut Vec<OrderedNode>,
    frames: &mut Vec<ParseFrame>,
) -> Option<ParsedStep> {
    let bytes = input.as_bytes();
    skip_json_ws(bytes, pos);
    let node = match *bytes.get(*pos)? {
        b'[' => {
            *pos += 1;
            skip_json_ws(bytes, pos);
            if bytes.get(*pos) == Some(&b']') {
                *pos += 1;
                OrderedNode::Array(Vec::new())
            } else {
                frames.push(ParseFrame::Array(Vec::new()));
                return Some(ParsedStep::Descend);
            }
        }
        b'{' => {
            *pos += 1;
            skip_json_ws(bytes, pos);
            if bytes.get(*pos) == Some(&b'}') {
                *pos += 1;
                OrderedNode::Object(IndexMap::new())
            } else {
                let key = scan_object_key(input, pos)?;
                frames.push(ParseFrame::Object {
                    entries: IndexMap::new(),
                    key: Some(key),
                });
                return Some(ParsedStep::Descend);
            }
        }
        b'"' => OrderedNode::String(scan_json_string(input, pos)?),
        _ => OrderedNode::Scalar(scan_json_scalar(input, pos)?),
    };
    let idx = arena.len();
    arena.push(node);
    Some(ParsedStep::Node(idx))
}

fn parse_ordered_arena(input: &str) -> Option<(Vec<OrderedNode>, usize)> {
    let bytes = input.as_bytes();
    let mut pos = 0;
    let mut arena = Vec::new();
    let mut frames: Vec<ParseFrame> = Vec::new();

    loop {
        let ParsedStep::Node(mut completed) =
            parse_next_node(input, &mut pos, &mut arena, &mut frames)?
        else {
            continue;
        };

        loop {
            match frames.last_mut() {
                None => {
                    skip_json_ws(bytes, &mut pos);
                    return (pos == bytes.len()).then_some((arena, completed));
                }
                Some(ParseFrame::Array(items)) => {
                    items.push(completed);
                    skip_json_ws(bytes, &mut pos);
                    match *bytes.get(pos)? {
                        b',' => {
                            pos += 1;
                            break;
                        }
                        b']' => {
                            pos += 1;
                            let Some(ParseFrame::Array(items)) = frames.pop() else {
                                unreachable!("invariant: top frame is Array");
                            };
                            completed = arena.len();
                            arena.push(OrderedNode::Array(items));
                        }
                        _ => return None,
                    }
                }
                Some(ParseFrame::Object { entries, key }) => {
                    let name = key.take()?;
                    entries.insert(name, completed);
                    skip_json_ws(bytes, &mut pos);
                    match *bytes.get(pos)? {
                        b',' => {
                            pos += 1;
                            skip_json_ws(bytes, &mut pos);
                            *key = Some(scan_object_key(input, &mut pos)?);
                            break;
                        }
                        b'}' => {
                            pos += 1;
                            let Some(ParseFrame::Object { entries, .. }) = frames.pop() else {
                                unreachable!("invariant: top frame is Object");
                            };
                            completed = arena.len();
                            arena.push(OrderedNode::Object(entries));
                        }
                        _ => return None,
                    }
                }
            }
        }
    }
}

enum EmitFrame<'a> {
    Array {
        items: &'a [usize],
        next: usize,
    },
    Object {
        entries: Vec<(Cow<'a, str>, usize)>,
        next: usize,
    },
}

fn mask_text<'t>(text: &'t str, automaton: Option<&Automaton>) -> Cow<'t, str> {
    match automaton {
        None => Cow::Borrowed(text),
        Some(automaton) => utf8(automaton.replace(text.as_bytes()), text),
    }
}

fn emit_ordered_node<'a>(
    idx: usize,
    arena: &'a [OrderedNode],
    automaton: Option<&Automaton>,
    out: &mut Vec<u8>,
    stack: &mut Vec<EmitFrame<'a>>,
) {
    match &arena[idx] {
        OrderedNode::Scalar(scalar) => {
            serde_json::to_writer(&mut *out, scalar).expect("invariant: a JSON value encodes");
        }
        OrderedNode::String(text) => {
            let masked = mask_text(text, automaton);
            serde_json::to_writer(&mut *out, masked.as_ref())
                .expect("invariant: a JSON value encodes");
        }
        OrderedNode::Array(items) => {
            out.push(b'[');
            if items.is_empty() {
                out.push(b']');
            } else {
                stack.push(EmitFrame::Array { items, next: 0 });
            }
        }
        OrderedNode::Object(members) => {
            out.push(b'{');
            if members.is_empty() {
                out.push(b'}');
            } else {
                let entries = if automaton.is_some() {
                    let mut named: IndexMap<Cow<'a, str>, usize> =
                        IndexMap::with_capacity(members.len());
                    for (name, &member) in members {
                        named.insert(mask_text(name, automaton), member);
                    }
                    named.into_iter().collect()
                } else {
                    members
                        .iter()
                        .map(|(name, &member)| (Cow::Borrowed(name.as_str()), member))
                        .collect()
                };
                stack.push(EmitFrame::Object { entries, next: 0 });
            }
        }
    }
}

fn emit_ordered_arena(
    arena: &[OrderedNode],
    root: usize,
    automaton: Option<&Automaton>,
    capacity_hint: usize,
) -> String {
    let mut out = Vec::with_capacity(capacity_hint);
    let mut stack = Vec::new();
    emit_ordered_node(root, arena, automaton, &mut out, &mut stack);
    while let Some(frame) = stack.last_mut() {
        match frame {
            EmitFrame::Array { items, next } => {
                if *next == items.len() {
                    out.push(b']');
                    stack.pop();
                } else {
                    if *next > 0 {
                        out.push(b',');
                    }
                    let child = items[*next];
                    *next += 1;
                    emit_ordered_node(child, arena, automaton, &mut out, &mut stack);
                }
            }
            EmitFrame::Object { entries, next } => {
                if *next == entries.len() {
                    out.push(b'}');
                    stack.pop();
                } else {
                    if *next > 0 {
                        out.push(b',');
                    }
                    let child = entries[*next].1;
                    serde_json::to_writer(&mut out, entries[*next].0.as_ref())
                        .expect("invariant: a JSON value encodes");
                    out.push(b':');
                    *next += 1;
                    emit_ordered_node(child, arena, automaton, &mut out, &mut stack);
                }
            }
        }
    }
    String::from_utf8(out).expect("invariant: serde_json writes UTF-8")
}
