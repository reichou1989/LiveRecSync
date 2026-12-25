//! liverecsync library: shared modules for the FNOS live recording service and tests.

pub mod api;
pub mod config;
pub mod covers;
pub mod crypto;
pub mod detection;
pub mod engine;
pub mod error_meta;
pub mod http_client;
pub mod logging;
pub mod zip_util;
pub mod log_utils;
pub mod models;
pub mod notifications;
pub mod onboarding;
pub mod version_utils;
pub mod openapi;
pub mod platform;
pub mod proxy_test;
pub mod recorder;
pub mod recovery;
pub mod remote;
pub mod remote_agent;
pub mod socks_bridge;
pub mod store;
pub mod translate;
