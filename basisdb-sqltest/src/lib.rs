//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Differential SQL checks: one generated statement stream runs on BasisDB
//! and on an oracle, SQLite or Postgres, and every outcome must agree.

pub mod engine;
pub mod exec;
pub mod generate;
pub mod slt;

use engine::{Engine, Outcome, agree};
use generate::{Kind, Schema, Source};

/// The first statement on which the target and the oracle disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub statement: String,
    pub target: Outcome,
    pub oracle: Outcome,
}

/// What an agreeing run covered, so a run that checks nothing shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Tally {
    pub queries: usize,
    pub rows_returned: usize,
    pub rows_written: u64,
    pub refused: usize,
}

impl Tally {
    fn count(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Rows(rows) => {
                self.queries += 1;
                self.rows_returned += rows.len();
            }
            Outcome::Affected(n) => self.rows_written += n,
            Outcome::Failed(_) => self.refused += 1,
            Outcome::Done | Outcome::Ambiguous(_) => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Agree {
        steps: usize,
        tally: Tally,
    },
    Differ {
        steps: usize,
        mismatch: Mismatch,
    },
    /// An engine could not say what a statement did, so the run stopped.
    Inconclusive {
        steps: usize,
        reason: String,
    },
}

/// Runs `steps` generated statements on both engines, over tables named
/// from `prefix`.
pub fn check(
    target: &mut dyn Engine,
    oracle: &mut dyn Engine,
    src: &mut impl Source,
    prefix: &str,
    steps: usize,
) -> Verdict {
    let mut schema = Schema::new(prefix);
    let mut tally = Tally::default();
    for step in 0..steps {
        let stmt = schema.statement(src);
        let (got, want) = (target.run(&stmt), oracle.run(&stmt));
        for outcome in [&got, &want] {
            if let Outcome::Ambiguous(reason) = outcome {
                return Verdict::Inconclusive { steps: step, reason: reason.clone() };
            }
        }
        let ordered = matches!(stmt.kind, Kind::Query { ordered: true, .. });
        if !agree(&got, &want, ordered) {
            let mismatch = Mismatch { statement: stmt.postgres, target: got, oracle: want };
            return Verdict::Differ { steps: step, mismatch };
        }
        tally.count(&want);
        if !matches!(want, Outcome::Failed(_)) {
            schema.apply(&stmt);
        }
    }
    Verdict::Agree { steps, tally }
}
