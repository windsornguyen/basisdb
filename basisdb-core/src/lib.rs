//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Shared infrastructure used across BasisDB crates.

pub mod diagnostics;
pub mod fs;
pub mod strings;
pub mod sync;

pub use diagnostics::install_diagnostics;
pub use strings::SharedString;
