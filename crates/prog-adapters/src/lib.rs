//! Adapter boundary for HTTP, CLI, and MCP sources.

pub mod cli;
pub mod execution_context;
pub mod http;
pub mod mcp;
pub mod process;
mod template;
mod text;

pub const ADAPTERS_PLACEHOLDER: &str = "prog-adapters";
