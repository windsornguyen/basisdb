import Aeneas

open Aeneas Aeneas.Std Result ControlFlow Error

/-- Proof model for Rust's ordered set. Log freshness does not inspect it. -/
@[rust_type "alloc::collections::btree::set::BTreeSet"]
abbrev alloc.collections.btree.set.BTreeSet (T : Type) (_A : Type) := List T
