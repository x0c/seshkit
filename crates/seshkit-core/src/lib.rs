//! Pure-Rust core library for SeshKit.
//!
//! Owns normalized envelopes, time bounds, safe atomic output, windowed stats
//! aggregation, runtime/command descriptors, and (across subsequent milestones)
//! all seven runtime parsers and CLI command engines.

pub mod activity;
pub mod atif;
pub mod commands;
pub mod describe;
pub mod envelope;
pub mod errors;
pub mod jsonl;
pub mod liveness;
pub mod loops;
pub mod mcp;
pub mod models;
pub mod opencode_list;
pub mod parsers;
pub mod paths;
pub mod performance;
pub mod projection;
pub mod redact;
pub mod relations;
pub mod skills;
pub mod stream;
pub mod stream_native;
pub mod timeutil;
pub mod tools;
pub mod transcript;
pub mod upgrade;
pub mod verify;

pub use envelope::{
    err, ok, render_json, write_json, ApiError, Envelope, ErrorBody, Meta, API_VERSION,
    EXIT_AMBIGUOUS, EXIT_ERROR, EXIT_NOT_FOUND, EXIT_OK, EXIT_USAGE, TOOL_VERSION,
};
