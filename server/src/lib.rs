//! supermux server library crate.
//!
//! Exposes the persistence, auth, config, and HTTP layers as a library so the
//! binary (`main.rs`) and the integration tests (`tests/`) share one
//! definition.

pub mod agents;
pub mod apns;
pub mod asks;
pub mod audit;
pub mod auth;
pub mod auth_human;
pub mod board;
pub mod bot_memory;
pub mod capabilities;
pub mod browser_feedback;
pub mod claude_config;
pub mod claude_tools;
pub mod cli;
pub mod companies;
pub mod config;
pub mod connectors;
pub mod db;
pub mod error;
pub mod external_access;
pub mod external_edit;
pub mod extract;
pub mod files;
pub mod hook_cli;
pub mod hooks;
pub mod host_power;
pub mod hosts;
pub mod http;
pub mod isolation;
pub mod log_redact;
pub mod notify;
pub mod prefs;
pub mod public;
pub mod push;
pub mod scope;
pub mod sessions;
pub mod sse;
pub mod state;
pub mod static_assets;
pub mod teams;
pub mod updates;
pub mod vault;
pub mod workflows;
pub mod ws;
