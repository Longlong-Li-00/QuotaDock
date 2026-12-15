//! Parsing `agy usage --json` and `agy login --status` outputs.
//!
//! Observed real output on `agy` (Google AI Pro, 2026-12-15):
//!
//! ```json
//! {
//!   "conversation_id": "",
//!   "status": "SUCCESS",
//!   "duration_seconds": 0,
//!   "num_turns": 0,
//!   "usage": { "input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0, "cache_read_tokens": 0, "total_tokens": 0 },
//!   "command": {
//!     "name": "usage",
//!     "data": {
//!       "groups": [
//!         {
//!           "name": "Gemini Models",
//!           "buckets": [
//!             { "id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.96995, "reset_time": "2026-12-22T11:39:28Z" },
//!             { "id": "gemini-5h", "window": "5h", "remaining_fraction": 0.93980, "reset_time": "2026-12-15T16:39:28Z" }
//!           ]
//!         },
//!         { "name": "Claude and GPT models", "buckets": [...] }
//!       ]
//!     }
//!   }
//! }
//! ```
//!
//! Only the Gemini Models group (`weekly` and `5h`) is extracted into QuotaDock windows.
//! Zero-inference evidence (`num_turns == 0` and all token counts == 0) is required; if any model
//! inference is detected, parsing fails closed with `InferenceDetected`.

use super::model::*;
use crate::codex::sanitize::sanitize_string;
use chrono::DateTime;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

pub const USAGE_ARGS: [&str; 2] = ["usage", "--json"];
pub const STATUS_ARGS: [&str; 2] = ["login", "--status"];
pub const VERSION_ARGS: [&str; 1] = ["--version"];

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "detail")]
pub enum GeminiQueryError {
    /// Antigravity CLI is not signed in.
    NotAuthenticated(String),
    /// Signed in via raw Gemini API key (no Antigravity subscription quota).
    ApiBilling(String),
    /// Server-side rate limit (HTTP 429 / RESOURCE_EXHAUSTED).
    RateLimited { retry_after_secs: Option<i64> },
    /// Non-zero model usage appeared in a usage query: active source must pause for verification.
    InferenceDetected(String),
    /// CLI returned an error (sanitized).
    Source(String),
    /// Unknown JSON envelope or missing expected fields.
    Unrecognized(String),
    /// Valid envelope, but no Gemini quota buckets were present (e.g. temporary empty/shared tier).
    NoUsageWindows(String),
}

impl std::fmt::Display for GeminiQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAuthenticated(m) => write!(f, "not signed in to Antigravity: {m}"),
            Self::ApiBilling(m) => write!(f, "API key billing (no subscription quota): {m}"),
            Self::RateLimited { retry_after_secs } => write!(f, "rate limited (retry after {retry_after_secs:?} s)"),
            Self::InferenceDetected(m) => write!(f, "model usage detected in agy usage query: {m}"),
            Self::Source(m) => write!(f, "Antigravity CLI error: {m}"),
            Self::Unrecognized(m) => write!(f, "unrecognized agy usage output: {m}"),
            Self::NoUsageWindows(m) => write!(f, "no Gemini quota windows in agy usage output: {m}"),
        }
    }
}

fn rate_limit_hint(text: &str) -> Option<GeminiQueryError> {
    let lower = text.to_ascii_lowercase();
    if !(lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate-limit")
        || lower.contains("too many requests")
        || lower.contains("resource_exhausted"))
    {
        return None;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"(?i)(?:retry[- ]after|try again in)\D{0,4}(\d{1,6})\s*(s|sec|second|m|min|minute|h|hour)?").unwrap());
    let retry_after_secs = re.captures(text).and_then(|c| {
        let n: i64 = c.get(1)?.as_str().parse().ok()?;
        Some(match c.get(2).map(|u| u.as_str().to_ascii_lowercase()) {
            Some(u) if u.starts_with('h') => n * 3600,
            Some(u) if u.starts_with('m') => n * 60,
            _ => n,
        })
    });
    Some(GeminiQueryError::RateLimited { retry_after_secs })
}

fn classify_error_text(text: &str) -> GeminiQueryError {
    if let Some(rl) = rate_limit_hint(text) {
        return rl;
    }
    let lower = text.to_ascii_lowercase();
    let short: String = sanitize_string(text).chars().take(300).collect();
    if lower.contains("api key") || lower.contains("gemini_api_key") || lower.contains("ai studio") || lower.contains("pay-as-you-go") {
        return GeminiQueryError::ApiBilling(short);
    }
    if lower.contains("not signed in")
        || lower.contains("not logged in")
        || lower.contains("unauthenticated")
        || lower.contains("please run `agy login`")
        || lower.contains("agy login")
        || lower.contains("authentication required")
        || lower.contains("sign in")
    {
        return GeminiQueryError::NotAuthenticated(short);
    }
    GeminiQueryError::Source(short)
}

/// Extracts the JSON object from `agy usage --json` stdout (tolerating leading non-JSON warning lines
/// only if a complete JSON object follows).
fn parse_json_payload(stdout: &str) -> Option<Value> {
    let trimmed = stdout.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end > start { serde_json::from_str::<Value>(&trimmed[start..=end]).ok() } else { None }
}

/// Parses `agy usage --json` output into a provider-neutral observation for `gemini`.
pub fn parse_usage_output(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    version: Option<String>,
    captured_at_ms: i64,
) -> Result<ProviderObservation, GeminiQueryError> {
    let Some(v) = parse_json_payload(stdout) else {
        let combined = if !stderr.trim().is_empty() { stderr } else { stdout };
        if exit_code != Some(0) && !combined.trim().is_empty() {
            return Err(classify_error_text(combined));
        }
        return Err(rate_limit_hint(combined)
            .unwrap_or_else(|| GeminiQueryError::Unrecognized("stdout is not a JSON object".into())));
    };

    // Zero-inference evidence must be present and zero (fail closed on missing fields or non-zero usage).
    let num_turns = v.get("num_turns").and_then(Value::as_f64);
    let usage_obj = v.get("usage").and_then(Value::as_object);
    let token_fields = ["input_tokens", "output_tokens", "thinking_tokens", "cache_read_tokens", "total_tokens"];
    let mut token_sum = 0.0;
    if let Some(u) = usage_obj {
        for k in token_fields {
            if let Some(val) = u.get(k).and_then(Value::as_f64) {
                token_sum += val;
            }
        }
    }
    if num_turns.unwrap_or(0.0) > 0.0 || token_sum > 0.0 {
        return Err(GeminiQueryError::InferenceDetected(format!(
            "num_turns={} token_sum={token_sum}",
            num_turns.unwrap_or(0.0)
        )));
    }

    let status = v.get("status").and_then(Value::as_str).unwrap_or("");
    if !status.eq_ignore_ascii_case("SUCCESS") {
        let msg = v
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| v.get("message").and_then(Value::as_str))
            .or_else(|| v.get("response").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| if !stderr.trim().is_empty() { stderr } else { status });
        return Err(classify_error_text(msg));
    }

    if num_turns.is_none() || usage_obj.is_none() {
        return Err(GeminiQueryError::Unrecognized("zero-inference envelope fields (num_turns / usage) are missing".into()));
    }
    if v.pointer("/command/name").and_then(Value::as_str) != Some("usage") {
        return Err(GeminiQueryError::Unrecognized("command.name is not \"usage\"".into()));
    }

    let groups = v
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or_else(|| GeminiQueryError::Unrecognized("command.data.groups array is missing".into()))?;

    // Find the Gemini group: prefer explicit `gemini-*` bucket ids, fallback to group name containing "gemini".
    let gemini_group = groups
        .iter()
        .find(|g| {
            g.get("buckets")
                .and_then(Value::as_array)
                .is_some_and(|bs| bs.iter().any(|b| b.get("id").and_then(Value::as_str).is_some_and(|id| id.starts_with("gemini-"))))
        })
        .or_else(|| {
            groups
                .iter()
                .find(|g| g.get("name").and_then(Value::as_str).is_some_and(|n| n.to_ascii_lowercase().contains("gemini")))
        });

    let Some(group) = gemini_group else {
        return Err(GeminiQueryError::NoUsageWindows("no Gemini quota group in command.data.groups".into()));
    };
    let buckets = group
        .get("buckets")
        .and_then(Value::as_array)
        .ok_or_else(|| GeminiQueryError::Unrecognized("Gemini group has no buckets array".into()))?;

    let mut windows = Vec::new();
    let mut raw_buckets = Vec::new();
    for b in buckets {
        let id = b.get("id").and_then(Value::as_str).unwrap_or("");
        let win = b.get("window").and_then(Value::as_str).unwrap_or("");
        let (key, kind, duration_mins) = match (id, win.to_ascii_lowercase().as_str()) {
            ("gemini-weekly", _) | (_, "weekly" | "seven_day" | "7d") => (WEEKLY_KEY, WindowKind::Weekly, Some(10_080)),
            ("gemini-5h", _) | (_, "5h" | "five_hour" | "5_hour") => (FIVE_HOUR_KEY, WindowKind::FiveHour, Some(300)),
            _ => continue,
        };
        let frac = b
            .get("remaining_fraction")
            .and_then(Value::as_f64)
            .ok_or_else(|| GeminiQueryError::Unrecognized(format!("bucket {id} missing numeric remaining_fraction")))?;
        if !frac.is_finite() || !(-0.001..=1.001).contains(&frac) {
            return Err(GeminiQueryError::Unrecognized(format!("bucket {id} remaining_fraction out of range: {frac}")));
        }
        let remaining_pct = (frac * 100.0).clamp(0.0, 100.0);
        let used_pct = (100.0 - remaining_pct).clamp(0.0, 100.0);
        let reset_str = b.get("reset_time").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let resets_at_ms = match reset_str {
            Some(s) => Some(
                DateTime::parse_from_rfc3339(s)
                    .map_err(|_| GeminiQueryError::Unrecognized(format!("invalid reset_time RFC3339: {s}")))?
                    .timestamp_millis(),
            ),
            None => None,
        };
        if windows.iter().any(|w: &ProviderWindowObs| w.key == key) {
            continue;
        }
        windows.push(ProviderWindowObs {
            key: key.to_string(),
            kind,
            label: None,
            duration_mins,
            used_percent: used_pct,
            resets_at_ms,
            reset_precision_ms: 1_000,
        });
        raw_buckets.push(json!({
            "id": id,
            "window": win,
            "remainingFraction": frac,
            "resetTime": reset_str,
        }));
    }

    if windows.is_empty() {
        return Err(GeminiQueryError::NoUsageWindows("Gemini group contained neither weekly nor 5h bucket".into()));
    }

    // Keep five_hour before weekly for consistent ordering.
    windows.sort_by_key(|w| match w.kind {
        WindowKind::FiveHour => 0,
        WindowKind::Weekly => 1,
        WindowKind::Extra => 2,
    });

    Ok(ProviderObservation {
        source: ProviderSource::ActiveCli,
        captured_at_ms,
        claude_version: version,
        billing: Billing::Subscription,
        windows,
        raw_sanitized: json!({
            "source": "agy_usage_json",
            "group": group.get("name").and_then(Value::as_str).unwrap_or("Gemini Models"),
            "buckets": raw_buckets,
        }),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiAuthStatus {
    pub logged_in: bool,
    pub plan_type: Option<String>,
    /// SHA-256 hex of the signed-in identity; raw email is never stored.
    pub account_fingerprint: Option<String>,
    pub billing: Billing,
}

pub fn fingerprint(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.trim().to_ascii_lowercase().as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Parses `agy login --status` output, e.g. `Signed in as user@example.com (Google AI Pro).`.
pub fn parse_login_status(stdout: &str, stderr: &str, exit_code: Option<i32>) -> Option<GeminiAuthStatus> {
    let text = if !stdout.trim().is_empty() { stdout.trim() } else { stderr.trim() };
    if text.is_empty() {
        return None;
    }

    // JSON form if a future version outputs JSON.
    if let Ok(v) = serde_json::from_str::<Value>(text)
        && let Some(logged_in) = v.get("loggedIn").or_else(|| v.get("logged_in")).and_then(Value::as_bool)
    {
        let plan = v
            .get("plan")
            .or_else(|| v.get("planType"))
            .or_else(|| v.get("tier"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let id = v
            .get("email")
            .or_else(|| v.get("account"))
            .or_else(|| v.get("user"))
            .and_then(Value::as_str)
            .map(fingerprint);
        let billing = infer_billing(plan.as_deref(), text, logged_in);
        return Some(GeminiAuthStatus { logged_in, plan_type: plan, account_fingerprint: id, billing });
    }

    let lower = text.to_ascii_lowercase();
    if lower.contains("not signed in") || lower.contains("not logged in") || lower.contains("logged out") {
        return Some(GeminiAuthStatus { logged_in: false, plan_type: None, account_fingerprint: None, billing: Billing::Unknown });
    }

    // Observed text forms:
    //   "Signed in as someone@gmail.com (Google OAuth)."
    //   "Signed in as someone@gmail.com (Google AI Pro)."
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)signed in as\s+([^\s(]+)(?:\s*\(([^)]+)\))?").unwrap());
    if let Some(c) = re.captures(text) {
        let acct = c.get(1).map(|m| m.as_str().trim_end_matches('.'));
        let raw_tag = c.get(2).map(|m| m.as_str().trim().to_string()).filter(|s| !s.is_empty());
        let billing = infer_billing(raw_tag.as_deref(), text, true);
        let plan = raw_tag.filter(|t| {
            let l = t.to_ascii_lowercase();
            !(l == "google oauth" || l == "oauth" || l == "sso")
        });
        return Some(GeminiAuthStatus {
            logged_in: true,
            plan_type: plan,
            account_fingerprint: acct.filter(|s| !s.is_empty()).map(fingerprint),
            billing,
        });
    }

    if lower.contains("api key") || lower.contains("gemini_api_key") {
        return Some(GeminiAuthStatus {
            logged_in: exit_code == Some(0),
            plan_type: Some("API Key".into()),
            account_fingerprint: None,
            billing: Billing::ApiKey,
        });
    }

    None
}

fn infer_billing(plan: Option<&str>, text: &str, logged_in: bool) -> Billing {
    let combined = format!("{} {}", plan.unwrap_or(""), text).to_ascii_lowercase();
    if combined.contains("api key") || combined.contains("pay-as-you-go") || combined.contains("pay as you go") {
        return Billing::ApiKey;
    }
    if logged_in { Billing::Subscription } else { Billing::Unknown }
}

pub fn parse_version(stdout: &str) -> Option<String> {
    let first = stdout.lines().next()?.trim();
    if first.is_empty() { None } else { Some(first.chars().take(64).collect()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_SAMPLE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t97%\t2026-12-22T11:39:28Z\n","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"command":{"name":"usage","data":{"description":"Within each group...","groups":[{"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.9699500203132629,"reset_time":"2026-12-22T11:39:28Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9398000240325928,"reset_time":"2026-12-15T16:39:28Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1}]}]}}}"#;

    #[test]
    fn parses_real_agy_usage_json_and_ignores_third_party_group() {
        let obs = parse_usage_output(REAL_SAMPLE, "", Some(0), Some("1.5.22".into()), 1_797_336_000_000).unwrap();
        assert_eq!(obs.billing, Billing::Subscription);
        assert_eq!(obs.windows.len(), 2, "only Gemini weekly and 5h are kept");
        assert_eq!(obs.windows[0].key, FIVE_HOUR_KEY);
        assert_eq!(obs.windows[0].kind, WindowKind::FiveHour);
        assert!((obs.windows[0].remaining_percent() - 93.9800024).abs() < 0.001);
        assert_eq!(obs.windows[0].resets_at_ms, Some(DateTime::parse_from_rfc3339("2026-12-15T16:39:28Z").unwrap().timestamp_millis()));
        assert_eq!(obs.windows[0].reset_precision_ms, 1_000);

        assert_eq!(obs.windows[1].key, WEEKLY_KEY);
        assert_eq!(obs.windows[1].kind, WindowKind::Weekly);
        assert!((obs.windows[1].remaining_percent() - 96.995002).abs() < 0.001);
        assert_eq!(obs.windows[1].resets_at_ms, Some(DateTime::parse_from_rfc3339("2026-12-22T11:39:28Z").unwrap().timestamp_millis()));
    }

    #[test]
    fn idle_bucket_without_reset_time_is_accepted() {
        let sample = r#"{"status":"SUCCESS","num_turns":0,"usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":1},{"id":"gemini-5h","window":"5h","remaining_fraction":1}]}]}}}"#;
        let obs = parse_usage_output(sample, "", Some(0), None, 1_000).unwrap();
        assert_eq!(obs.windows.len(), 2);
        assert_eq!(obs.windows[0].used_percent, 0.0);
        assert_eq!(obs.windows[0].resets_at_ms, None);
        assert_eq!(obs.windows[1].used_percent, 0.0);
        assert_eq!(obs.windows[1].resets_at_ms, None);
    }

    #[test]
    fn rejects_nonzero_model_usage_fail_closed() {
        let bad = r#"{"status":"SUCCESS","num_turns":1,"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15},"command":{"name":"usage","data":{"groups":[]}}}"#;
        assert!(matches!(parse_usage_output(bad, "", Some(0), None, 0), Err(GeminiQueryError::InferenceDetected(_))));
    }

    #[test]
    fn parses_login_status_without_keeping_raw_email() {
        let st = parse_login_status("Signed in as alice@example.com (Google AI Pro).\n", "", Some(0)).unwrap();
        assert!(st.logged_in);
        assert_eq!(st.plan_type.as_deref(), Some("Google AI Pro"));
        assert_eq!(st.billing, Billing::Subscription);
        let fp = st.account_fingerprint.as_deref().unwrap();
        assert_eq!(fp.len(), 64);
        assert!(!fp.contains("alice"));

        let oauth = parse_login_status("Signed in as alice@example.com (Google OAuth).\n", "", Some(0)).unwrap();
        assert!(oauth.logged_in);
        assert_eq!(oauth.plan_type, None, "auth method label is not shown as a plan tier");
        assert_eq!(oauth.billing, Billing::Subscription);
        assert_eq!(oauth.account_fingerprint.as_deref(), Some(fp));
    }

    #[test]
    fn detects_not_signed_in_and_api_key_errors() {
        assert!(matches!(
            parse_usage_output("", "Error: Not signed in. Please run `agy login`.", Some(1), None, 0),
            Err(GeminiQueryError::NotAuthenticated(_))
        ));
        assert!(matches!(
            parse_usage_output("", "agy usage is unavailable when using GEMINI_API_KEY", Some(1), None, 0),
            Err(GeminiQueryError::ApiBilling(_))
        ));
        assert!(matches!(
            parse_usage_output("", "HTTP 429 Too Many Requests; retry after 120 s", Some(1), None, 0),
            Err(GeminiQueryError::RateLimited { retry_after_secs: Some(120) })
        ));
    }
}
