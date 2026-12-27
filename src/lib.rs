//! ego-bridge shares one machine's ego lite browser with agents on other
//! machines. The host runs `ego-bridge serve`, an MCP server over Streamable
//! HTTP plus a versioned REST API. Remote machines either call its tools
//! directly from an MCP client, use the REST API, or run the bundled
//! `ego-browser` client, which mirrors the local command line.

pub mod artifact;
pub mod audit;
pub mod auth;
pub mod client;
pub mod config;
pub mod hex;
pub mod mirror;
pub mod openapi;
pub mod options;
pub mod paths;
pub mod preamble;
pub mod protocol;
pub mod rest;
pub mod run;
pub mod runner;
pub mod scan;
pub mod server;
pub mod service;
pub mod setup;
pub mod tokens;
#[cfg(windows)]
pub mod win_job;
pub mod wt_tab;
pub mod yaml_config;
