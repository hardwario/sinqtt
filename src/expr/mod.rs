//! Arithmetic expressions for computed fields.
//!
//! A field spec that starts with `=` is an expression, for example
//! `= 32 + ($.payload * 9 / 5)`. JSONPath references act as variables.

mod evaluator;
mod parser;

pub use evaluator::{Expression, evaluate_expression};
