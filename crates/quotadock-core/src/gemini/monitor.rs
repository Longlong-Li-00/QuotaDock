//! Gemini (Antigravity) source orchestration: active `agy usage --json` polling with
//! `agy login --status` metadata checks, rate-limit backoff, and freshness tracking.
//!
//! Cadence [QUOTADOCK HEURISTIC]:
//! - foreground >= 2 min, background >= 5 min, manual cooldown >= 30 s
//! - HTTP 429 -> Retry-After or 15 / 30 / 60 min; 3 in a row -> suspended for the session
//! - non-zero model tokens -> NeedsVerification (disabled until restart)

use super::cli::{self, AgyInstallation};
use super::model::*;
use super::usage::{self, GeminiAuthStatus, GeminiQueryError};
use crate::claude::monitor::{ActiveSourceState, ClaudeSourceState};
use crate::claude::store::{self, IngestResult};
use crate::pipeline::{CoreError, QuotaDockCore};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const ACTIVE_FOREGROUND_MS: i64 = 2 * 60_000;
pub const ACTIVE_BACKGROUND_MS: i64 = 5 * 60_000;
pub const ACTIVE_MANUAL_MIN_GAP_MS: i64 = 30_000;
pub const BACKOFF_MS: [i64; 3] = [15 * 60_000, 30 * 60_000, 60 * 60_000];
pub const SUSPEND_AFTER_429: u32 = 3;
/// Data stays live for one background interval plus 5 minutes.
pub const LIVE_MS: i64 = ACTIVE_BACKGROUND_MS + 5 * 60_000;
pub const ENV_REFRESH_MS: i64 = 60 * 60_000;
const CLI_TIMEOUT: Duration = Duration::from_secs(30);

/// Reuses the provider-neutral source state enum shared with `ProviderSourceInfo`.
pub type GeminiSourceState = ClaudeSourceState;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiEnvironment {
    pub installation: Option<AgyInstallation>,
    pub version: Option<String>,
    pub auth: Option<GeminiAuthStatus>,
    pub checked_at_ms: Option<i64>,
    pub error: Option<String>,
}

impl GeminiEnvironment {
    pub fn billing(&self) -> Billing {
        self.auth.as_ref().map(|a| a.billing).unwrap_or(Billing::Unknown)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiStatus {
    pub state: GeminiSourceState,
    pub environment: GeminiEnvironment,
    pub active: ActiveSourceState,
    pub last_active_ms: Option<i64>,
    pub last_update_ms: Option<i64>,
    pub last_source: Option<String>,
    pub live: bool,
    pub refresh_capability: &'static str,
    pub not_authenticated: bool,
    pub api_billing: bool,
}

#[derive(Debug, Default)]
struct MonitorState {
    env: GeminiEnvironment,
    active: ActiveSourceState,
    last_not_authenticated: bool,
    last_api_billing: bool,
}

pub struct GeminiMonitor {
    workdir: PathBuf,
    state: Mutex<MonitorState>,
}

#[derive(Debug, Clone, Default)]
pub struct TickReport {
    pub ingested: Vec<IngestResult>,
    pub active_ran: bool,
    pub active_error: Option<String>,
}

impl GeminiMonitor {
    pub fn new(data_dir: &Path) -> Self {
        Self { workdir: data_dir.join("gemini-work"), state: Mutex::new(MonitorState::default()) }
    }

    pub fn inject_environment_for_test(&self, env: GeminiEnvironment) {
        self.state.lock().unwrap().env = env;
    }

    pub fn set_active_state_for_test(&self, active: ActiveSourceState) {
        self.state.lock().unwrap().active = active;
    }

    pub fn environment(&self) -> GeminiEnvironment {
        self.state.lock().unwrap().env.clone()
    }

    pub fn active_state(&self) -> ActiveSourceState {
        self.state.lock().unwrap().active.clone()
    }

    async fn probe_environment(&self, now_ms: i64) -> GeminiEnvironment {
        let child_env = cli::agy_child_env();
        let installation = cli::locate(&child_env);
        let Some(inst) = installation else {
            return GeminiEnvironment { checked_at_ms: Some(now_ms), ..Default::default() };
        };
        let mut version = None;
        let mut auth = None;
        let mut error = None;
        if let Ok(out) = cli::run(&inst.path, &usage::VERSION_ARGS, &self.workdir, &child_env, Duration::from_secs(10)).await
            && out.code == Some(0)
        {
            version = usage::parse_version(&out.stdout);
        }
        match cli::run(&inst.path, &usage::STATUS_ARGS, &self.workdir, &child_env, Duration::from_secs(15)).await {
            Ok(out) => {
                auth = usage::parse_login_status(&out.stdout, &out.stderr, out.code);
            }
            Err(e) => error = Some(e.to_string()),
        }
        GeminiEnvironment { installation: Some(inst), version, auth, checked_at_ms: Some(now_ms), error }
    }

    pub async fn ensure_environment(&self, now_ms: i64, force: bool) -> GeminiEnvironment {
        let fresh = {
            let st = self.state.lock().unwrap();
            !force && st.env.checked_at_ms.is_some_and(|t| now_ms - t < ENV_REFRESH_MS)
        };
        if fresh {
            return self.state.lock().unwrap().env.clone();
        }
        let env = self.probe_environment(now_ms).await;
        let mut st = self.state.lock().unwrap();
        if env.auth.as_ref().is_some_and(|a| a.logged_in && a.billing != Billing::ApiKey) {
            st.last_not_authenticated = false;
            st.last_api_billing = false;
        }
        st.env = env.clone();
        env
    }

    pub fn status(&self, core: &QuotaDockCore, enabled: bool, paused: bool, now_ms: i64) -> Result<GeminiStatus, CoreError> {
        let (latest, last_active) = core.with_db(|c| {
            Ok((
                store::latest(c, PROVIDER_GEMINI)?,
                store::latest_capture_by_source(c, PROVIDER_GEMINI, SOURCE_ACTIVE_CLI)?,
            ))
        })?;
        let st = self.state.lock().unwrap();
        let last_update = latest.as_ref().map(|o| o.captured_at_ms);
        let live = last_update.is_some_and(|t| now_ms - t <= LIVE_MS);
        let cli_found = st.env.installation.is_some();
        let auth_logged_out = st.env.auth.as_ref().is_some_and(|a| !a.logged_in) || st.last_not_authenticated;
        let api_billing = st.env.billing() == Billing::ApiKey || st.last_api_billing;

        let state = if !enabled {
            GeminiSourceState::Disabled
        } else if paused {
            GeminiSourceState::Paused
        } else if st.active.needs_verification {
            GeminiSourceState::NeedsVerification
        } else if !cli_found && st.env.checked_at_ms.is_some() {
            GeminiSourceState::NotFound
        } else if auth_logged_out {
            GeminiSourceState::NotAuthenticated
        } else if api_billing {
            GeminiSourceState::ApiBilling
        } else if live {
            GeminiSourceState::Live
        } else if last_update.is_some() {
            GeminiSourceState::Stale
        } else if st.active.consecutive_errors > 0 || st.active.suspended {
            GeminiSourceState::SourceError
        } else {
            GeminiSourceState::Waiting
        };

        let refresh_capability = if enabled && !paused && cli_found && !auth_logged_out && !api_billing && !st.active.needs_verification && !st.active.suspended {
            "active"
        } else {
            "unavailable"
        };

        Ok(GeminiStatus {
            state,
            environment: st.env.clone(),
            active: st.active.clone(),
            last_active_ms: last_active,
            last_update_ms: last_update,
            last_source: latest.map(|o| o.source),
            live,
            refresh_capability,
            not_authenticated: auth_logged_out,
            api_billing,
        })
    }

    pub async fn tick(
        &self,
        core: &QuotaDockCore,
        enabled: bool,
        paused: bool,
        foreground: bool,
        manual: bool,
        now_ms: i64,
    ) -> Result<TickReport, CoreError> {
        let mut report = TickReport::default();
        if !enabled || paused {
            return Ok(report);
        }

        let force_env = manual || {
            let st = self.state.lock().unwrap();
            st.last_not_authenticated || st.last_api_billing || st.env.installation.is_none()
        };
        let env = self.ensure_environment(now_ms, force_env).await;
        let Some(inst) = env.installation.clone() else {
            return Ok(report);
        };
        if env.billing() == Billing::ApiKey || env.auth.as_ref().is_some_and(|a| !a.logged_in) {
            return Ok(report);
        }

        let last_active = core.with_db(|c| store::latest_capture_by_source(c, PROVIDER_GEMINI, SOURCE_ACTIVE_CLI))?;
        let due = {
            let st = self.state.lock().unwrap();
            if st.active.needs_verification || st.active.suspended || st.active.next_allowed_ms.is_some_and(|t| now_ms < t) {
                false
            } else if manual {
                st.active.last_attempt_ms.is_none_or(|t| now_ms - t >= ACTIVE_MANUAL_MIN_GAP_MS)
            } else {
                let interval = if foreground { ACTIVE_FOREGROUND_MS } else { ACTIVE_BACKGROUND_MS };
                let last_check = st.active.last_attempt_ms.into_iter().chain(last_active).max();
                last_check.is_none_or(|t| now_ms - t >= interval)
            }
        };
        if !due {
            return Ok(report);
        }

        report.active_ran = true;
        {
            self.state.lock().unwrap().active.last_attempt_ms = Some(now_ms);
        }
        let child_env = cli::agy_child_env();
        let started = now_ms;
        let cli_res = cli::run(&inst.path, &usage::USAGE_ARGS, &self.workdir, &child_env, CLI_TIMEOUT).await;
        let finished = crate::time::now_ms().max(started);

        match cli_res {
            Err(e) => {
                let msg = e.to_string();
                let mut st = self.state.lock().unwrap();
                st.active.consecutive_errors += 1;
                st.active.last_error = Some(msg.clone());
                let wait = if st.active.consecutive_errors >= 3 { 5 * 60_000 } else { 60_000 };
                st.active.next_allowed_ms = Some(finished + wait);
                drop(st);
                core.with_db(|c| {
                    store::record_run(c, PROVIDER_GEMINI, SOURCE_ACTIVE_CLI, started, finished, "cli_error", Some(&msg), None, None)
                })?;
                report.active_error = Some(msg);
            }
            Ok(out) => match usage::parse_usage_output(&out.stdout, &out.stderr, out.code, env.version.clone(), finished) {
                Ok(obs) => {
                    let account = env.auth.as_ref().and_then(|a| a.account_fingerprint.as_deref());
                    let res = core.with_db_mut(|c| {
                        let r = store::ingest_for_provider(c, PROVIDER_GEMINI, &obs, account, finished)?;
                        store::record_run(c, PROVIDER_GEMINI, SOURCE_ACTIVE_CLI, started, finished, "ok", None, None, Some(r.snapshot_id))?;
                        Ok(r)
                    })?;
                    let mut st = self.state.lock().unwrap();
                    st.active.last_success_ms = Some(finished);
                    st.active.consecutive_rate_limits = 0;
                    st.active.consecutive_errors = 0;
                    st.active.next_allowed_ms = None;
                    st.active.last_error = None;
                    st.last_not_authenticated = false;
                    st.last_api_billing = false;
                    drop(st);
                    report.ingested.push(res);
                }
                Err(GeminiQueryError::RateLimited { retry_after_secs }) => {
                    let msg = format!("rate limited (retry_after_secs={retry_after_secs:?})");
                    let mut st = self.state.lock().unwrap();
                    st.active.consecutive_rate_limits += 1;
                    st.active.last_error = Some(msg.clone());
                    let idx = (st.active.consecutive_rate_limits as usize).saturating_sub(1).min(BACKOFF_MS.len() - 1);
                    let wait = retry_after_secs.map(|s| s.max(60) * 1000).unwrap_or(BACKOFF_MS[idx]);
                    st.active.next_allowed_ms = Some(finished + wait);
                    if st.active.consecutive_rate_limits >= SUSPEND_AFTER_429 {
                        st.active.suspended = true;
                    }
                    drop(st);
                    core.with_db(|c| {
                        store::record_run(
                            c,
                            PROVIDER_GEMINI,
                            SOURCE_ACTIVE_CLI,
                            started,
                            finished,
                            "rate_limited",
                            Some(&msg),
                            retry_after_secs,
                            None,
                        )
                    })?;
                    report.active_error = Some(msg);
                }
                Err(GeminiQueryError::InferenceDetected(detail)) => {
                    let msg = format!("model usage detected: {detail}");
                    let mut st = self.state.lock().unwrap();
                    st.active.needs_verification = true;
                    st.active.last_error = Some(msg.clone());
                    drop(st);
                    core.with_db(|c| {
                        store::record_run(
                            c,
                            PROVIDER_GEMINI,
                            SOURCE_ACTIVE_CLI,
                            started,
                            finished,
                            "inference_detected",
                            Some(&msg),
                            None,
                            None,
                        )
                    })?;
                    report.active_error = Some(msg);
                }
                Err(GeminiQueryError::NotAuthenticated(detail)) => {
                    let mut st = self.state.lock().unwrap();
                    st.last_not_authenticated = true;
                    st.active.last_error = Some(detail.clone());
                    st.active.next_allowed_ms = Some(finished + 60_000);
                    drop(st);
                    core.with_db(|c| {
                        store::record_run(
                            c,
                            PROVIDER_GEMINI,
                            SOURCE_ACTIVE_CLI,
                            started,
                            finished,
                            "not_authenticated",
                            Some(&detail),
                            None,
                            None,
                        )
                    })?;
                    report.active_error = Some(detail);
                }
                Err(GeminiQueryError::ApiBilling(detail)) => {
                    let mut st = self.state.lock().unwrap();
                    st.last_api_billing = true;
                    st.active.last_error = Some(detail.clone());
                    st.active.next_allowed_ms = Some(finished + 5 * 60_000);
                    drop(st);
                    core.with_db(|c| {
                        store::record_run(
                            c,
                            PROVIDER_GEMINI,
                            SOURCE_ACTIVE_CLI,
                            started,
                            finished,
                            "api_billing",
                            Some(&detail),
                            None,
                            None,
                        )
                    })?;
                    report.active_error = Some(detail);
                }
                Err(e) => {
                    let msg = e.to_string();
                    let status = match e {
                        GeminiQueryError::Unrecognized(_) => "unrecognized",
                        GeminiQueryError::NoUsageWindows(_) => "no_usage_windows",
                        _ => "source_error",
                    };
                    let mut st = self.state.lock().unwrap();
                    st.active.consecutive_errors += 1;
                    st.active.last_error = Some(msg.clone());
                    let wait = if st.active.consecutive_errors >= 3 { 5 * 60_000 } else { 60_000 };
                    st.active.next_allowed_ms = Some(finished + wait);
                    drop(st);
                    core.with_db(|c| {
                        store::record_run(c, PROVIDER_GEMINI, SOURCE_ACTIVE_CLI, started, finished, status, Some(&msg), None, None)
                    })?;
                    report.active_error = Some(msg);
                }
            },
        }
        Ok(report)
    }
}
