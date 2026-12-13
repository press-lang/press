//! Parser and evaluator tests, split by concern:
//! `parse` (syntax), `eval` (evaluation), `truthy` (truthiness),
//! `foreign` (shim calls), `misc` (operators and builtins).

mod eval;
mod foreign;
mod helpers;
mod misc;
mod parse;
mod truthy;
