//! Gemini (Antigravity) provider. Read-only, credential-free, zero model calls:
//!
//! ```text
//! cli      locates and runs `agy` (no shell, CREATE_NO_WINDOW, Windows job object, timeout)
//! usage    `agy usage --json` (zero-token local quota command) + `agy login --status`
//! monitor  cadence (2 min foreground / 5 min background), 429 backoff, freshness and UI state
//! ```
//!
//! Storage reuses Migration v5's provider-neutral tables (`provider_snapshots`, `provider_windows`,
//! `provider_window_instances`, `provider_events`, `provider_source_runs`) with `provider = "gemini"`.
//! QuotaDock never reads Antigravity credentials, never probes undocumented local ports, and never
//! invokes a model.

pub mod cli;
pub mod model;
pub mod monitor;
pub mod usage;
