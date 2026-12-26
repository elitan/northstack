//! # northstack
//!
//! A small, explicit framework for single-binary web apps:
//! Rust (axum + sqlx/SQLite) on the server, React + TypeScript in the
//! browser, with generated types in between.
//!
//! - [`Rpc`]: type-safe procedures, served as `POST /rpc/{name}`
//! - [`codegen`]: generates the TypeScript client + TanStack Query hooks
//! - [`db`]: the SQLite database (connection settings, transactions, time format)
//! - [`jobs`]: durable job queue in the database
//! - [`cron`]: scheduled jobs
//! - [`cpu`]: thread pool for CPU-heavy work
//! - [`App`]: one binary with `all | serve | worker | migrate | gen-ts` modes

pub mod admin;
pub mod app;
pub mod auth;
pub mod backup;
mod cleanup;
pub mod cli;
pub mod codegen;
mod compress;
pub mod cpu;
pub mod cron;
pub mod db;
pub mod error;
pub mod files;
pub mod jobs;
pub mod mail;
pub mod oauth;
pub mod orgs;
pub mod realtime;
pub mod rpc;
pub mod schema;
pub mod storage;
pub mod telemetry;
pub mod testing;
mod web;

pub use admin::Admin;
pub use app::{App, Config, migrate};
pub use auth::{Auth, AuthSession, AuthUser};
pub use backup::{BackupConfig, BackupRecord};
pub use cron::Cron;
pub use error::{ErrorCode, RpcError};
pub use files::{FileRecord, Files, PutFileOptions};
pub use jobs::{EnqueueOptions, Job, Jobs, WorkerConfig, enqueue, enqueue_with};
pub use mail::{Email, Mailer, SentEmail};
pub use oauth::OAuthProvider;
pub use orgs::{AuthOrg, OrgInvite, OrgMember, OrgRole};
pub use realtime::Realtime;
pub use rpc::{Ctx, Kind, Rpc};
pub use storage::{ObjectMeta, S3Config, Storage, StoredObject};

/// Result type for procedures.
pub type RpcResult<T> = Result<T, RpcError>;

// Re-exports so apps depend on one version of each.
pub use axum;
pub use chrono;
pub use rust_embed;
pub use serde;
pub use serde_json;
pub use sqlx;
pub use tokio;
pub use tracing;
pub use ts_rs;
pub use ts_rs::TS;
pub use uuid;
