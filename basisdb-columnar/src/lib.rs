//! Columnar storage and execution for schemaless JSON.
//!
//! Documents arrive with no declared schema. A [`plan::Plan`] reads them by
//! path, and [`reference::execute`] defines what every plan means.

pub mod jsonbench;
mod output;
pub mod plan;
pub mod reference;
