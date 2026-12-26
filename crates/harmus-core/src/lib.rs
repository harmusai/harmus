//! harmus-core — the Harmus agent core.
//!
//! The coding-agent engine, extracted from the upstream
//! coding-agent package and rebuilt in Rust for Harmus: the agent loop,
//! built-in tools, session persistence, markdown context loading
//! (`harmus.md` and friends), `.harmusignore`, and the model provider
//! layer (local + API).
//!
//! Harmus is an independent project.

pub mod agent;
pub mod artifacts;
pub mod checkpoint;
pub mod compact;
pub mod config;
pub mod context;
pub mod diagnostics;
pub mod failure;
pub mod git;
pub mod ignore;
pub mod index;
pub mod integration;
pub mod mcp;
pub mod memory;
pub mod orchestrator;
pub mod patch;
pub mod plan;
pub mod process;
pub mod providers;
pub mod repo;
pub mod report;
pub mod review;
pub mod routing;
pub mod rpc;
pub mod security;
pub mod session;
pub mod skills;
pub mod subagent;
pub mod symbols;
pub mod system;
pub mod testrunner;
pub mod tools;
pub mod types;
pub mod util;
pub mod verify;
pub mod workflow;
pub mod workspace;

/// Core crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Product display name.
pub const PRODUCT: &str = "Harmus";
/// Vendor.
pub const VENDOR: &str = "Harmus";
/// Agent directory name (project and global).
pub const AGENT_DIR: &str = ".harmus";
