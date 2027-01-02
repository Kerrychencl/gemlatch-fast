//! Silent background Gemini Web quota fetcher and thread-safe monitor.
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::cdp::{CdpClient, CdpError, close_tab, open_tab_background_strict};
use crate::clock::Utc;

pub const GEMINI_USAGE_URL: &str = "https://gemini.google.com/usage?hl=en";
const AUTO_FAILURE_BACKOFF: Duration = Duration::from_secs(60);

const USAGE_PROBE_JS: &str = r#"(() => ({
  url: String(location.href || ""),
  readyState: String(document.readyState || ""),
  text: String((document.querySelector("main") || document.body)?.innerText || "")
}))()"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuotaWindow {
    pub used_percent: u8,
    pub remaining_percent: u8,
    pub reset_text: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuotaStatus {
    Idle,
    Ok,
    Unavailable,
    NotSignedIn,
    ChromeOffline,
    ParseError,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuotaSnapshot {
    pub status: QuotaStatus,
    pub plan: Option<String>,
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
    pub fetched_at: Option<String>,
    pub checked_at: Option<String>,
    pub refreshing: bool,
    pub deferred_reason: Option<String>,
    pub error_message: Option<String>,
}

impl QuotaSnapshot {
    pub fn idle() -> Self {
        Self {
            status: QuotaStatus::Idle,
            plan: None,
            five_hour: None,
            weekly: None,
            fetched_at: None,
            checked_at: None,
            refreshing: false,
            deferred_reason: None,
            error_message: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedGeminiUsage {
    pub plan: Option<String>,
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaFetchError {
    pub status: QuotaStatus,
    pub message: String,
}

#[derive(Default)]
struct WindowAcc {
    used_percent: Option<u8>,
    reset_text: Option<String>,
}

impl WindowAcc {
    fn finish(self) -> Option<QuotaWindow> {
        let used_percent = self.used_percent?;
        Some(QuotaWindow {
            used_percent,
            remaining_percent: 100u8.saturating_sub(used_percent),
            reset_text: self.reset_text,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UsageSection {
    None,
    FiveHour,
    Weekly,
}

fn parse_used_percent(line: &str) -> Option<u8> {
    let lower = line.to_ascii_lowercase();
    if lower.contains("limit reached") {
        return Some(100);
    }
    let pct_idx = lower.find('%')?;
    let after = lower[pct_idx + 1..].trim_start();
    let is_used = after.starts_with("used");
    let before = lower[..pct_idx].trim_end();
    let num_start = before
        .rfind(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
        .map_or(0, |idx| idx + 1);
    let num_str = &before[num_start..];
    if num_str.is_empty() {
        return None;
    }
    let parsed: f64 = num_str.parse().ok()?;
    if !parsed.is_finite() || parsed < 0.0 {
        return None;
    }
    let rounded = parsed.round().clamp(0.0, 100.0) as u8;
    if is_used || rounded == 100 {
        Some(rounded)
    } else {
        None
    }
}

pub fn parse_gemini_usage_text(raw: &str) -> Result<ParsedGeminiUsage, String> {
    let mut plan: Option<String> = None;
    let mut section = UsageSection::None;
    let mut five_hour = WindowAcc::default();
    let mut weekly = WindowAcc::default();

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();

        if section == UsageSection::None
            && plan.is_none()
            && matches!(line, "PRO" | "ULTRA" | "PLUS" | "FREE")
        {
            plan = Some(line.to_owned());
            continue;
        }

        if lower.starts_with("current usage")
            || lower.contains("5-hour")
            || lower.contains("5 hour")
        {
            section = UsageSection::FiveHour;
            continue;
        }

        if lower.starts_with("weekly limit") || lower.starts_with("weekly usage") {
            section = UsageSection::Weekly;
            continue;
        }

        let target = match section {
            UsageSection::None => continue,
            UsageSection::FiveHour => &mut five_hour,
            UsageSection::Weekly => &mut weekly,
        };

        if target.used_percent.is_none()
            && let Some(pct) = parse_used_percent(line)
        {
            target.used_percent = Some(pct);
        }

        if target.reset_text.is_none()
            && (lower.starts_with("resets ") || lower.starts_with("reset "))
        {
            target.reset_text = Some(line.to_owned());
        }
    }

    let five_hour = five_hour.finish();
    let weekly = weekly.finish();

    if five_hour.is_none() && weekly.is_none() {
        return Err("no Gemini usage quota found in page text".to_owned());
    }

    Ok(ParsedGeminiUsage {
        plan,
        five_hour,
        weekly,
    })
}

pub async fn fetch_gemini_quota(
    cdp_port: u16,
    timeout: Duration,
) -> Result<ParsedGeminiUsage, QuotaFetchError> {
    let tab = Box::pin(open_tab_background_strict(
        cdp_port,
        GEMINI_USAGE_URL,
        Duration::from_secs(6).min(timeout),
    ))
    .await
    .map_err(|err| match err {
        CdpError::Http(_) | CdpError::Ws(_) | CdpError::Closed | CdpError::Timeout { .. } => {
            QuotaFetchError {
                status: QuotaStatus::ChromeOffline,
                message: "專用 Chrome 未開啟或除錯埠無法連線".to_owned(),
            }
        }
        _ => QuotaFetchError {
            status: QuotaStatus::Unavailable,
            message: "無法在背景開啟額度頁面".to_owned(),
        },
    })?;

    let tab_id = tab.id.clone();
    let result = async {
        let Some(ws_url) = tab.web_socket_debugger_url.as_deref() else {
            return Err(QuotaFetchError {
                status: QuotaStatus::Unavailable,
                message: "無法在背景開啟額度頁面".to_owned(),
            });
        };
        let cdp = Box::pin(CdpClient::connect(ws_url, Duration::from_secs(4)))
            .await
            .map_err(|_| QuotaFetchError {
                status: QuotaStatus::ChromeOffline,
                message: "專用 Chrome 未開啟或除錯埠無法連線".to_owned(),
            })?;

        let deadline = tokio::time::Instant::now() + timeout;
        let mut complete_since: Option<tokio::time::Instant> = None;
        let mut partial: Option<ParsedGeminiUsage> = None;

        loop {
            let eval_res = cdp
                .call(
                    "Runtime.evaluate",
                    json!({
                        "expression": USAGE_PROBE_JS,
                        "returnByValue": true,
                        "awaitPromise": false,
                    }),
                    Duration::from_secs(3),
                )
                .await;

            if let Ok(raw) = eval_res
                && raw.get("exceptionDetails").is_none()
                && let Some(val) = raw.get("result").and_then(|r| r.get("value"))
            {
                let url = val.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let ready_state = val.get("readyState").and_then(|v| v.as_str()).unwrap_or("");
                let text = val.get("text").and_then(|v| v.as_str()).unwrap_or("");

                let url_lower = url.to_ascii_lowercase();
                if url_lower.contains("accounts.google.com") || url_lower.contains("signin") {
                    return Err(QuotaFetchError {
                        status: QuotaStatus::NotSignedIn,
                        message: "Gemini 帳號尚未登入".to_owned(),
                    });
                }

                if ready_state == "complete" {
                    complete_since.get_or_insert_with(tokio::time::Instant::now);
                } else {
                    complete_since = None;
                }

                if let Ok(parsed) = parse_gemini_usage_text(text) {
                    if parsed.five_hour.is_some() && parsed.weekly.is_some() {
                        return Ok(parsed);
                    }
                    partial = Some(parsed);
                }

                if let (Some(parsed), Some(since)) = (&partial, complete_since)
                    && since.elapsed() >= Duration::from_secs(2)
                {
                    return Ok(parsed.clone());
                }
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let sleep_for = (deadline - now).min(Duration::from_millis(400));
            tokio::time::sleep(sleep_for).await;
        }

        if let Some(parsed) = partial {
            return Ok(parsed);
        }

        Err(QuotaFetchError {
            status: QuotaStatus::ParseError,
            message: "額度頁面載入逾時或版面變更".to_owned(),
        })
    }
    .await;

    let _ = close_tab(cdp_port, &tab_id, Duration::from_secs(2)).await;
    result
}

struct QuotaTiming {
    last_attempt_at: Option<Instant>,
    last_success_at: Option<Instant>,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_unpoisoned<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_unpoisoned<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

struct RefreshingReset<'a> {
    state: &'a RwLock<QuotaSnapshot>,
    active: bool,
}

impl Drop for RefreshingReset<'_> {
    fn drop(&mut self) {
        if self.active {
            write_unpoisoned(self.state).refreshing = false;
        }
    }
}

pub struct QuotaMonitor {
    cdp_port: u16,
    state: RwLock<QuotaSnapshot>,
    refresh_lock: tokio::sync::Mutex<()>,
    timing: Mutex<QuotaTiming>,
}

impl QuotaMonitor {
    pub const MANUAL_COOLDOWN: Duration = Duration::from_secs(30);
    pub const AUTO_MIN_INTERVAL: Duration = Duration::from_secs(600);

    pub fn new(cdp_port: u16) -> Self {
        Self {
            cdp_port,
            state: RwLock::new(QuotaSnapshot::idle()),
            refresh_lock: tokio::sync::Mutex::new(()),
            timing: Mutex::new(QuotaTiming {
                last_attempt_at: None,
                last_success_at: None,
            }),
        }
    }

    pub fn snapshot(&self) -> QuotaSnapshot {
        read_unpoisoned(&self.state).clone()
    }

    pub async fn refresh(&self, manual: bool, is_busy: bool) -> QuotaSnapshot {
        if is_busy {
            let mut guard = write_unpoisoned(&self.state);
            guard.deferred_reason = Some("task_active".to_owned());
            return guard.clone();
        }

        let (last_attempt_at, last_success_at) = {
            let timing = lock_unpoisoned(&self.timing);
            (timing.last_attempt_at, timing.last_success_at)
        };
        let now = Instant::now();
        if manual {
            let mut guard = write_unpoisoned(&self.state);
            if guard.status == QuotaStatus::Ok
                && last_attempt_at
                    .is_some_and(|t| now.saturating_duration_since(t) < Self::MANUAL_COOLDOWN)
            {
                guard.deferred_reason = Some("cooldown".to_owned());
                return guard.clone();
            }
        } else {
            let within_success = last_success_at
                .is_some_and(|t| now.saturating_duration_since(t) < Self::AUTO_MIN_INTERVAL);
            let within_attempt = last_attempt_at
                .is_some_and(|t| now.saturating_duration_since(t) < AUTO_FAILURE_BACKOFF);
            if within_success || within_attempt {
                return self.snapshot();
            }
        }

        let Ok(_refresh_guard) = self.refresh_lock.try_lock() else {
            let mut snap = self.snapshot();
            snap.refreshing = true;
            return snap;
        };

        {
            let mut guard = write_unpoisoned(&self.state);
            guard.refreshing = true;
            guard.deferred_reason = None;
        }
        let mut reset_guard = RefreshingReset {
            state: &self.state,
            active: true,
        };
        {
            let mut timing = lock_unpoisoned(&self.timing);
            timing.last_attempt_at = Some(Instant::now());
        }

        let outcome = Box::pin(fetch_gemini_quota(self.cdp_port, Duration::from_secs(12))).await;
        let checked_at = Utc::now().to_rfc3339();
        reset_guard.active = false;

        match outcome {
            Ok(parsed) => {
                {
                    let mut timing = lock_unpoisoned(&self.timing);
                    timing.last_success_at = Some(Instant::now());
                }
                let mut guard = write_unpoisoned(&self.state);
                guard.status = QuotaStatus::Ok;
                guard.plan = parsed.plan;
                guard.five_hour = parsed.five_hour;
                guard.weekly = parsed.weekly;
                guard.fetched_at = Some(checked_at.clone());
                guard.checked_at = Some(checked_at);
                guard.refreshing = false;
                guard.deferred_reason = None;
                guard.error_message = None;
                guard.clone()
            }
            Err(err) => {
                let mut guard = write_unpoisoned(&self.state);
                guard.refreshing = false;
                guard.checked_at = Some(checked_at);
                guard.deferred_reason = None;
                guard.error_message = Some(err.message);
                if guard.five_hour.is_some() || guard.weekly.is_some() {
                    guard.status = QuotaStatus::Ok;
                } else {
                    guard.status = err.status;
                }
                guard.clone()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_live_gemini_usage_text() {
        let raw = [
            "Gemini",
            "Usage limits",
            "PRO",
            "Your plan's limits reset on a rolling basis.",
            "Updated just now",
            "Current usage",
            "info",
            "10% used",
            "Resets at 1:38 AM",
            "Weekly limit",
            "Resets Jan 9 at 7:38 PM",
            "1% used",
        ]
        .join("\n");

        let parsed = parse_gemini_usage_text(&raw).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("PRO"));
        assert_eq!(
            parsed.five_hour,
            Some(QuotaWindow {
                used_percent: 10,
                remaining_percent: 90,
                reset_text: Some("Resets at 1:38 AM".to_owned()),
            })
        );
        assert_eq!(
            parsed.weekly,
            Some(QuotaWindow {
                used_percent: 1,
                remaining_percent: 99,
                reset_text: Some("Resets Jan 9 at 7:38 PM".to_owned()),
            })
        );
    }

    #[test]
    fn parses_reversed_line_order_and_missing_reset() {
        let raw = [
            "ULTRA",
            "Current usage",
            "Resets at 11:00 PM",
            "42% used",
            "Weekly usage",
            "8% used",
        ]
        .join("\n");

        let parsed = parse_gemini_usage_text(&raw).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("ULTRA"));
        assert_eq!(
            parsed.five_hour,
            Some(QuotaWindow {
                used_percent: 42,
                remaining_percent: 58,
                reset_text: Some("Resets at 11:00 PM".to_owned()),
            })
        );
        assert_eq!(
            parsed.weekly,
            Some(QuotaWindow {
                used_percent: 8,
                remaining_percent: 92,
                reset_text: None,
            })
        );
    }

    #[test]
    fn parses_limit_reached_and_decimal_rounding() {
        let raw = [
            "PLUS",
            "5-hour usage",
            "Limit reached",
            "Resets at 3:15 PM",
            "Weekly limit",
            "12.6% used",
        ]
        .join("\n");

        let parsed = parse_gemini_usage_text(&raw).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("PLUS"));
        assert_eq!(
            parsed.five_hour,
            Some(QuotaWindow {
                used_percent: 100,
                remaining_percent: 0,
                reset_text: Some("Resets at 3:15 PM".to_owned()),
            })
        );
        assert_eq!(
            parsed.weekly,
            Some(QuotaWindow {
                used_percent: 13,
                remaining_percent: 87,
                reset_text: None,
            })
        );
    }

    #[test]
    fn rejects_login_or_unrelated_text() {
        let login = "Sign in\nUse your Google Account\nNext\n";
        assert!(parse_gemini_usage_text(login).is_err());
        assert!(parse_gemini_usage_text("   \n\n  ").is_err());
    }

    #[tokio::test]
    async fn monitor_busy_deferral_and_manual_cooldown_preserve_cached_state() {
        let monitor = QuotaMonitor::new(9222);
        let cached_5h = QuotaWindow {
            used_percent: 25,
            remaining_percent: 75,
            reset_text: Some("Resets at 4:00 PM".to_owned()),
        };
        let cached_wk = QuotaWindow {
            used_percent: 10,
            remaining_percent: 90,
            reset_text: Some("Resets Jan 9 at 7:38 PM".to_owned()),
        };
        {
            let mut st = write_unpoisoned(&monitor.state);
            st.status = QuotaStatus::Ok;
            st.plan = Some("PRO".to_owned());
            st.five_hour = Some(cached_5h.clone());
            st.weekly = Some(cached_wk.clone());
            st.fetched_at = Some("2027-01-02T00:00:00Z".to_owned());
        }
        {
            let mut timing = lock_unpoisoned(&monitor.timing);
            timing.last_attempt_at = Some(Instant::now());
            timing.last_success_at = Some(Instant::now());
        }

        let busy_snap = monitor.refresh(true, true).await;
        assert_eq!(busy_snap.status, QuotaStatus::Ok);
        assert_eq!(busy_snap.deferred_reason.as_deref(), Some("task_active"));
        assert_eq!(busy_snap.five_hour, Some(cached_5h.clone()));
        assert_eq!(busy_snap.weekly, Some(cached_wk.clone()));
        assert_eq!(busy_snap.plan.as_deref(), Some("PRO"));
        assert_eq!(
            busy_snap.fetched_at.as_deref(),
            Some("2027-01-02T00:00:00Z")
        );

        let cooldown_snap = monitor.refresh(true, false).await;
        assert_eq!(cooldown_snap.status, QuotaStatus::Ok);
        assert_eq!(cooldown_snap.deferred_reason.as_deref(), Some("cooldown"));
        assert_eq!(cooldown_snap.five_hour, Some(cached_5h));
        assert_eq!(cooldown_snap.weekly, Some(cached_wk));
    }
}
