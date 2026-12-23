//! Library boundary for Elephant CLI configuration, manifest loading, and handler lookup.

pub type Fail = Box<dyn std::error::Error + Send + Sync>;

pub mod diag;
pub mod manifest;
pub mod scripts;
