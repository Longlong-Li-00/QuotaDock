//! Provider-neutral types and constants for Gemini (Antigravity) quota observations.

pub use crate::claude::model::{
    Billing, ClaudeObservation as ProviderObservation, ClaudeSource as ProviderSource, ClaudeWindowObs as ProviderWindowObs, FIVE_HOUR_KEY,
    WEEKLY_KEY, WindowKind,
};

pub const PROVIDER_GEMINI: &str = "gemini";
pub const SOURCE_ACTIVE_CLI: &str = "active_cli";
