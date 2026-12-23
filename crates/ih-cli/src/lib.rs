//! IronHypervisor CLI Library
//!
//! This crate provides the core functionality for the IronHypervisor CLI,
//! including VM management, the MCP HTTP server for AI agent integration,
//! and an agentic interface for LLM-based VM control.

#![allow(dead_code)]

pub mod agentic;
pub mod build_context;
pub mod compose;
/// The Dockerfile parser, shared with the control plane's Daytona API.
pub use ih2_dockerfile as dockerfile;
pub mod exec_cmd;
pub mod jobs_cmd;
pub mod jobs_profile;
pub mod jobs_vm_dispatch;
pub mod mcp_server;
pub mod sandbox_cmd;
pub mod sandbox_vm;
pub mod shield_cmd;
pub mod t1_manager;
pub mod varstore_cmd;
pub mod vm_manager;
