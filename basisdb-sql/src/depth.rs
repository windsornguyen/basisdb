//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Bounds how deep a statement's syntax tree can nest, from its tokens alone.
//!
//! The parser builds an operator chain such as `1 + 1 + ... + 1` or a run of
//! `UNION`s in a loop, so its own recursion limit does not see the chain. The
//! tree it builds nests once per link, and every pass over the tree recurses
//! once per level: binding, display and drop. A long enough chain overflows
//! the worker's stack and aborts the process, so the bound is checked before
//! the tree exists.

use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// The most tokens [`depth`] allows. Each level of the syntax tree holds at
/// least one token, so this also bounds the tree's depth. Binding a tree this
/// deep uses a fraction of a 2 MiB worker stack.
pub const MAX_DEPTH: usize = 1000;

/// The tokens of one bracket group, split into comma-separated parts.
#[derive(Default)]
struct Group {
    /// Tokens in the current part.
    part: usize,
    /// The deepest bracket group closed in the current part.
    inner: usize,
    /// The deepest finished part.
    deepest: usize,
    /// Set operations, which chain whole queries across commas.
    chained: usize,
}

impl Group {
    fn depth(&self) -> usize {
        self.deepest.max(self.part + self.inner) + self.chained
    }

    fn split(&mut self) {
        self.deepest = self.deepest.max(self.part + self.inner);
        self.part = 0;
        self.inner = 0;
    }
}

/// An upper bound on how deep the syntax tree of `tokens` nests: the most
/// tokens on a path from a statement's start into its innermost bracket.
/// A comma separates siblings, which share their parent's depth.
pub(crate) fn depth(tokens: &[TokenWithSpan]) -> usize {
    let mut deepest = 0;
    let mut top = Group::default();
    let mut open: Vec<Group> = Vec::new();
    for token in tokens {
        match &token.token {
            Token::Whitespace(_) => {}
            Token::LParen | Token::LBracket | Token::LBrace => {
                top.part += 1;
                open.push(std::mem::take(&mut top));
            }
            Token::RParen | Token::RBracket | Token::RBrace => match open.pop() {
                Some(mut outer) => {
                    outer.inner = outer.inner.max(top.depth());
                    top = outer;
                }
                None => top.part += 1,
            },
            Token::SemiColon if open.is_empty() => {
                deepest = deepest.max(top.depth());
                top = Group::default();
            }
            Token::Comma | Token::SemiColon => top.split(),
            Token::Word(word)
                if matches!(
                    word.keyword,
                    Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT | Keyword::MINUS
                ) =>
            {
                top.part += 1;
                top.chained += 1;
            }
            _ => top.part += 1,
        }
    }
    while let Some(mut outer) = open.pop() {
        outer.inner = outer.inner.max(top.depth());
        top = outer;
    }
    deepest.max(top.depth())
}
