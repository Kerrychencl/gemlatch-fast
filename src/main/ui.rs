use std::collections::BTreeMap;

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use gemlatch::clock::{DateTime, Utc};
use gemlatch::guard::truncate_utf8;
use gemlatch::sandbox::strip_verbatim_prefix;
use gemlatch::task_bus::{TaskSnapshot, TaskStatus, TaskTelemetry, ToolUsageStat};
use serde_json::{Value, json};

use super::server::LocalAppState;

const UI_TASK_LIMIT: usize = 12;
const UI_PROMPT_PREVIEW_BYTES: usize = 160;
const UI_PROMPT_SUMMARY_BYTES: usize = 140;
const UI_PROMPT_FULL_BYTES: usize = 4096;
const UI_RECENT_TOOLS_LIMIT: usize = 10;

pub(super) fn routes() -> Router<LocalAppState> {
    Router::new()
        .route("/ui", get(ui_page))
        .route("/ui/state", get(ui_state))
        .route("/ui/quota/refresh", post(ui_quota_refresh))
}

async fn ui_quota_refresh(State(state): State<LocalAppState>) -> Json<Value> {
    let tools = state.manager.current_tools();
    let bus = tools.task_bus();
    let is_busy = bus
        .as_ref()
        .is_some_and(|b| b.active_task_count() > 0 || b.in_flight_calls() > 0);
    let quota = state.quota.clone();
    let snap = tokio::spawn(async move { Box::pin(quota.refresh(true, is_busy)).await })
        .await
        .unwrap_or_else(|_| state.quota.snapshot());
    Json(json!({
        "status": "ok",
        "quota": snap,
    }))
}

async fn ui_page() -> Response {
    let mut response = (StatusCode::OK, UI_HTML).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'",
        ),
    );
    response
}

async fn ui_state(State(state): State<LocalAppState>) -> Json<Value> {
    let tools = state.manager.current_tools();
    let bus = tools.task_bus();
    let now_dt = Utc::now();

    let mut task_views = Vec::new();
    let mut total_calls = 0u64;
    let mut total_errors = 0u64;
    let mut fast_tool_calls = 0u64;
    let mut legacy_search_calls = 0u64;
    let mut completed_elapsed_sum = 0u64;
    let mut completed_elapsed_count = 0u64;
    let mut agg_by_tool: BTreeMap<String, ToolUsageStat> = BTreeMap::new();

    if let Some(bus) = &bus {
        for raw_snap in bus.recent_snapshots(UI_TASK_LIMIT) {
            let snap = bus.public_snapshot(raw_snap);
            let touched_files = merge_touched_files(&snap);
            let phase = infer_phase(&snap, &touched_files);
            let telemetry = resolve_telemetry(&snap);

            if let Some(tel) = &telemetry {
                total_calls = total_calls.saturating_add(tel.total_calls);
                total_errors = total_errors.saturating_add(tel.total_errors);
                for (tool, stat) in &tel.by_tool {
                    if is_fast_tool(tool) {
                        fast_tool_calls = fast_tool_calls.saturating_add(stat.calls);
                    } else if tool == "code_search" {
                        legacy_search_calls = legacy_search_calls.saturating_add(stat.calls);
                    }
                    let entry = agg_by_tool.entry(tool.clone()).or_default();
                    entry.calls = entry.calls.saturating_add(stat.calls);
                    entry.errors = entry.errors.saturating_add(stat.errors);
                    entry.total_duration_ms = entry
                        .total_duration_ms
                        .saturating_add(stat.total_duration_ms);
                    entry.max_duration_ms = entry.max_duration_ms.max(stat.max_duration_ms);
                }
            }

            let end_dt = snap
                .task
                .completed_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .unwrap_or(now_dt);
            let elapsed_sec = seconds_between(Some(&snap.task.created_at), end_dt);
            if matches!(
                snap.task.status,
                TaskStatus::Completed | TaskStatus::CompletedUnreported
            ) && let Some(sec) = elapsed_sec
            {
                completed_elapsed_sum = completed_elapsed_sum.saturating_add(sec);
                completed_elapsed_count = completed_elapsed_count.saturating_add(1);
            }
            let idle_sec = if snap.task.status.is_terminal() {
                None
            } else {
                let anchor = snap
                    .mcp_heartbeat
                    .last_activity_at
                    .as_deref()
                    .or(snap.task.claimed_at.as_deref())
                    .or(Some(snap.task.created_at.as_str()));
                seconds_between(anchor, now_dt)
            };

            let progress = snap
                .mcp_heartbeat
                .progress
                .as_ref()
                .or(snap.task.progress.as_ref());
            let recent_start = snap
                .mcp_heartbeat
                .recent_tools
                .len()
                .saturating_sub(UI_RECENT_TOOLS_LIMIT);
            let recent_tools = &snap.mcp_heartbeat.recent_tools[recent_start..];
            let prompt_trimmed = snap.task.prompt.trim();
            let prompt_preview = truncate_utf8(prompt_trimmed, UI_PROMPT_PREVIEW_BYTES, "...");
            let prompt_summary = summarize_prompt(prompt_trimmed);
            let prompt_full = truncate_utf8(prompt_trimmed, UI_PROMPT_FULL_BYTES, "...");
            let prompt_normalized = prompt_trimmed
                .trim_start_matches(|ch: char| matches!(ch, '#' | '-' | '*') || ch.is_whitespace())
                .trim();
            let prompt_truncated = prompt_trimmed.contains('\n')
                || prompt_normalized.len() > prompt_summary.len()
                || prompt_trimmed.len() > UI_PROMPT_FULL_BYTES;

            task_views.push(json!({
                "task_id": snap.task.task_id,
                "status": snap.task.status,
                "phase": phase,
                "prompt_preview": prompt_preview,
                "prompt_summary": prompt_summary,
                "prompt_full": prompt_full,
                "prompt_truncated": prompt_truncated,
                "created_at": snap.task.created_at,
                "claimed_at": snap.task.claimed_at,
                "completed_at": snap.task.completed_at,
                "last_activity_at": snap.mcp_heartbeat.last_activity_at,
                "elapsed_sec": elapsed_sec,
                "idle_sec": idle_sec,
                "in_flight_calls": snap.mcp_heartbeat.in_flight_calls,
                "acceptance_attempts": snap.task.acceptance_attempts,
                "acceptance_in_flight": snap.mcp_heartbeat.acceptance_in_flight,
                "touched_files": touched_files,
                "progress": progress,
                "recent_tools": recent_tools,
                "telemetry": telemetry,
            }));
        }
    }

    let avg_completed_sec = completed_elapsed_sum.checked_div(completed_elapsed_count);

    let mut by_tool: Vec<(String, ToolUsageStat)> = agg_by_tool.into_iter().collect();
    by_tool.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then_with(|| a.0.cmp(&b.0)));
    let by_tool_json: Vec<Value> = by_tool
        .into_iter()
        .map(|(tool, stat)| {
            let avg_ms = stat.total_duration_ms.checked_div(stat.calls).unwrap_or(0);
            json!({
                "tool": tool,
                "calls": stat.calls,
                "errors": stat.errors,
                "avg_ms": avg_ms,
                "max_ms": stat.max_duration_ms,
            })
        })
        .collect();

    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "root": strip_verbatim_prefix(tools.root()).display().to_string(),
        "delegate": bus.is_some(),
        "in_flight_calls": bus.as_ref().map_or(0, |b| b.in_flight_calls()),
        "active_task_ids": bus.as_ref().map_or_else(Vec::new, |b| b.active_task_ids()),
        "now": now_dt.to_rfc3339(),
        "quota": state.quota.snapshot(),
        "tasks": task_views,
        "tool_summary": {
            "total_calls": total_calls,
            "total_errors": total_errors,
            "fast_tool_calls": fast_tool_calls,
            "legacy_search_calls": legacy_search_calls,
            "avg_completed_sec": avg_completed_sec,
            "by_tool": by_tool_json,
        },
    }))
}

fn summarize_prompt(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let cleaned = first_line
        .trim_start_matches(|ch: char| matches!(ch, '#' | '-' | '*') || ch.is_whitespace())
        .trim();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf8(&collapsed, UI_PROMPT_SUMMARY_BYTES, "...")
}

fn is_fast_tool(tool: &str) -> bool {
    matches!(
        tool,
        "batch_search" | "code_outline" | "run_checks" | "batch_read"
    )
}

fn seconds_between(start: Option<&str>, end: DateTime<Utc>) -> Option<u64> {
    let parsed = DateTime::parse_from_rfc3339(start?).ok()?;
    let ms = end.signed_duration_since(parsed).num_milliseconds();
    Some((ms.max(0) / 1000) as u64)
}

fn merge_touched_files(snap: &TaskSnapshot) -> Vec<String> {
    let mut merged = Vec::new();
    for path in &snap.mcp_heartbeat.touched_files {
        if !merged.iter().any(|existing| existing == path) {
            merged.push(path.clone());
        }
    }
    if let Some(report) = &snap.task.report {
        for path in &report.changed_files {
            if !merged.iter().any(|existing| existing == path) {
                merged.push(path.clone());
            }
        }
    }
    merged
}

fn resolve_telemetry(snap: &TaskSnapshot) -> Option<TaskTelemetry> {
    if snap.task.status.is_terminal() {
        snap.task
            .telemetry
            .clone()
            .or_else(|| snap.mcp_heartbeat.telemetry_snapshot())
    } else {
        snap.mcp_heartbeat
            .telemetry_snapshot()
            .or_else(|| snap.task.telemetry.clone())
    }
}

fn infer_phase(snap: &TaskSnapshot, touched_files: &[String]) -> &'static str {
    match snap.task.status {
        TaskStatus::Completed | TaskStatus::CompletedUnreported => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::NeedsInput | TaskStatus::NeedsHuman => "needs_input",
        TaskStatus::TimedOut => "timed_out",
        TaskStatus::Cancelled => "cancelled",
        TaskStatus::RateLimited => "rate_limited",
        TaskStatus::Pending | TaskStatus::Claimed | TaskStatus::Running => {
            let hb = &snap.mcp_heartbeat;
            let recent_last = hb.recent_tools.last().map(|t| t.tool.as_str());
            let last_tool = hb.last_tool_name.as_deref().or(recent_last);
            if hb.acceptance_in_flight > 0
                || matches!(last_tool, Some("run_checks" | "scoped_exec"))
            {
                "verifying"
            } else if !touched_files.is_empty()
                || matches!(last_tool, Some("safe_patch" | "rollback_last"))
            {
                "editing"
            } else if snap.task.status == TaskStatus::Running
                || hb.total_calls_for_task > 0
                || hb.completed_calls > 0
            {
                "exploring"
            } else if snap.task.status == TaskStatus::Claimed {
                "claimed"
            } else {
                "pending"
            }
        }
    }
}

const UI_HTML: &str = r##"<!doctype html>
<html lang="zh-Hant">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>GemLatch 本機監控</title>
<script id="theme-init">try{var s=localStorage.getItem("gemlatch-color-scheme");if(s==="light"||s==="dark"){document.querySelector('meta[name="color-scheme"]').content=s;document.documentElement.dataset.theme=s;document.documentElement.style.colorScheme=s;}}catch(e){void e;}</script>
<style>
:root {
  color-scheme: light dark;
  --bg: #F7F7F5;
  --surface: #FFFFFF;
  --surface-subtle: #F1F2F0;
  --border: #E5E7E4;
  --border-strong: #CFD4CE;
  --ink: #16181A;
  --ink-muted: #5C636E;
  --accent: #0F766E;
  --accent-ink: #FFFFFF;
  --accent-soft: #E6F4F1;
  --ok: #15803D;
  --ok-bg: #DCFCE7;
  --warn: #B45309;
  --warn-bg: #FEF3C7;
  --danger: #B91C1C;
  --danger-bg: #FEE2E2;
  --fs-xs: 12px;
  --fs-sm: 13px;
  --fs-md: 15px;
  --fs-lg: 18px;
  --r-panel: 12px;
  --r-control: 6px;
  --font-sans: system-ui, -apple-system, "Segoe UI", "Noto Sans TC", "Microsoft JhengHei", sans-serif;
  --font-mono: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
}
@media (prefers-color-scheme: dark) {
  :root:not([data-theme="light"]) {
    color-scheme: dark;
    --bg: #111315;
    --surface: #181B1F;
    --surface-subtle: #20242B;
    --border: #2A2F37;
    --border-strong: #3B424E;
    --ink: #F2F4F7;
    --ink-muted: #9BA3AF;
    --accent: #2DD4BF;
    --accent-ink: #062420;
    --accent-soft: #132C2A;
    --ok: #4ADE80;
    --ok-bg: #13281B;
    --warn: #F59E0B;
    --warn-bg: #2B2111;
    --danger: #F87171;
    --danger-bg: #2E1517;
  }
}
:root[data-theme="dark"] {
  color-scheme: dark;
  --bg: #111315;
  --surface: #181B1F;
  --surface-subtle: #20242B;
  --border: #2A2F37;
  --border-strong: #3B424E;
  --ink: #F2F4F7;
  --ink-muted: #9BA3AF;
  --accent: #2DD4BF;
  --accent-ink: #062420;
  --accent-soft: #132C2A;
  --ok: #4ADE80;
  --ok-bg: #13281B;
  --warn: #F59E0B;
  --warn-bg: #2B2111;
  --danger: #F87171;
  --danger-bg: #2E1517;
}
:root[data-theme="light"] { color-scheme: light; }
*, *::before, *::after { box-sizing: border-box; }
body {
  margin: 0;
  font-family: var(--font-sans);
  font-size: var(--fs-md);
  line-height: 1.5;
  background: var(--bg);
  color: var(--ink);
  accent-color: var(--accent);
  -webkit-font-smoothing: antialiased;
}
button { font: inherit; color: inherit; }
:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
.mono { font-family: var(--font-mono); }
.tnum { font-variant-numeric: tabular-nums; }

.top-bar {
  position: sticky;
  top: 0;
  z-index: 10;
  background: var(--surface);
  border-bottom: 1px solid var(--border);
}
.top-bar-grid {
  max-width: 1040px;
  margin: 0 auto;
  padding: 10px 20px 0;
  display: grid;
  grid-template-columns: auto minmax(260px, 480px) auto;
  grid-template-areas:
    "brand quota theme"
    "tabs  quota theme";
  align-items: center;
  justify-content: space-between;
  gap: 4px 20px;
}
.brand-group {
  grid-area: brand;
  align-self: end;
  display: flex;
  align-items: center;
  gap: 12px;
  min-width: 0;
}
.brand {
  margin: 0;
  font-size: var(--fs-lg);
  font-weight: 700;
  letter-spacing: -0.02em;
  white-space: nowrap;
}
.conn-pill {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: var(--fs-xs);
  color: var(--ink-muted);
  white-space: nowrap;
}
.conn-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--ink-muted);
  flex-shrink: 0;
}
.conn-dot.live { background: var(--ok); }
.conn-dot.err { background: var(--danger); }

.quota-panel {
  grid-area: quota;
  justify-self: center;
  width: 100%;
  margin-bottom: 8px;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  background: var(--surface-subtle);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 7px 12px;
  min-width: 0;
}
.quota-main {
  flex: 1 1 auto;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 5px;
}
.quota-row {
  display: grid;
  grid-template-columns: 52px minmax(48px, 1fr) auto auto;
  align-items: center;
  gap: 7px;
  font-size: var(--fs-xs);
  line-height: 1.25;
}
.quota-label {
  color: var(--ink-muted);
  font-weight: 600;
  white-space: nowrap;
}
.quota-track {
  height: 6px;
  border-radius: 999px;
  background: var(--border);
  overflow: hidden;
  min-width: 40px;
}
.quota-fill {
  height: 100%;
  border-radius: 999px;
  background: var(--ok);
  transition: width 220ms ease, background-color 220ms ease;
}
.quota-fill.warn { background: var(--warn); }
.quota-fill.danger { background: var(--danger); }
.quota-pct {
  font-weight: 700;
  color: var(--ink);
  white-space: nowrap;
}
.quota-pct.warn { color: var(--warn); }
.quota-pct.danger { color: var(--danger); }
.quota-reset {
  color: var(--ink-muted);
  font-size: 11px;
  white-space: nowrap;
}
.quota-side {
  display: flex;
  flex-direction: column;
  align-items: flex-end;
  gap: 4px;
  flex-shrink: 0;
}
.quota-actions {
  display: flex;
  align-items: center;
  gap: 5px;
}
.quota-plan {
  display: inline-block;
  padding: 1px 6px;
  border-radius: 5px;
  background: var(--accent-soft);
  color: var(--accent);
  font-size: 11px;
  font-weight: 700;
  letter-spacing: 0.02em;
  line-height: 1.4;
}
.quota-plan[hidden] { display: none; }
.quota-refresh-btn {
  padding: 2px 8px;
  border: 1px solid var(--border-strong);
  border-radius: var(--r-control);
  background: var(--surface);
  color: var(--ink);
  font-size: 11px;
  font-weight: 600;
  cursor: pointer;
  white-space: nowrap;
  transition: background-color 120ms ease, border-color 120ms ease, color 120ms ease;
}
.quota-refresh-btn:hover:not(:disabled) {
  border-color: var(--accent);
  color: var(--accent);
}
.quota-refresh-btn:disabled {
  opacity: 0.6;
  cursor: default;
}
.quota-hint {
  font-size: 11px;
  color: var(--warn);
  white-space: nowrap;
  max-width: 120px;
  overflow: hidden;
  text-overflow: ellipsis;
}
.quota-hint[hidden] { display: none; }
.quota-empty {
  font-size: var(--fs-xs);
  color: var(--ink-muted);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.quota-empty.err { color: var(--danger); }

.segmented {
  grid-area: theme;
  align-self: start;
  justify-self: end;
  margin-top: 2px;
  display: inline-flex;
  padding: 3px;
  border-radius: 10px;
  background: var(--surface-subtle);
  border: 1px solid var(--border);
  gap: 2px;
  flex-shrink: 0;
}
.seg-btn {
  padding: 4px 10px;
  border: 1px solid transparent;
  border-radius: 7px;
  background: transparent;
  color: var(--ink-muted);
  font-size: var(--fs-xs);
  font-weight: 600;
  cursor: pointer;
  white-space: nowrap;
  transition: color 120ms ease, background-color 120ms ease, border-color 120ms ease;
}
.seg-btn:hover { color: var(--ink); }
.seg-btn.is-active {
  background: var(--surface);
  color: var(--ink);
  border-color: var(--border);
}

.tabs-bar {
  grid-area: tabs;
  display: flex;
  gap: 4px;
  overflow-x: auto;
  scrollbar-width: none;
}
.tabs-bar::-webkit-scrollbar { display: none; }
.tab-btn {
  position: relative;
  flex: none;
  padding: 10px 14px;
  border: 0;
  background: transparent;
  color: var(--ink-muted);
  font-size: var(--fs-sm);
  font-weight: 500;
  cursor: pointer;
  white-space: nowrap;
  transition: color 120ms ease;
}
.tab-btn:hover { color: var(--ink); }
.tab-btn[aria-selected="true"] { color: var(--ink); }
.tab-btn[aria-selected="true"]::after {
  content: "";
  position: absolute;
  inset: auto 10px 0;
  border-block-end: 2px solid var(--accent);
}
.tab-count {
  display: inline-block;
  margin-left: 6px;
  padding: 0 6px;
  border-radius: 999px;
  background: var(--surface-subtle);
  color: var(--ink-muted);
  font-size: var(--fs-xs);
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}
.tab-count.is-live {
  background: var(--accent-soft);
  color: var(--accent);
}
.tab-count[hidden] { display: none; }

.page {
  max-width: 1040px;
  margin: 0 auto;
  padding: 20px 20px 56px;
}
.summary-strip {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: var(--r-panel);
  padding: 16px;
  margin-bottom: 20px;
}
.ws-row {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
  padding-bottom: 12px;
  border-bottom: 1px solid var(--border);
  margin-bottom: 14px;
}
.ws-path {
  font-size: var(--fs-xs);
  color: var(--ink-muted);
  word-break: break-all;
}
.metrics {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 14px 20px;
}
@media (min-width: 640px) {
  .metrics { grid-template-columns: repeat(4, minmax(0, 1fr)); }
}
.metric-label {
  font-size: var(--fs-xs);
  color: var(--ink-muted);
  margin-bottom: 2px;
}
.metric-val {
  font-size: var(--fs-lg);
  font-weight: 700;
  letter-spacing: -0.02em;
  line-height: 1.25;
}
.metric-val.ok { color: var(--ok); }
.metric-val.accent { color: var(--accent); }
.metric-val.warn-text { color: var(--warn); }
.metric-val.err { color: var(--danger); }
.metric-sub {
  font-size: var(--fs-xs);
  color: var(--ink-muted);
  margin-top: 2px;
}

.tab-body {
  display: flex;
  flex-direction: column;
  gap: 20px;
}
.card {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: var(--r-panel);
  padding: 16px;
}
.card-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
  margin-bottom: 14px;
}
.card-head h2 {
  margin: 0;
  font-size: var(--fs-md);
  font-weight: 600;
}
.meta {
  font-size: var(--fs-xs);
  color: var(--ink-muted);
}
.link-btn {
  padding: 4px 10px;
  border: 1px solid transparent;
  border-radius: var(--r-control);
  background: transparent;
  color: var(--ink-muted);
  font-size: var(--fs-xs);
  font-weight: 600;
  cursor: pointer;
  transition: color 120ms ease, background-color 120ms ease;
}
.link-btn:hover {
  background: var(--surface-subtle);
  color: var(--ink);
}

.quiet-empty {
  padding: 28px 16px;
  text-align: center;
  font-size: var(--fs-sm);
  color: var(--ink-muted);
  border: 1px dashed var(--border);
  border-radius: var(--r-control);
}
.empty {
  margin: 0;
  font-size: var(--fs-sm);
  color: var(--ink-muted);
}

.item-row {
  padding: 16px 0;
  border-top: 1px solid var(--border);
}
.item-row:first-child { border-top: 0; padding-top: 0; }
.item-row:last-child { padding-bottom: 0; }
.row-head {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
  margin-bottom: 8px;
}
.row-head .meta-right {
  margin-left: auto;
  display: flex;
  align-items: center;
  gap: 10px;
  font-size: var(--fs-xs);
  color: var(--ink-muted);
}
.warn-text { color: var(--warn); font-weight: 600; }
.mono-title {
  font-family: var(--font-mono);
  font-size: var(--fs-sm);
  font-weight: 600;
}
.tag {
  display: inline-block;
  padding: 2px 7px;
  border-radius: 5px;
  font-size: var(--fs-xs);
  font-weight: 600;
  background: var(--surface-subtle);
  color: var(--ink-muted);
  flex-shrink: 0;
}
.tag.ok { background: var(--ok-bg); color: var(--ok); }
.tag.accent { background: var(--accent-soft); color: var(--accent); }
.tag.warn { background: var(--warn-bg); color: var(--warn); }
.tag.danger { background: var(--danger-bg); color: var(--danger); }

.prompt {
  margin: 0 0 12px;
  font-size: var(--fs-sm);
  color: var(--ink-muted);
  max-width: 65ch;
  white-space: pre-wrap;
  word-break: break-word;
}
.prompt-more {
  margin: -6px 0 12px;
  font-size: var(--fs-xs);
}
.prompt-more summary {
  cursor: pointer;
  color: var(--accent);
  font-weight: 600;
  user-select: none;
}
.prompt-full {
  margin: 8px 0 0;
  padding: 10px 12px;
  border-radius: var(--r-control);
  background: var(--surface-subtle);
  border: 1px solid var(--border);
  color: var(--ink);
  font-size: var(--fs-sm);
  white-space: pre-wrap;
  word-break: break-word;
  max-height: 280px;
  overflow: auto;
}
.tool-raw {
  font-family: var(--font-mono);
  font-size: var(--fs-xs);
  font-weight: 400;
  color: var(--ink-muted);
  margin-left: 6px;
}

.stages {
  display: grid;
  grid-template-columns: repeat(5, minmax(0, 1fr));
  gap: 6px;
  margin: 0 0 14px;
}
.stage {
  font-size: var(--fs-xs);
  text-align: center;
  padding: 6px 4px;
  border-radius: var(--r-control);
  background: var(--surface-subtle);
  color: var(--ink-muted);
  font-weight: 600;
}
.stage.done { background: var(--ok-bg); color: var(--ok); }
.stage.now { background: var(--accent); color: var(--accent-ink); }
.stage.err { background: var(--danger-bg); color: var(--danger); }

.sub-block { margin-top: 14px; }
.sub-label {
  font-size: var(--fs-xs);
  font-weight: 600;
  color: var(--ink-muted);
  margin-bottom: 6px;
}
.focus-line {
  font-size: var(--fs-sm);
  color: var(--ink);
  margin-bottom: 8px;
}
.plan-steps {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.plan-step {
  display: flex;
  align-items: baseline;
  gap: 8px;
  font-size: var(--fs-sm);
}
.step-tag {
  font-size: var(--fs-xs);
  font-weight: 600;
  padding: 1px 6px;
  border-radius: 4px;
  background: var(--surface-subtle);
  color: var(--ink-muted);
  flex-shrink: 0;
}
.step-tag.st-done { background: var(--ok-bg); color: var(--ok); }
.step-tag.st-in_progress { background: var(--accent-soft); color: var(--accent); }
.step-tag.st-failed { background: var(--danger-bg); color: var(--danger); }

.file-list {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}
.file-item {
  font-family: var(--font-mono);
  font-size: var(--fs-xs);
  padding: 3px 8px;
  border-radius: var(--r-control);
  background: var(--surface-subtle);
  color: var(--ink);
  word-break: break-all;
}

.tool-stream {
  display: flex;
  flex-direction: column;
  max-height: 196px;
  overflow: auto;
  border: 1px solid var(--border);
  border-radius: var(--r-control);
}
.tool-item {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 7px 10px;
  font-size: var(--fs-xs);
  border-top: 1px solid var(--border);
}
.tool-item:first-child { border-top: 0; }
.tool-item-left {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}

.hist-row {
  border-top: 1px solid var(--border);
  padding: 12px 0;
}
.hist-row:first-child { border-top: 0; padding-top: 0; }
.hist-row:last-child { padding-bottom: 0; }
.hist-row summary {
  cursor: pointer;
  list-style: none;
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}
.hist-row summary::-webkit-details-marker { display: none; }
.hist-title {
  font-size: var(--fs-sm);
  color: var(--ink);
  min-width: 0;
  flex: 1 1 220px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.hist-meta {
  font-size: var(--fs-xs);
  color: var(--ink-muted);
  margin-left: auto;
  white-space: nowrap;
}
.hist-detail {
  margin-top: 12px;
  padding: 12px;
  border-radius: var(--r-control);
  background: var(--surface-subtle);
}
.hist-id {
  font-size: var(--fs-xs);
  color: var(--ink-muted);
  margin-bottom: 8px;
  word-break: break-all;
}
.hist-tools {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}
.hist-tool {
  font-size: var(--fs-xs);
  padding: 3px 8px;
  border-radius: 5px;
  background: var(--surface);
  border: 1px solid var(--border);
  color: var(--ink);
}

.table-wrap {
  overflow: auto;
  max-inline-size: 100%;
  container-type: inline-size;
}
table {
  width: 100%;
  border-collapse: separate;
  border-spacing: 0;
  font-size: var(--fs-sm);
  font-variant-numeric: tabular-nums;
}
thead {
  position: sticky;
  inset-block-start: 0;
  z-index: 1;
}
th, td {
  text-align: left;
  padding: 9px 10px;
  border-bottom: 1px solid var(--border);
  white-space: nowrap;
}
thead th {
  font-size: var(--fs-xs);
  font-weight: 600;
  color: var(--ink-muted);
  background: var(--surface);
}
tbody tr:last-child td, tbody tr:last-child th { border-bottom: 0; }
tbody th { font-weight: 600; }
.num { text-align: right; }
.fast-mark {
  display: inline-block;
  margin-left: 6px;
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--accent-soft);
  color: var(--accent);
  font-family: var(--font-sans);
  font-size: var(--fs-xs);
  font-weight: 600;
}

@container (width < 520px) {
  table, thead, tbody, tr, th, td { display: block; }
  thead { display: none; }
  tbody tr {
    padding: 10px 0;
    border-bottom: 1px solid var(--border);
  }
  tbody tr:last-child { border-bottom: 0; }
  tbody th {
    padding: 0 0 6px;
    border: 0;
  }
  tbody td {
    display: flex;
    justify-content: space-between;
    padding: 3px 0;
    border: 0;
    font-size: var(--fs-xs);
  }
  tbody td::before {
    content: attr(data-label);
    color: var(--ink-muted);
    font-weight: 500;
  }
}

@media (max-width: 779px) {
  .top-bar-grid {
    grid-template-columns: 1fr auto;
    grid-template-areas:
      "brand theme"
      "quota quota"
      "tabs  tabs";
    gap: 8px 12px;
    padding: 10px 16px 0;
  }
  .quota-panel { margin-bottom: 2px; }
  .segmented { margin-top: 0; align-self: center; }
}
@media (max-width: 560px) {
  .top-bar-grid { padding-inline: 14px; }
  .page { padding: 14px 14px 40px; }
  .stages { grid-template-columns: repeat(5, minmax(0, 1fr)); gap: 4px; }
  .stage { padding: 5px 2px; }
}
@media (prefers-reduced-motion: reduce) {
  .seg-btn, .tab-btn, .link-btn, .quota-fill, .quota-refresh-btn { transition: none; }
}
</style>
</head>
<body>
<header class="top-bar">
  <div class="top-bar-grid">
    <div class="brand-group">
      <h1 class="brand">GemLatch</h1>
      <span class="conn-pill">
        <span id="conn-dot" class="conn-dot"></span>
        <span id="conn-text" class="tnum">連線中</span>
      </span>
    </div>
    <div id="quota-panel" class="quota-panel" aria-label="Gemini 額度狀態">
      <div class="quota-main" id="quota-main">
        <div class="quota-empty">正在讀取 Gemini 額度...</div>
      </div>
      <div class="quota-side">
        <div class="quota-actions">
          <span id="quota-plan" class="quota-plan" hidden></span>
          <button type="button" id="btn-quota-refresh" class="quota-refresh-btn">更新</button>
        </div>
        <span id="quota-hint" class="quota-hint" hidden></span>
      </div>
    </div>
    <div class="segmented" role="group" aria-label="外觀主題">
      <button type="button" class="seg-btn" data-theme-choice="system">系統</button>
      <button type="button" class="seg-btn" data-theme-choice="light">淺色</button>
      <button type="button" class="seg-btn" data-theme-choice="dark">深色</button>
    </div>
    <nav class="tabs-bar" role="tablist" aria-label="監控檢視切換">
      <button type="button" id="tab-desk" class="tab-btn" role="tab" aria-selected="true" data-tab="desk">工作台<span id="desk-count" class="tab-count is-live" hidden>0</span></button>
      <button type="button" id="tab-history" class="tab-btn" role="tab" aria-selected="false" data-tab="history">歷史紀錄<span id="hist-tab-count" class="tab-count" hidden>0</span></button>
    </nav>
  </div>
</header>

<main class="page">
  <section class="summary-strip" aria-label="目前閘道摘要">
    <div class="ws-row">
      <div class="ws-path">工作區：<span id="root" class="mono">-</span></div>
      <div id="updated-at" class="meta tnum">尚未更新</div>
    </div>
    <div class="metrics">
      <div>
        <div class="metric-label">活躍任務</div>
        <div id="kpi-active" class="metric-val tnum">0</div>
        <div id="kpi-mode" class="metric-sub">-</div>
      </div>
      <div>
        <div class="metric-label">執行中呼叫</div>
        <div id="kpi-inflight" class="metric-val tnum">0</div>
        <div class="metric-sub">每 2 秒同步</div>
      </div>
      <div>
        <div class="metric-label">工具成功率</div>
        <div id="kpi-success-rate" class="metric-val tnum">-</div>
        <div id="kpi-success-detail" class="metric-sub">成功 0 · 失敗 0</div>
      </div>
      <div>
        <div class="metric-label">累計呼叫</div>
        <div id="kpi-total-calls" class="metric-val tnum">0</div>
        <div id="kpi-total-sub" class="metric-sub">高速批次 0 次</div>
      </div>
    </div>
  </section>

  <div id="panel-desk" role="tabpanel" aria-labelledby="tab-desk">
    <div class="tab-body">
      <section class="card">
        <div class="card-head">
          <h2>進行中任務</h2>
          <span id="active-meta" class="meta tnum">待機中</span>
        </div>
        <div id="active-tasks"><div class="quiet-empty">目前沒有進行中的任務。委派任務啟動後會即時顯示於此。</div></div>
      </section>

      <section class="card">
        <div class="card-head">
          <h2>工具加速與耗時明細</h2>
          <span id="tool-summary-meta" class="meta tnum">-</span>
        </div>
        <div class="table-wrap" tabindex="0" role="region" aria-label="工具加速與耗時統計">
          <table>
            <thead>
              <tr>
                <th scope="col">工具名稱</th>
                <th scope="col" class="num">呼叫次數</th>
                <th scope="col" class="num">失敗</th>
                <th scope="col" class="num">平均耗時</th>
                <th scope="col" class="num">最慢耗時</th>
              </tr>
            </thead>
            <tbody id="tool-rows"><tr><td colspan="5" class="empty">尚無工具呼叫紀錄。</td></tr></tbody>
          </table>
        </div>
      </section>

      <section class="card">
        <div class="card-head">
          <h2>近期任務紀錄</h2>
          <button type="button" id="btn-all-history" class="link-btn">檢視全部歷史</button>
        </div>
        <div id="recent-history"><p class="empty">尚無歷史任務。</p></div>
      </section>
    </div>
  </div>

  <div id="panel-history" role="tabpanel" aria-labelledby="tab-history" hidden="until-found">
    <div class="tab-body">
      <section class="card">
        <div class="card-head">
          <h2>最近歷史任務</h2>
          <span id="hist-count" class="meta tnum">0 筆</span>
        </div>
        <div id="history-tasks"><p class="empty">尚無歷史任務。</p></div>
      </section>
    </div>
  </div>
</main>

<script>
(() => {
  const STAGES = [
    { key: "pending", label: "等待領單" },
    { key: "exploring", label: "讀碼探索" },
    { key: "editing", label: "修改檔案" },
    { key: "verifying", label: "自動驗收" },
    { key: "completed", label: "完成" }
  ];
  const TERMINAL = new Set(["completed", "failed", "needs_input", "timed_out", "cancelled", "rate_limited"]);
  const PHASE_INDEX = { pending: 0, claimed: 0, exploring: 1, editing: 2, verifying: 3, completed: 4 };
  const PHASE_LABEL = {
    pending: "等待領單",
    claimed: "已領單",
    exploring: "讀碼探索",
    editing: "修改檔案",
    verifying: "自動驗收",
    completed: "完成",
    failed: "失敗",
    needs_input: "需人工介入",
    timed_out: "逾時",
    cancelled: "已取消",
    rate_limited: "遇到限流"
  };
  const STEP_LABEL = {
    done: "完成",
    in_progress: "進行中",
    failed: "失敗",
    skipped: "略過",
    pending: "待辦"
  };
  const FAST_TOOLS = new Set(["batch_search", "code_outline", "run_checks", "batch_read"]);
  const TOOL_LABEL = {
    batch_read: "批次讀檔",
    batch_search: "批次搜尋",
    code_outline: "檔案大綱",
    code_search: "單次搜尋",
    code_context: "語境定位",
    workspace_snapshot: "專案概況",
    git_diff: "檢視差異",
    safe_patch: "修改檔案",
    rollback_last: "還原修改",
    run_checks: "自動驗證",
    scoped_exec: "執行指令",
    shell_exec: "終端指令",
    shell_task: "背景指令",
    get_pending_task: "領取任務",
    report_task_done: "回報完成",
    read_image: "讀取圖片",
    workspace_switch: "切換工作區"
  };
  const toolLabel = (name) => TOOL_LABEL[name] || name || "-";

  const el = (tag, cls, text) => {
    const node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  };

  const fmtSec = (sec) => {
    if (sec === null || sec === undefined) return "-";
    if (sec < 60) return sec + "s";
    const m = Math.floor(sec / 60);
    const s = sec % 60;
    return m + "m " + String(s).padStart(2, "0") + "s";
  };

  const fmtMs = (ms) => {
    if (ms === null || ms === undefined) return "-";
    if (ms >= 1000) return (ms / 1000).toFixed(2) + " s";
    return ms + " ms";
  };

  const fmtLocalTime = (iso) => {
    if (!iso) return "";
    const d = new Date(iso);
    return Number.isNaN(d.getTime()) ? String(iso).replace("T", " ").slice(0, 19) : d.toLocaleString();
  };

  const phaseTagClass = (phase) => {
    if (phase === "completed") return "tag ok";
    if (phase === "failed" || phase === "timed_out" || phase === "rate_limited") return "tag danger";
    if (phase === "needs_input" || phase === "cancelled") return "tag warn";
    return "tag accent";
  };

  const phaseText = (phase, status) => PHASE_LABEL[phase] || PHASE_LABEL[status] || phase || status || "-";

  // Theme switcher (system / light / dark)
  const themeBtns = Array.from(document.querySelectorAll("[data-theme-choice]"));
  const applyTheme = (choice) => {
    const root = document.documentElement;
    const meta = document.querySelector('meta[name="color-scheme"]');
    if (choice === "light" || choice === "dark") {
      root.dataset.theme = choice;
      root.style.colorScheme = choice;
      if (meta) meta.content = choice;
      try { localStorage.setItem("gemlatch-color-scheme", choice); } catch (_) {}
    } else {
      delete root.dataset.theme;
      root.style.colorScheme = "light dark";
      if (meta) meta.content = "light dark";
      try { localStorage.removeItem("gemlatch-color-scheme"); } catch (_) {}
    }
    themeBtns.forEach((b) => b.classList.toggle("is-active", b.dataset.themeChoice === choice));
  };
  let savedTheme = "system";
  try {
    const s = localStorage.getItem("gemlatch-color-scheme");
    if (s === "light" || s === "dark") savedTheme = s;
  } catch (_) {}
  applyTheme(savedTheme);
  themeBtns.forEach((b) => b.addEventListener("click", () => applyTheme(b.dataset.themeChoice)));

  // Accessible tabs with hidden="until-found" and keyboard navigation
  const tabs = Array.from(document.querySelectorAll('[role="tab"]'));
  const panels = {
    desk: document.getElementById("panel-desk"),
    history: document.getElementById("panel-history")
  };
  const selectTab = (name, focusTab) => {
    tabs.forEach((t) => {
      const active = t.dataset.tab === name;
      t.setAttribute("aria-selected", active ? "true" : "false");
      t.tabIndex = active ? 0 : -1;
      if (active && focusTab) {
        t.focus();
        t.scrollIntoView({ block: "nearest", inline: "nearest" });
      }
    });
    Object.entries(panels).forEach(([key, panel]) => {
      if (key === name) {
        panel.removeAttribute("hidden");
      } else {
        panel.setAttribute("hidden", "until-found");
      }
    });
  };
  tabs.forEach((t, idx) => {
    t.addEventListener("click", () => selectTab(t.dataset.tab, false));
    t.addEventListener("keydown", (ev) => {
      let next = null;
      if (ev.key === "ArrowRight") next = (idx + 1) % tabs.length;
      else if (ev.key === "ArrowLeft") next = (idx - 1 + tabs.length) % tabs.length;
      else if (ev.key === "Home") next = 0;
      else if (ev.key === "End") next = tabs.length - 1;
      if (next !== null) {
        ev.preventDefault();
        selectTab(tabs[next].dataset.tab, true);
      }
    });
  });
  Object.entries(panels).forEach(([key, panel]) => {
    panel.addEventListener("beforematch", () => selectTab(key, false));
  });
  document.getElementById("btn-all-history").addEventListener("click", () => selectTab("history", false));

  const renderStages = (phase) => {
    const box = el("div", "stages");
    const failed = phase === "failed" || phase === "timed_out" || phase === "cancelled" || phase === "rate_limited";
    const current = Object.prototype.hasOwnProperty.call(PHASE_INDEX, phase) ? PHASE_INDEX[phase] : 4;
    STAGES.forEach((st, idx) => {
      let cls = "stage";
      if (failed && idx === 4) cls += " err";
      else if (phase === "completed" || idx < current) cls += " done";
      else if (idx === current) cls += " now";
      box.appendChild(el("div", cls, st.label));
    });
    return box;
  };

  const appendPromptBlock = (parent, task, keyPrefix, openPromptIds) => {
    const summary = task.prompt_summary || task.prompt_preview || "";
    const full = task.prompt_full || "";
    if (summary) {
      parent.appendChild(el("p", "prompt", summary));
    }
    const needsMore = Boolean(full) && Boolean(task.prompt_truncated);
    if (needsMore) {
      const pid = keyPrefix + ":" + (task.task_id || "");
      const det = el("details", "prompt-more");
      det.dataset.promptId = pid;
      if (openPromptIds.has(pid)) det.open = true;
      det.appendChild(el("summary", "", "展開完整任務說明"));
      const fullBox = el("div", "prompt-full", full);
      fullBox.dataset.scrollId = "prompt:" + pid;
      det.appendChild(fullBox);
      parent.appendChild(det);
    }
  };

  const renderActiveTask = (task, openPromptIds) => {
    const row = el("div", "item-row");
    const head = el("div", "row-head");
    head.appendChild(el("span", phaseTagClass(task.phase), phaseText(task.phase, task.status)));
    head.appendChild(el("strong", "mono-title", task.task_id || "-"));

    const right = el("div", "meta-right tnum");
    const elapsedEl = el("span", "", "耗時 " + fmtSec(task.elapsed_sec));
    if (task.task_id) elapsedEl.dataset.elapsedFor = task.task_id;
    right.appendChild(elapsedEl);
    if (task.idle_sec !== null && task.idle_sec !== undefined) {
      const idleCls = task.idle_sec >= 60 ? "warn-text" : "";
      const idleEl = el("span", idleCls, "靜止 " + fmtSec(task.idle_sec));
      if (task.task_id) idleEl.dataset.idleFor = task.task_id;
      right.appendChild(idleEl);
    }
    if (task.in_flight_calls > 0) {
      right.appendChild(el("span", "tag accent", "執行中 " + task.in_flight_calls));
    }
    head.appendChild(right);
    row.appendChild(head);

    appendPromptBlock(row, task, "active", openPromptIds);
    row.appendChild(renderStages(task.phase));

    if (task.progress && (task.progress.title || task.progress.focus || (task.progress.steps && task.progress.steps.length))) {
      const block = el("div", "sub-block");
      const heading = task.progress.title ? "步驟進度 · " + task.progress.title : "步驟進度";
      block.appendChild(el("div", "sub-label", heading));
      if (task.progress.focus) {
        block.appendChild(el("div", "focus-line", task.progress.focus));
      }
      if (Array.isArray(task.progress.steps) && task.progress.steps.length > 0) {
        const ul = el("ul", "plan-steps");
        task.progress.steps.forEach((step) => {
          const li = el("li", "plan-step");
          const st = step.status || "pending";
          li.appendChild(el("span", "step-tag st-" + st, STEP_LABEL[st] || st));
          li.appendChild(el("span", "", step.title || ""));
          ul.appendChild(li);
        });
        block.appendChild(ul);
      }
      row.appendChild(block);
    }

    if (Array.isArray(task.touched_files) && task.touched_files.length > 0) {
      const block = el("div", "sub-block");
      block.appendChild(el("div", "sub-label", "已改動檔案（" + task.touched_files.length + "）"));
      const list = el("div", "file-list");
      task.touched_files.forEach((f) => list.appendChild(el("span", "file-item", f)));
      block.appendChild(list);
      row.appendChild(block);
    }

    if (Array.isArray(task.recent_tools) && task.recent_tools.length > 0) {
      const block = el("div", "sub-block");
      block.appendChild(el("div", "sub-label", "最近工具紀錄"));
      const stream = el("div", "tool-stream");
      if (task.task_id) stream.dataset.scrollId = "tools:" + task.task_id;
      task.recent_tools.slice().reverse().forEach((tr) => {
        const item = el("div", "tool-item");
        const left = el("div", "tool-item-left");
        left.appendChild(el("span", tr.ok ? "tag ok" : "tag danger", tr.ok ? "成功" : "失敗"));
        const rawName = tr.tool || "-";
        const zhName = toolLabel(rawName);
        const nameWrap = el("span");
        nameWrap.appendChild(document.createTextNode(zhName));
        if (zhName !== rawName) {
          nameWrap.appendChild(el("span", "tool-raw", rawName));
        }
        left.appendChild(nameWrap);
        item.appendChild(left);
        item.appendChild(el("span", "meta tnum", fmtMs(tr.duration_ms || 0)));
        stream.appendChild(item);
      });
      block.appendChild(stream);
      row.appendChild(block);
    }
    return row;
  };

  const renderHistoryTask = (task, isOpen, keyPrefix, openPromptIds) => {
    const det = el("details", "hist-row");
    if (task.task_id) det.dataset.taskId = task.task_id;
    if (isOpen) det.open = true;

    const sum = el("summary");
    sum.appendChild(el("span", phaseTagClass(task.phase), phaseText(task.phase, task.status)));
    const firstLine = (task.prompt_summary || task.prompt_preview || "").split(/\r?\n/)[0].trim();
    sum.appendChild(el("span", "hist-title", firstLine || task.task_id || "未命名任務"));
    const calls = task.telemetry ? task.telemetry.total_calls : 0;
    const files = Array.isArray(task.touched_files) ? task.touched_files.length : 0;
    const metaParts = [];
    if (files > 0) metaParts.push(files + " 檔");
    if (calls > 0) metaParts.push(calls + " 次呼叫");
    metaParts.push(fmtSec(task.elapsed_sec));
    sum.appendChild(el("span", "hist-meta tnum", metaParts.join(" · ")));
    det.appendChild(sum);

    const detail = el("div", "hist-detail");
    const stamp = fmtLocalTime(task.created_at);
    detail.appendChild(el("div", "hist-id mono", (task.task_id || "-") + (stamp ? " · " + stamp : "")));
    appendPromptBlock(detail, task, keyPrefix, openPromptIds);
    if (Array.isArray(task.touched_files) && task.touched_files.length > 0) {
      detail.appendChild(el("div", "sub-label", "改動檔案（" + task.touched_files.length + "）"));
      const fl = el("div", "file-list");
      task.touched_files.forEach((f) => fl.appendChild(el("span", "file-item", f)));
      detail.appendChild(fl);
    }
    if (task.telemetry && task.telemetry.by_tool) {
      const entries = Object.entries(task.telemetry.by_tool).sort((a, b) => (b[1].calls || 0) - (a[1].calls || 0));
      if (entries.length > 0) {
        const wrap = el("div", "sub-block");
        wrap.appendChild(el("div", "sub-label", "工具耗時明細"));
        const chips = el("div", "hist-tools");
        entries.forEach(([name, st]) => {
          const avg = st.calls ? Math.round((st.total_duration_ms || 0) / st.calls) : 0;
          chips.appendChild(el("span", "hist-tool tnum", toolLabel(name) + " ×" + st.calls + " · 均 " + fmtMs(avg)));
        });
        wrap.appendChild(chips);
        detail.appendChild(wrap);
      }
    }
    det.appendChild(detail);
    return det;
  };

  const renderHistoryContainer = (container, tasks) => {
    const openIds = new Set(
      Array.from(container.querySelectorAll("details.hist-row[open]"))
        .map((node) => node.dataset.taskId)
        .filter(Boolean)
    );
    const openPromptIds = new Set(
      Array.from(container.querySelectorAll("details.prompt-more[open]"))
        .map((node) => node.dataset.promptId)
        .filter(Boolean)
    );
    if (tasks.length === 0) {
      container.replaceChildren(el("p", "empty", "尚無歷史任務。"));
    } else {
      const prefix = container.id || "hist";
      container.replaceChildren(
        ...tasks.map((t) => renderHistoryTask(t, openIds.has(t.task_id), prefix, openPromptIds))
      );
    }
  };

  const MONTHS = {
    jan: 1, feb: 2, mar: 3, apr: 4, may: 5, jun: 6,
    jul: 7, aug: 8, sep: 9, oct: 10, nov: 11, dec: 12
  };
  const to24h = (hStr, mStr, ampm) => {
    let h = parseInt(hStr, 10);
    const m = String(parseInt(mStr, 10)).padStart(2, "0");
    const ap = String(ampm || "").toUpperCase();
    if (ap === "PM" && h < 12) h += 12;
    if (ap === "AM" && h === 12) h = 0;
    return String(h).padStart(2, "0") + ":" + m;
  };
  const formatResetTime = (raw) => {
    if (!raw) return "";
    const text = String(raw).trim();
    const timeOnly = text.match(/^resets?\s+at\s+(\d{1,2}):(\d{2})\s*(AM|PM)$/i);
    if (timeOnly) {
      return to24h(timeOnly[1], timeOnly[2], timeOnly[3]) + " 重置";
    }
    const dateAndTime = text.match(/^resets?\s+([A-Za-z]{3})[A-Za-z]*\.?\s+(\d{1,2})\s+at\s+(\d{1,2}):(\d{2})\s*(AM|PM)$/i);
    if (dateAndTime) {
      const mon = MONTHS[dateAndTime[1].toLowerCase()];
      if (mon) {
        return mon + "/" + parseInt(dateAndTime[2], 10) + " " + to24h(dateAndTime[3], dateAndTime[4], dateAndTime[5]) + " 重置";
      }
    }
    return text;
  };
  const quotaLevel = (rem) => {
    if (rem <= 10) return "danger";
    if (rem <= 30) return "warn";
    return "";
  };
  const buildQuotaRow = (label, win) => {
    const rem = Math.max(0, Math.min(100, Number(win.remaining_percent) || 0));
    const level = quotaLevel(rem);
    const row = el("div", "quota-row");
    row.appendChild(el("span", "quota-label", label));
    const track = el("div", "quota-track");
    const fill = el("div", "quota-fill" + (level ? " " + level : ""));
    fill.style.width = rem + "%";
    track.appendChild(fill);
    row.appendChild(track);
    row.appendChild(el("span", "quota-pct tnum" + (level ? " " + level : ""), "剩餘 " + rem + "%"));
    row.appendChild(el("span", "quota-reset tnum", formatResetTime(win.reset_text)));
    return row;
  };

  let quotaRefreshPending = false;
  let lastQuotaKey = null;
  let lastQuotaObj = null;

  const renderQuota = (q) => {
    if (!q) return;
    lastQuotaObj = q;
    const key = JSON.stringify({ q, pending: quotaRefreshPending });
    if (key === lastQuotaKey) return;
    lastQuotaKey = key;

    const panel = document.getElementById("quota-panel");
    const main = document.getElementById("quota-main");
    const planEl = document.getElementById("quota-plan");
    const btn = document.getElementById("btn-quota-refresh");
    const hintEl = document.getElementById("quota-hint");
    if (!panel || !main || !planEl || !btn || !hintEl) return;

    const hasData = Boolean(q.five_hour || q.weekly);
    const isErr = q.status && q.status !== "ok" && q.status !== "idle";

    if (q.plan) {
      planEl.textContent = q.plan;
      planEl.hidden = false;
    } else {
      planEl.hidden = true;
    }

    const busy = quotaRefreshPending || Boolean(q.refreshing);
    btn.disabled = busy;
    if (busy) {
      btn.textContent = "更新中";
    } else if (!hasData && isErr) {
      btn.textContent = "重試";
    } else {
      btn.textContent = "更新";
    }

    let hintText = "";
    if (q.deferred_reason === "task_active") {
      hintText = "任務中暫緩";
    } else if (q.deferred_reason === "cooldown") {
      hintText = "冷卻中";
    } else if (hasData && q.error_message) {
      hintText = q.error_message;
    }
    if (hintText) {
      hintEl.textContent = hintText;
      hintEl.hidden = false;
    } else {
      hintEl.hidden = true;
    }

    if (hasData) {
      const rows = [];
      if (q.five_hour) rows.push(buildQuotaRow("5h 額度", q.five_hour));
      if (q.weekly) rows.push(buildQuotaRow("每週額度", q.weekly));
      main.replaceChildren(...rows);
    } else if (q.status === "idle") {
      const msg = q.deferred_reason === "task_active" ? "任務中暫緩讀取額度" : "正在讀取 Gemini 額度...";
      main.replaceChildren(el("div", "quota-empty", msg));
    } else if (q.error_message) {
      main.replaceChildren(el("div", "quota-empty err", q.error_message));
    } else {
      main.replaceChildren(el("div", "quota-empty", "尚未讀取額度"));
    }

    const tips = [];
    if (q.fetched_at) tips.push("上次更新：" + fmtLocalTime(q.fetched_at));
    if (q.five_hour) tips.push("5h 已用 " + q.five_hour.used_percent + "%");
    if (q.weekly) tips.push("每週已用 " + q.weekly.used_percent + "%");
    if (q.deferred_reason === "task_active") tips.push("任務進行中，暫緩背景更新");
    else if (q.deferred_reason === "cooldown") tips.push("冷卻期間沿用快取資料");
    if (q.error_message) tips.push("備註：" + q.error_message);
    panel.title = tips.join("\n");
  };

  const refreshQuota = async () => {
    if (quotaRefreshPending) return;
    quotaRefreshPending = true;
    if (lastQuotaObj) {
      lastQuotaKey = null;
      renderQuota(lastQuotaObj);
    } else {
      const btn = document.getElementById("btn-quota-refresh");
      if (btn) {
        btn.disabled = true;
        btn.textContent = "更新中";
      }
    }
    try {
      const res = await fetch("/ui/quota/refresh", { method: "POST", cache: "no-store" });
      if (res.ok) {
        const body = await res.json();
        if (body && body.quota) {
          lastQuotaObj = body.quota;
        }
      }
    } catch (_) {
      // next poll reconciles state
    } finally {
      quotaRefreshPending = false;
      if (lastQuotaObj) {
        lastQuotaKey = null;
        renderQuota(lastQuotaObj);
      } else {
        const btn = document.getElementById("btn-quota-refresh");
        if (btn) {
          btn.disabled = false;
          btn.textContent = "更新";
        }
      }
    }
  };
  document.getElementById("btn-quota-refresh").addEventListener("click", refreshQuota);

  let lastActiveKey = null;
  let lastHistoryKey = null;
  let lastToolsKey = null;

  const render = (data) => {
    const dot = document.getElementById("conn-dot");
    dot.className = "conn-dot live";
    document.getElementById("conn-text").textContent = "已連線 · v" + (data.version || "-");
    document.getElementById("root").textContent = data.root || "-";
    document.getElementById("updated-at").textContent = "更新於 " + new Date().toLocaleTimeString();
    renderQuota(data.quota || null);

    const tasks = Array.isArray(data.tasks) ? data.tasks : [];
    const activeTasks = tasks.filter((t) => !TERMINAL.has(t.phase));
    const historyTasks = tasks.filter((t) => TERMINAL.has(t.phase));
    const activeIds = Array.isArray(data.active_task_ids) ? data.active_task_ids : [];
    const activeTotal = Math.max(activeTasks.length, activeIds.length);

    document.getElementById("kpi-active").textContent = String(activeTotal);
    document.getElementById("kpi-mode").textContent = data.delegate ? "委派模式啟用中" : "標準模式";
    document.getElementById("kpi-inflight").textContent = String(data.in_flight_calls || 0);

    const deskCount = document.getElementById("desk-count");
    deskCount.textContent = String(activeTotal);
    deskCount.hidden = activeTotal === 0;

    const histTabCount = document.getElementById("hist-tab-count");
    histTabCount.textContent = String(historyTasks.length);
    histTabCount.hidden = historyTasks.length === 0;

    document.getElementById("active-meta").textContent = activeTotal > 0 ? activeTotal + " 筆執行中" : "待機中";
    const activeBox = document.getElementById("active-tasks");
    const activeKey = JSON.stringify(
      activeTasks.map((t) => ({
        ...t,
        elapsed_sec: 0,
        idle_sec: t.idle_sec === null || t.idle_sec === undefined ? null : 0
      }))
    );
    if (activeKey !== lastActiveKey) {
      lastActiveKey = activeKey;
      const openActivePrompts = new Set(
        Array.from(activeBox.querySelectorAll("details.prompt-more[open]"))
          .map((node) => node.dataset.promptId)
          .filter(Boolean)
      );
      const savedScrolls = new Map();
      activeBox.querySelectorAll("[data-scroll-id]").forEach((node) => {
        if (node.scrollTop > 0) savedScrolls.set(node.dataset.scrollId, node.scrollTop);
      });
      if (activeTasks.length === 0) {
        activeBox.replaceChildren(el("div", "quiet-empty", "目前沒有進行中的任務。委派任務啟動後會即時顯示於此。"));
      } else {
        activeBox.replaceChildren(...activeTasks.map((t) => renderActiveTask(t, openActivePrompts)));
        activeBox.querySelectorAll("[data-scroll-id]").forEach((node) => {
          const top = savedScrolls.get(node.dataset.scrollId);
          if (top) node.scrollTop = top;
        });
      }
    } else {
      activeTasks.forEach((t) => {
        if (!t.task_id) return;
        const eEl = activeBox.querySelector('[data-elapsed-for="' + CSS.escape(t.task_id) + '"]');
        if (eEl) eEl.textContent = "耗時 " + fmtSec(t.elapsed_sec);
        const iEl = activeBox.querySelector('[data-idle-for="' + CSS.escape(t.task_id) + '"]');
        if (iEl && t.idle_sec !== null && t.idle_sec !== undefined) {
          iEl.textContent = "靜止 " + fmtSec(t.idle_sec);
          iEl.className = t.idle_sec >= 60 ? "warn-text" : "";
        }
      });
    }

    document.getElementById("hist-count").textContent = historyTasks.length + " 筆";
    const historyKey = JSON.stringify(historyTasks);
    if (historyKey !== lastHistoryKey) {
      lastHistoryKey = historyKey;
      renderHistoryContainer(document.getElementById("recent-history"), historyTasks.slice(0, 5));
      renderHistoryContainer(document.getElementById("history-tasks"), historyTasks);
    }

    const ts = data.tool_summary || {};
    const totalCalls = ts.total_calls || 0;
    const totalErrors = ts.total_errors || 0;
    const fastCalls = ts.fast_tool_calls || 0;
    const okCalls = Math.max(0, totalCalls - totalErrors);
    const ratePct = totalCalls > 0 ? Math.round((okCalls * 100) / totalCalls) : null;
    const rateText = ratePct !== null ? ratePct + "%" : "-";

    const rateEl = document.getElementById("kpi-success-rate");
    rateEl.textContent = rateText;
    if (ratePct === null) {
      rateEl.className = "metric-val tnum";
    } else if (ratePct >= 95) {
      rateEl.className = "metric-val ok tnum";
    } else if (ratePct >= 85) {
      rateEl.className = "metric-val accent tnum";
    } else {
      rateEl.className = "metric-val warn-text tnum";
    }
    document.getElementById("kpi-success-detail").textContent =
      "成功 " + okCalls + " · 失敗 " + totalErrors;

    document.getElementById("kpi-total-calls").textContent = String(totalCalls);
    const totalSubEl = document.getElementById("kpi-total-sub");
    if (ts.avg_completed_sec !== null && ts.avg_completed_sec !== undefined) {
      totalSubEl.textContent = "均任務 " + fmtSec(ts.avg_completed_sec);
    } else {
      totalSubEl.textContent = "高速批次 " + fastCalls + " 次";
    }

    document.getElementById("tool-summary-meta").textContent =
      "近 12 筆共 " + totalCalls + " 次呼叫 · 成功率 " + rateText;

    const rows = Array.isArray(ts.by_tool) ? ts.by_tool : [];
    const toolsKey = JSON.stringify(rows);
    if (toolsKey !== lastToolsKey) {
      lastToolsKey = toolsKey;
      const tbody = document.getElementById("tool-rows");
      if (rows.length === 0) {
        const tr = el("tr");
        const td = el("td", "empty", "尚無工具呼叫紀錄。");
        td.colSpan = 5;
        tr.appendChild(td);
        tbody.replaceChildren(tr);
      } else {
        tbody.replaceChildren(...rows.map((r) => {
          const tr = el("tr");
          const rawName = r.tool || "-";
          const zhName = toolLabel(rawName);
          const nameCell = el("th");
          nameCell.scope = "row";
          nameCell.appendChild(document.createTextNode(zhName));
          if (zhName !== rawName) {
            nameCell.appendChild(el("span", "tool-raw", rawName));
          }
          if (FAST_TOOLS.has(r.tool)) {
            nameCell.appendChild(el("span", "fast-mark", "加速"));
          }
          tr.appendChild(nameCell);

          const mkCell = (label, val, extraCls) => {
            const td = el("td", "num" + (extraCls ? " " + extraCls : ""), val);
            td.dataset.label = label;
            return td;
          };
          tr.appendChild(mkCell("呼叫次數", r.calls || 0));
          tr.appendChild(mkCell("失敗", r.errors || 0, r.errors ? "warn-text" : ""));
          tr.appendChild(mkCell("平均耗時", fmtMs(r.avg_ms || 0)));
          tr.appendChild(mkCell("最慢耗時", fmtMs(r.max_ms || 0)));
          return tr;
        }));
      }
    }
  };

  let timer = null;
  let inFlight = false;
  const scheduleNext = () => {
    if (document.hidden || timer) return;
    timer = setTimeout(poll, 2000);
  };
  const poll = async () => {
    timer = null;
    if (document.hidden || inFlight) return;
    inFlight = true;
    try {
      const res = await fetch("/ui/state", { cache: "no-store" });
      if (!res.ok) throw new Error("HTTP " + res.status);
      render(await res.json());
    } catch (_) {
      document.getElementById("conn-dot").className = "conn-dot err";
      document.getElementById("conn-text").textContent = "連線中斷";
    } finally {
      inFlight = false;
      scheduleNext();
    }
  };

  const start = () => {
    if (timer) { clearTimeout(timer); timer = null; }
    if (!inFlight) poll();
  };

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      if (timer) { clearTimeout(timer); timer = null; }
    } else {
      start();
    }
  });

  start();
})();
</script>
</body>
</html>
"##;
