//! Network virtualization for IronHypervisor

#![allow(dead_code)]

pub mod bridge;
pub mod egress;
pub mod forward_proxy;
pub mod gateway;
pub mod host_credentials;
pub mod nat;
pub mod network_policy;
pub mod secret_substitution;
pub mod stream_link;
pub mod tap;
pub mod virtio;
pub mod vswitch;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum NetError {
    #[error("Network error: {0}")]
    Network(String),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, NetError>;
