//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Rebuilding a document's JSON text from its leaves.
//!
//! A leaf is a path and a typed scalar, or an array, as the shredder stores
//! them. The reference interpreter takes leaves from the parsed document and
//! the executor from a row's columns; both write them here, so the two agree
//! on every byte. The text is compact, with object keys sorted, because a
//! segment keeps no key order.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::plan::Scalar;

/// One leaf value. A number is `Int` when it fits `i64`, as the shredder
/// types it.
pub(crate) enum Leaf<'a> {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(&'a str),
    Array(Value),
}

enum Node<'a> {
    Leaf(Leaf<'a>),
    Object(BTreeMap<String, Node<'a>>),
}

/// Builds the JSON text of the leaves, each given by its path below the
/// value being rebuilt. `Null` when there are none. A leaf with the empty
/// path is the whole value.
pub(crate) fn build<'a, P: AsRef<[String]>>(
    leaves: impl IntoIterator<Item = (P, Leaf<'a>)>,
) -> Scalar {
    let mut root = Node::Object(BTreeMap::new());
    let mut empty = true;
    for (path, leaf) in leaves {
        empty = false;
        match path.as_ref() {
            [] => root = Node::Leaf(leaf),
            path => insert(&mut root, path, leaf),
        }
    }
    if empty {
        return Scalar::Null;
    }
    let mut text = String::new();
    write(&root, &mut text);
    Scalar::Str(text)
}

/// A row has one value per path, so a path never runs through a leaf.
fn insert<'a>(node: &mut Node<'a>, path: &[String], leaf: Leaf<'a>) {
    let Node::Object(children) = node else { return };
    match path {
        [] => {}
        [key] => {
            children.insert(key.clone(), Node::Leaf(leaf));
        }
        [key, rest @ ..] => {
            let child =
                children.entry(key.clone()).or_insert_with(|| Node::Object(BTreeMap::new()));
            insert(child, rest, leaf);
        }
    }
}

fn write(node: &Node<'_>, text: &mut String) {
    match node {
        Node::Leaf(Leaf::Bool(value)) => text.push_str(if *value { "true" } else { "false" }),
        Node::Leaf(Leaf::Int(value)) => text.push_str(&value.to_string()),
        Node::Leaf(Leaf::Float(value)) => text.push_str(&Value::from(*value).to_string()),
        Node::Leaf(Leaf::Str(value)) => text.push_str(&Value::from(*value).to_string()),
        Node::Leaf(Leaf::Array(value)) => text.push_str(&value.to_string()),
        Node::Object(children) => {
            text.push('{');
            for (index, (key, child)) in children.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                text.push_str(&Value::from(key.as_str()).to_string());
                text.push(':');
                write(child, text);
            }
            text.push('}');
        }
    }
}

/// The leaves of a parsed value, with paths relative to it. JSON nulls and
/// empty objects have none.
pub(crate) fn leaves(value: &Value) -> Vec<(Vec<String>, Leaf<'_>)> {
    let mut leaves = Vec::new();
    collect(value, &mut Vec::new(), &mut leaves);
    leaves
}

fn collect<'a>(
    value: &'a Value,
    path: &mut Vec<String>,
    leaves: &mut Vec<(Vec<String>, Leaf<'a>)>,
) {
    let leaf = match value {
        Value::Null => return,
        Value::Object(object) => {
            for (key, child) in object {
                path.push(key.clone());
                collect(child, path, leaves);
                path.pop();
            }
            return;
        }
        Value::Bool(value) => Leaf::Bool(*value),
        Value::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(value), _) => Leaf::Int(value),
            (None, Some(value)) => Leaf::Float(value),
            (None, None) => return,
        },
        Value::String(value) => Leaf::Str(value),
        Value::Array(_) => Leaf::Array(value.clone()),
    };
    leaves.push((path.clone(), leaf));
}
