//! General OpenAI-compatible title translation client.
//!
//! Supports Chat Completions (`/chat/completions`) and the newer Responses API (`/responses`),
//! JSON or SSE responses, string or content-part message payloads, common authentication styles,
//! optional extra headers/body, optional saved proxy, transient retry, strict-parameter fallback,
//! reasoning-model empty-content retry, and conservative title cleanup before replacement.
//!
//! The module is split by responsibility: provider transport/parsing, prompts and payloads,
//! output cleanup, two-pass residual Korean translation/polish, logging, and scheduling.

mod clean;
mod flow;
mod log;
mod prompts;
mod provider;
mod residual;
mod scheduler;

pub use provider::{
    normalize_endpoint, validate_settings, API_MODE_CHAT, API_MODE_RESPONSES, AUTH_API_KEY,
    AUTH_BEARER, AUTH_NONE, AUTH_X_API_KEY,
};
pub use scheduler::{display_title, maybe_schedule_translation, test_service, translate_text};

#[cfg(test)]
mod tests;
