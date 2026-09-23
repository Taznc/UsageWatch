use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use tokio::time::{Duration, Instant};

use crate::credentials_cache::CredentialsCache;
use crate::models::{BillingInfo, CodexUsageData, CursorUsageData, PeakHoursStatus, UsageData};
use crate::commands;

#[derive(Debug, Clone, serde::Serialize)]
pub struct UsageUpdate {
    pub data: Option<UsageData>,
    pub error: Option<String>,
    pub timestamp: String,
    pub peak_hours: Option<PeakHoursStatus>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CodexUpdate {
    pub data: Option<CodexUsageData>,
    pub error: Option<String>,
    pub timestamp: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CursorUpdate {
    pub data: Option<CursorUsageData>,
    pub error: Option<String>,
    pub timestamp: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BillingUpdate {
    pub data: Option<BillingInfo>,
    pub error: Option<String>,
    pub timestamp: String,
}

async fn fetch_billing_update(cache: &CredentialsCache) -> Option<BillingUpdate> {
    let (session_key, org_id) = match (cache.get_session_key(), cache.get_org_id()) {
        (Some(sk), Some(oid)) => (sk, oid),
        _ => return None,
    };
    match commands::usage::fetch_billing(session_key, org_id).await {
        Ok(info) => Some(BillingUpdate {
            data: Some(info),
            error: None,
            timestamp: chrono::Utc::now().to_rfc3339(),
        }),
        Err(e) => Some(BillingUpdate {
            data: None,
            error: Some(e),
            timestamp: chrono::Utc::now().to_rfc3339(),
        }),
    }
}

async fn fetch_claude_update(app: &AppHandle, cache: &CredentialsCache) -> Option<UsageUpdate> {
    let auth_method = cache.get_claude_auth_method();

    let usage_result: Result<UsageData, String> = if auth_method == "oauth" {
        let oauth_result = match commands::claude_oauth::get_claude_oauth_token().await {
            Ok(token) => commands::usage::fetch_usage_oauth(&token).await,
            Err(e) => Err(e),
        };
        // If OAuth failed but session_key + org_id exist, fall back silently
        // and switch the in-memory auth method so future ticks skip OAuth entirely.
        match oauth_result {
            Ok(mut data) => {
                if data.needs_window_supplement() {
                    if let (Some(sk), Some(oid)) = (cache.get_session_key(), cache.get_org_id()) {
                        match fetch_usage_internal(&sk, &oid).await {
                            Ok(fallback) => {
                                data.fill_missing_from(fallback);
                            }
                            Err(e) => {
                                let now = chrono::Local::now().format("%H:%M:%S");
                                eprintln!(
                                    "[{now}][Claude] Session-key supplemental usage fetch failed: {e}"
                                );
                            }
                        }
                    }
                }
                Ok(data)
            }
            Err(oauth_err) => match (cache.get_session_key(), cache.get_org_id()) {
                (Some(sk), Some(oid)) => {
                    let now = chrono::Local::now().format("%H:%M:%S");
                    eprintln!("[{now}][Claude] OAuth failed, switching to session_key");
                    let fallback = fetch_usage_internal(&sk, &oid).await;
                    if fallback.is_ok() {
                        cache.set_claude_auth_method("session_key".to_string());
                        if let Err(e) =
                            commands::credentials::save_to_store(app, "claude_auth_method", "session_key")
                        {
                            eprintln!(
                                "[{now}][Claude] Failed to persist session_key auth fallback: {e}"
                            );
                        }
                    }
                    fallback
                }
                _ => Err(oauth_err),
            },
        }
    } else {
        let (session_key, org_id) = match (cache.get_session_key(), cache.get_org_id()) {
            (Some(sk), Some(oid)) => (sk, oid),
            _ => return None,
        };
        fetch_usage_internal(&session_key, &org_id).await
    };

    let peak_hours = commands::usage::fetch_peak_hours().await;

    Some(match usage_result {
        Ok(data) => UsageUpdate {
            data: Some(data),
            error: None,
            timestamp: chrono::Utc::now().to_rfc3339(),
            peak_hours,
        },
        Err(e) => UsageUpdate {
            data: None,
            error: Some(e),
            timestamp: chrono::Utc::now().to_rfc3339(),
            peak_hours,
        },
    })
}

async fn fetch_codex_update(cache: &CredentialsCache) -> CodexUpdate {
    let browser_cookie = cache.get_codex_browser_cookie();
    let manual_token = cache.get_codex_manual_token();
    match commands::codex::fetch_codex_usage_with_fallbacks(browser_cookie, manual_token).await {
        Ok(data) => CodexUpdate {
            data: Some(data),
            error: None,
            timestamp: chrono::Utc::now().to_rfc3339(),
        },
        Err(e) => {
            eprintln!("[{}][Codex] Usage fetch failed: {e}", chrono::Local::now().format("%H:%M:%S"));
            CodexUpdate {
                data: None,
                error: Some(e),
                timestamp: chrono::Utc::now().to_rfc3339(),
            }
        }
    }
}

async fn fetch_cursor_update(cache: &CredentialsCache) -> CursorUpdate {
    let manual_token = cache.get_cursor_manual_token();
    match commands::cursor::fetch_cursor_usage_internal(manual_token).await {
        Ok(data) => CursorUpdate {
            data: Some(data),
            error: None,
            timestamp: chrono::Utc::now().to_rfc3339(),
        },
        Err(e) => {
            eprintln!("[{}][Cursor] Usage fetch failed: {e}", chrono::Local::now().format("%H:%M:%S"));
            CursorUpdate {
                data: None,
                error: Some(e),
                timestamp: chrono::Utc::now().to_rfc3339(),
            }
        }
    }
}

/// Merge a poll tick's result into the shared cache: a successful fetch always
/// replaces the cache, but a failed fetch (`data: None`) keeps the previous
/// successful payload in place instead of blanking it, and stamps the new
/// error/timestamp onto it so staleness is still visible to the UI.
/// This prevents a single failed tick — e.g. after sleep/wake, a network
/// blip, or an auth hiccup — from freezing the tray on a stale percentage
/// (potentially reading "100%" long after the window actually reset) with
/// no indication anything went wrong.
fn merge_usage_update<T: Clone>(
    slot: &Arc<Mutex<Option<T>>>,
    incoming: &T,
) where
    T: HasPayload,
{
    let mut lock = slot.lock().unwrap();
    if incoming.has_data() {
        *lock = Some(incoming.clone());
        return;
    }
    match lock.as_mut() {
        Some(existing) if existing.has_data() => {
            existing.set_error_and_timestamp(incoming.error(), incoming.timestamp());
        }
        _ => {
            *lock = Some(incoming.clone());
        }
    }
}

trait HasPayload {
    fn has_data(&self) -> bool;
    fn error(&self) -> Option<String>;
    fn timestamp(&self) -> String;
    fn set_error_and_timestamp(&mut self, error: Option<String>, timestamp: String);
}

impl HasPayload for UsageUpdate {
    fn has_data(&self) -> bool {
        self.data.is_some()
    }
    fn error(&self) -> Option<String> {
        self.error.clone()
    }
    fn timestamp(&self) -> String {
        self.timestamp.clone()
    }
    fn set_error_and_timestamp(&mut self, error: Option<String>, timestamp: String) {
        self.error = error;
        self.timestamp = timestamp;
    }
}

impl HasPayload for CodexUpdate {
    fn has_data(&self) -> bool {
        self.data.is_some()
    }
    fn error(&self) -> Option<String> {
        self.error.clone()
    }
    fn timestamp(&self) -> String {
        self.timestamp.clone()
    }
    fn set_error_and_timestamp(&mut self, error: Option<String>, timestamp: String) {
        self.error = error;
        self.timestamp = timestamp;
    }
}

impl HasPayload for CursorUpdate {
    fn has_data(&self) -> bool {
        self.data.is_some()
    }
    fn error(&self) -> Option<String> {
        self.error.clone()
    }
    fn timestamp(&self) -> String {
        self.timestamp.clone()
    }
    fn set_error_and_timestamp(&mut self, error: Option<String>, timestamp: String) {
        self.error = error;
        self.timestamp = timestamp;
    }
}

/// Fetches Claude, Codex, and Cursor usage concurrently, updates caches, emits events, and refreshes the tray.
pub async fn poll_all_providers(
    app: &AppHandle,
    cache: &CredentialsCache,
    latest_usage: &Arc<Mutex<Option<UsageUpdate>>>,
    latest_codex: &Arc<Mutex<Option<CodexUpdate>>>,
    latest_cursor: &Arc<Mutex<Option<CursorUpdate>>>,
    latest_billing: &Arc<Mutex<Option<BillingUpdate>>>,
) {
    let (claude_opt, codex_update, cursor_update, billing_opt) = tokio::join!(
        async {
            match tokio::time::timeout(
                Duration::from_secs(30),
                fetch_claude_update(app, cache),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    eprintln!("[poll] Claude fetch timed out after 30s");
                    None
                }
            }
        },
        async {
            match tokio::time::timeout(
                Duration::from_secs(30),
                fetch_codex_update(cache),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    eprintln!("[poll] Codex fetch timed out after 30s");
                    CodexUpdate {
                        data: None,
                        error: Some("Fetch timed out".to_string()),
                        timestamp: chrono::Utc::now().to_rfc3339(),
                    }
                }
            }
        },
        async {
            match tokio::time::timeout(
                Duration::from_secs(30),
                fetch_cursor_update(cache),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    eprintln!("[poll] Cursor fetch timed out after 30s");
                    CursorUpdate {
                        data: None,
                        error: Some("Fetch timed out".to_string()),
                        timestamp: chrono::Utc::now().to_rfc3339(),
                    }
                }
            }
        },
        async {
            match tokio::time::timeout(
                Duration::from_secs(30),
                fetch_billing_update(cache),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    eprintln!("[poll] Billing fetch timed out after 30s");
                    None
                }
            }
        },
    );

    if let Some(update) = claude_opt {
        merge_usage_update(&latest_usage, &update);
        let _ = app.emit("usage-update", &update);
    }

    merge_usage_update(&latest_codex, &codex_update);
    let _ = app.emit("codex-update", &codex_update);

    merge_usage_update(&latest_cursor, &cursor_update);
    let _ = app.emit("cursor-update", &cursor_update);

    if let Some(update) = billing_opt {
        *latest_billing.lock().unwrap() = Some(update);
    }

    crate::tray_state::refresh_tray();
}

async fn fetch_usage_internal(session_key: &str, org_id: &str) -> Result<UsageData, String> {
    let client = crate::http_client::HTTP_CLIENT.clone();
    let url = format!("https://claude.ai/api/organizations/{}/usage", org_id);

    let response = client
        .get(&url)
        .header("cookie", commands::usage::claude_cookie_header(session_key))
        .header("content-type", "application/json")
        .header("user-agent", crate::USER_AGENT)
        .send()
        .await
        .map_err(|e| format!("Request failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("API returned status {}", response.status()));
    }

    let text = response
        .text()
        .await
        .map_err(|e| format!("Failed to read response: {}", e))?;

    let mut usage: UsageData = serde_json::from_str(&text)
        .map_err(|e| {
            eprintln!(
                "[poll] Failed to parse Claude usage data: {e}. Raw (first 500B): {}",
                &text[..text.len().min(500)]
            );
            format!("Failed to parse usage data: {e}")
        })?;
    usage.normalize_aliases();
    Ok(usage)
}

/// Single background loop: one aligned tick for all providers (parallel fetches), same interval as user settings.
pub fn start_unified_polling(
    app: &AppHandle,
    poll_interval: Arc<Mutex<u64>>,
    cache: Arc<CredentialsCache>,
    latest_usage: Arc<Mutex<Option<UsageUpdate>>>,
    latest_codex: Arc<Mutex<Option<CodexUpdate>>>,
    latest_cursor: Arc<Mutex<Option<CursorUpdate>>>,
    latest_billing: Arc<Mutex<Option<BillingUpdate>>>,
) {
    let app_handle = app.clone();

    tauri::async_runtime::spawn(async move {
        // Let tray and credential store finish settling, then refresh all providers once at startup.
        tokio::time::sleep(Duration::from_millis(400)).await;

        let mut next_tick = Instant::now();

        loop {
            let secs = { *poll_interval.lock().unwrap() };
            if secs == 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                next_tick = Instant::now();
                continue;
            }

            // Align to the configured interval even if a poll runs long.
            tokio::time::sleep_until(next_tick).await;

            poll_all_providers(
                &app_handle,
                cache.as_ref(),
                &latest_usage,
                &latest_codex,
                &latest_cursor,
                &latest_billing,
            )
            .await;

            next_tick += Duration::from_secs(secs);
            if next_tick <= Instant::now() {
                next_tick = Instant::now();
            }
        }
    });
}
