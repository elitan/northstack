//! Consolidated integration test binary for `northstack`.
//!
//! Keeping all integration tests in one crate links a single test executable
//! instead of one per file and runs the full suite concurrently in one process.

mod admin;
mod auth;
mod backup;
mod codegen;
mod compress;
mod db;
mod downloads;
mod files;
mod frontend;
mod jobs;
mod mail;
mod realtime;
mod schema;
mod storage;
mod uploads;
