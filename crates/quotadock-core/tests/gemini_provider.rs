//! Integration tests for the Gemini (Antigravity) provider across storage, dashboard, tray,
//! dynamic 1–3 bar tray icon, desktop ring widget, history, events, and notifications.

use quotadock_core::analytics::model::WindowType;
use quotadock_core::claude::monitor::ClaudeSourceState;
use quotadock_core::claude::store;
use quotadock_core::gemini::cli::{AgyInstallation, InstallKind};
use quotadock_core::gemini::model::PROVIDER_GEMINI;
use quotadock_core::gemini::monitor::GeminiEnvironment;
use quotadock_core::gemini::usage::{self, GeminiAuthStatus};
use quotadock_core::pipeline::{CoreConfig, LogFn, QuotaDockCore};
use quotadock_core::product::history::HistoryRange;
use quotadock_core::product::runtime::ProductRuntime;
use quotadock_core::product::settings::{AppSettings, WidgetMode};
use quotadock_core::product::tray::DisplayTone;
use quotadock_core::product::tray_icon::{SIZE, bars_for, render};
use quotadock_core::product::widget::{self, WidgetRows};
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::TempDir;

const REAL_AGY_SAMPLE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t97%\t2099-12-22T11:39:28Z\n","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit and a 5-hour limit.","groups":[{"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.9699500203132629,"reset_time":"2099-12-22T11:39:28Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9398000240325928,"reset_time":"2099-12-15T16:39:28Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1}]}]}}}"#;

fn make_runtime() -> (TempDir, Arc<ProductRuntime>) {
    let dir = TempDir::new().unwrap();
    let log: LogFn = Arc::new(|_| {});
    let core = Arc::new(QuotaDockCore::open(CoreConfig::with_database(dir.path().join("quotadock.sqlite3")), log).unwrap());
    let rt = ProductRuntime::new(core).unwrap();
    rt.gemini.inject_environment_for_test(GeminiEnvironment {
        installation: Some(AgyInstallation { path: PathBuf::from("agy.exe"), kind: InstallKind::Native }),
        version: Some("1.5.22".into()),
        auth: Some(GeminiAuthStatus {
            logged_in: true,
            plan_type: Some("Google AI Pro".into()),
            account_fingerprint: Some(usage::fingerprint("tester@example.com")),
            billing: quotadock_core::claude::model::Billing::Subscription,
        }),
        checked_at_ms: Some(quotadock_core::time::now_ms()),
        error: None,
    });
    (dir, rt)
}

#[tokio::test]
async fn real_agy_usage_populates_dashboard_tray_widget_and_history_without_third_party_group() {
    let (_dir, rt) = make_runtime();
    let now = quotadock_core::time::now_ms();
    let obs = usage::parse_usage_output(REAL_AGY_SAMPLE, "", Some(0), Some("1.5.22".into()), now).unwrap();
    rt.core
        .with_db_mut(|c| store::ingest_for_provider(c, PROVIDER_GEMINI, &obs, Some(&usage::fingerprint("tester@example.com")), now))
        .unwrap();

    let dash = rt.dashboard().await.unwrap();
    let gem = dash.providers.iter().find(|p| p.provider == PROVIDER_GEMINI).expect("gemini card present");
    assert_eq!(gem.display_name, "Gemini");
    assert_eq!(gem.plan_type.as_deref(), Some("Google AI Pro"));
    assert_eq!(gem.cli_version.as_deref(), Some("1.5.22"));
    assert!(gem.extra_limits.is_empty(), "third-party group must not appear");
    assert_eq!(gem.usage.windows.len(), 2);
    let five = gem.usage.windows.iter().find(|w| w.window_type == WindowType::FiveHour).unwrap();
    let weekly = gem.usage.windows.iter().find(|w| w.window_type == WindowType::Weekly).unwrap();
    assert!((five.remaining_percent.unwrap() - 93.98).abs() < 0.05);
    assert!((weekly.remaining_percent.unwrap() - 96.995).abs() < 0.05);
    assert_eq!(five.reset_schedule, "confirmed");
    assert_eq!(weekly.reset_schedule, "confirmed");
    assert_eq!(weekly.reset_precision_ms, Some(1_000));

    let view = rt.widget_view().unwrap();
    let wp = view.providers.iter().find(|p| p.id == PROVIDER_GEMINI).expect("gemini widget row");
    assert_eq!(wp.short_label, "G");
    assert!(wp.show_five_hour);
    assert_eq!(wp.weekly_reset.schedule, "confirmed");
    assert_eq!(wp.five_hour_reset.schedule, "confirmed");

    let hist = rt.history(HistoryRange::Day).unwrap().unwrap();
    assert!(hist.series.iter().any(|s| s.provider == PROVIDER_GEMINI && s.window_type == WindowType::Weekly && s.points.len() == 1));
    assert!(hist.series.iter().any(|s| s.provider == PROVIDER_GEMINI && s.window_type == WindowType::FiveHour && s.points.len() == 1));
}

#[tokio::test]
async fn hiding_five_hour_and_disabling_gemini_takes_effect_across_surfaces() {
    let (_dir, rt) = make_runtime();
    let now = quotadock_core::time::now_ms();
    let obs = usage::parse_usage_output(REAL_AGY_SAMPLE, "", Some(0), Some("1.5.22".into()), now).unwrap();
    rt.core.with_db_mut(|c| store::ingest_for_provider(c, PROVIDER_GEMINI, &obs, None, now)).unwrap();

    // Hide 5-hour only
    let mut s = rt.settings();
    s.gemini.show_five_hour = false;
    rt.update_settings(s).unwrap();
    let dash = rt.dashboard().await.unwrap();
    let gem = dash.providers.iter().find(|p| p.provider == PROVIDER_GEMINI).unwrap();
    assert_eq!(gem.usage.windows.len(), 1);
    assert_eq!(gem.usage.windows[0].window_type, WindowType::Weekly);
    let hist = rt.history(HistoryRange::Day).unwrap().unwrap();
    assert!(!hist.series.iter().any(|x| x.provider == PROVIDER_GEMINI && x.window_type == WindowType::FiveHour));
    assert!(hist.series.iter().any(|x| x.provider == PROVIDER_GEMINI && x.window_type == WindowType::Weekly));

    // Disable Gemini completely
    let mut s = rt.settings();
    s.gemini.enabled = false;
    rt.update_settings(s).unwrap();
    let dash = rt.dashboard().await.unwrap();
    assert!(!dash.providers.iter().any(|p| p.provider == PROVIDER_GEMINI));
    let view = rt.widget_view().unwrap();
    assert!(!view.providers.iter().any(|p| p.id == PROVIDER_GEMINI));
}

#[test]
fn tray_icon_renders_dynamic_one_two_and_three_bars() {
    let (_dir, rt) = make_runtime();
    let now = quotadock_core::time::now_ms();
    let obs = usage::parse_usage_output(REAL_AGY_SAMPLE, "", Some(0), Some("1.5.22".into()), now).unwrap();
    rt.core.with_db_mut(|c| store::ingest_for_provider(c, PROVIDER_GEMINI, &obs, None, now)).unwrap();

    // All 3 enabled -> 3 bars
    let t3 = rt.tray_status().unwrap();
    let b3 = bars_for(&t3).expect("3 bars");
    assert_eq!(b3.len(), 3);
    assert!(b3[2].is_some());
    assert_eq!(b3[2].unwrap().tone, DisplayTone::Normal);
    let img3 = render(&b3);
    assert_eq!(img3.len(), SIZE * SIZE * 4);
    // Rightmost bar (x in 23..29) has opaque fill near the bottom (y = 26)
    let alpha_3rd_bar = img3[(26 * SIZE + 25) * 4 + 3];
    assert!(alpha_3rd_bar > 200, "3rd bar should be visibly filled, got alpha {alpha_3rd_bar}");

    // Only Gemini enabled -> 1 centered bar
    let mut s = rt.settings();
    s.codex.enabled = false;
    s.claude.enabled = false;
    rt.update_settings(s).unwrap();
    let t1 = rt.tray_status().unwrap();
    let b1 = bars_for(&t1).expect("1 bar");
    assert_eq!(b1.len(), 1);
    let img1 = render(&b1);
    let alpha_center = img1[(26 * SIZE + 15) * 4 + 3];
    let alpha_left_margin = img1[(26 * SIZE + 4) * 4 + 3];
    assert!(alpha_center > 200, "single bar should be centered");
    assert_eq!(alpha_left_margin, 0, "margins outside single bar should stay transparent");
}

#[test]
fn widget_sizing_and_custom_gemini_icon_work() {
    let mut s = AppSettings::default();
    assert_eq!(WidgetRows::of(&s), WidgetRows { providers: 3, five_hour: 3 });
    assert_eq!(widget::widget_size(WidgetMode::Compact, WidgetRows::of(&s)), (224.0, 110.0));
    assert_eq!(widget::widget_size(WidgetMode::Detailed, WidgetRows::of(&s)), (224.0, 280.0));

    s.gemini.enabled = false;
    assert_eq!(WidgetRows::of(&s), WidgetRows { providers: 2, five_hour: 2 });

    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("icons")).unwrap();
    std::fs::write(dir.path().join("icons").join("gemini.svg"), "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").unwrap();
    let icons = widget::custom_icons(dir.path());
    assert!(icons.contains_key("gemini"));
}

#[test]
fn missing_agy_cli_reports_not_found_state() {
    let dir = TempDir::new().unwrap();
    let log: LogFn = Arc::new(|_| {});
    let core = Arc::new(QuotaDockCore::open(CoreConfig::with_database(dir.path().join("q.sqlite3")), log).unwrap());
    let rt = ProductRuntime::new(core).unwrap();
    rt.gemini.inject_environment_for_test(GeminiEnvironment {
        installation: None,
        version: None,
        auth: None,
        checked_at_ms: Some(quotadock_core::time::now_ms()),
        error: None,
    });
    let st = rt.gemini.status(&rt.core, true, false, quotadock_core::time::now_ms()).unwrap();
    assert_eq!(st.state, ClaudeSourceState::NotFound);
}

#[tokio::test]
#[ignore = "runs against the real locally installed `agy` CLI"]
async fn live_agy_cli_end_to_end_smoke() {
    let dir = TempDir::new().unwrap();
    let log: LogFn = Arc::new(|_| {});
    let core = Arc::new(QuotaDockCore::open(CoreConfig::with_database(dir.path().join("live.sqlite3")), log).unwrap());
    let rt = ProductRuntime::new(core).unwrap();

    let after = rt.gemini_tick(true, true).await.unwrap().expect("live gemini tick should return AfterPoll");
    let gem_line = after.tray.providers.iter().find(|p| p.provider == PROVIDER_GEMINI).expect("gemini tray line");
    assert!(gem_line.has_data, "expected real Gemini data, note={:?}", gem_line.note);
    assert!(gem_line.live, "expected live Gemini data");
    assert!(gem_line.weekly_remaining.is_some(), "expected weekly remaining %");

    let dash = rt.dashboard().await.unwrap();
    let gem = dash.providers.iter().find(|p| p.provider == PROVIDER_GEMINI).unwrap();
    assert!(gem.extra_limits.is_empty());
    println!(
        "LIVE GEMINI OK: version={:?} weekly={:?}% 5h={:?}% state={:?}",
        gem.cli_version,
        gem_line.weekly_remaining,
        gem_line.five_hour_remaining,
        gem.health.state
    );
}

