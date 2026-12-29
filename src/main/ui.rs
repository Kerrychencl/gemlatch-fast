use std::collections::BTreeMap;

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use gemlatch::clock::{DateTime, Utc};
use gemlatch::guard::truncate_utf8;
use gemlatch::sandbox::strip_verbatim_prefix;
use gemlatch::task_bus::{McpHeartbeat, TaskSnapshot, TaskStatus, TaskTelemetry, ToolUsageStat};
use serde_json::{Value, json};

use super::server::LocalAppState;

const UI_TASK_LIMIT: usize = 12;
const UI_PROMPT_PREVIEW_BYTES: usize = 160;
const UI_RECENT_TOOLS_LIMIT: usize = 10;

pub(super) fn routes() -> Router<LocalAppState> {
    Router::new()
        .route("/ui", get(ui_page))
        .route("/ui/state", get(ui_state))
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
            let prompt_preview =
                truncate_utf8(snap.task.prompt.trim(), UI_PROMPT_PREVIEW_BYTES, "...");

            task_views.push(json!({
                "task_id": snap.task.task_id,
                "status": snap.task.status,
                "phase": phase,
                "prompt_preview": prompt_preview,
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
        "tasks": task_views,
        "tool_summary": {
            "total_calls": total_calls,
            "total_errors": total_errors,
            "fast_tool_calls": fast_tool_calls,
            "legacy_search_calls": legacy_search_calls,
            "by_tool": by_tool_json,
        },
    }))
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

fn heartbeat_telemetry(hb: &McpHeartbeat) -> Option<TaskTelemetry> {
    let total_calls = hb
        .total_calls_for_task
        .max(hb.completed_calls)
        .max(hb.tool_stats.values().map(|s| s.calls).sum());
    if total_calls == 0 {
        return None;
    }
    let total_errors = hb.tool_stats.values().map(|s| s.errors).sum();
    Some(TaskTelemetry {
        total_calls,
        total_errors,
        total_tool_duration_ms: hb.total_tool_duration_ms,
        mcp_request_bytes: hb.mcp_request_bytes,
        mcp_response_bytes: hb.mcp_response_bytes,
        by_tool: hb.tool_stats.clone(),
    })
}

fn resolve_telemetry(snap: &TaskSnapshot) -> Option<TaskTelemetry> {
    if snap.task.status.is_terminal() {
        snap.task
            .telemetry
            .clone()
            .or_else(|| heartbeat_telemetry(&snap.mcp_heartbeat))
    } else {
        heartbeat_telemetry(&snap.mcp_heartbeat).or_else(|| snap.task.telemetry.clone())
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
<title>GemLatch 即時監控儀表板</title>
<style>
:root{--bg:#f6f8fb;--card:#ffffff;--ink:#0f172a;--muted:#475569;--line:#e2e8f0;--brand:#2563eb;--ok:#15803d;--ok-bg:#dcfce7;--warn:#b45309;--warn-bg:#fef3c7;--err:#b91c1c;--err-bg:#fee2e2;--chip:#f1f5f9;}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--ink);font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI","Noto Sans TC",sans-serif}
.wrap{max-width:1120px;margin:0 auto;padding:12px}
.topbar{display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:8px;background:var(--card);border:1px solid var(--line);border-radius:12px;padding:12px 14px;margin-bottom:12px}
.title{display:flex;align-items:center;gap:8px;font-weight:700;font-size:16px}
.badge{display:inline-flex;align-items:center;gap:4px;padding:2px 8px;border-radius:999px;font-size:12px;font-weight:600;background:var(--chip);color:var(--muted)}
.badge.ok{background:var(--ok-bg);color:var(--ok)}
.badge.warn{background:var(--warn-bg);color:var(--warn)}
.badge.err{background:var(--err-bg);color:var(--err)}
.badge.brand{background:#dbeafe;color:var(--brand)}
.meta-row{display:flex;flex-wrap:wrap;gap:8px;align-items:center;font-size:12px;color:var(--muted)}
.mono{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;word-break:break-all}
.grid{display:grid;grid-template-columns:1fr;gap:12px}
@media(min-width:860px){.grid.two{grid-template-columns:1.3fr .7fr}}
.card{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:14px}
.card h2{margin:0 0 10px;font-size:14px;display:flex;align-items:center;justify-content:space-between;gap:8px}
.task-card{border:1px solid var(--line);border-radius:10px;padding:12px;margin-bottom:10px;background:#fcfdff}
.task-card:last-child{margin-bottom:0}
.task-head{display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:6px;margin-bottom:6px}
.prompt{color:var(--muted);font-size:13px;margin:0 0 10px;white-space:pre-wrap;word-break:break-word}
.stages{display:grid;grid-template-columns:repeat(5,1fr);gap:4px;margin:8px 0 10px}
.stage{font-size:11px;text-align:center;padding:5px 4px;border-radius:6px;background:var(--chip);color:var(--muted);font-weight:600}
.stage.done{background:var(--ok-bg);color:var(--ok)}
.stage.now{background:#dbeafe;color:var(--brand);box-shadow:inset 0 0 0 1px var(--brand)}
.stage.err{background:var(--err-bg);color:var(--err)}
.subhead{font-size:12px;font-weight:700;color:var(--muted);margin:10px 0 4px}
.steps{list-style:none;margin:0;padding:0;display:flex;flex-direction:column;gap:4px}
.steps li{display:flex;align-items:center;gap:6px;font-size:13px;padding:4px 8px;border-radius:6px;background:var(--chip)}
.chips{display:flex;flex-wrap:wrap;gap:6px}
.chip{font-size:12px;padding:2px 8px;border-radius:6px;background:var(--chip);color:var(--ink)}
.tool-stream{display:flex;flex-direction:column;gap:4px;max-height:180px;overflow:auto}
.tool-item{display:flex;justify-content:space-between;gap:8px;font-size:12px;padding:4px 8px;border-radius:6px;background:var(--chip)}
.table-wrap{overflow-x:auto}
table{width:100%;border-collapse:collapse;font-size:12px}
th,td{text-align:left;padding:6px 8px;border-bottom:1px solid var(--line);white-space:nowrap}
th{color:var(--muted);font-weight:600}
td.num,th.num{text-align:right}
details.hist{border:1px solid var(--line);border-radius:8px;padding:8px 10px;margin-bottom:8px;background:#fff}
details.hist summary{cursor:pointer;display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:6px;font-size:13px}
.empty{color:var(--muted);font-size:13px;padding:8px 0}
</style>
</head>
<body>
<div class="wrap">
  <header class="topbar">
    <div>
      <div class="title">
        <span>GemLatch 本機監控</span>
        <span id="version" class="badge">v-</span>
        <span id="conn" class="badge">連線中</span>
      </div>
      <div id="root" class="meta-row mono">-</div>
    </div>
    <div class="meta-row">
      <span id="active-count" class="badge brand">活躍任務 0</span>
      <span id="inflight-count" class="badge">執行中呼叫 0</span>
      <span id="updated-at" class="badge">-</span>
    </div>
  </header>

  <main class="grid two">
    <section class="card">
      <h2><span>進行中任務</span><span id="active-hint" class="badge">每 2 秒更新</span></h2>
      <div id="active-tasks"><div class="empty">目前沒有進行中的任務。</div></div>
    </section>

    <section class="card">
      <h2><span>工具加速與耗時統計</span><span id="fast-ratio" class="badge ok">高速佔比 -</span></h2>
      <div id="tool-kpis" class="meta-row" style="margin-bottom:8px"></div>
      <div class="table-wrap">
        <table>
          <thead><tr><th>工具</th><th class="num">次數</th><th class="num">錯誤</th><th class="num">平均 ms</th><th class="num">最慢 ms</th></tr></thead>
          <tbody id="tool-rows"><tr><td colspan="5" class="empty">尚無工具呼叫紀錄。</td></tr></tbody>
        </table>
      </div>
    </section>
  </main>

  <section class="card" style="margin-top:12px">
    <h2><span>最近歷史任務</span><span id="hist-count" class="badge">0 筆</span></h2>
    <div id="history-tasks"><div class="empty">尚無歷史任務。</div></div>
  </section>
</div>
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
  const STATUS_ICON = { done: "✓", in_progress: "▶", failed: "✕", skipped: "–", pending: "○" };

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
    return m + "m " + s + "s";
  };

  const phaseBadgeClass = (phase) => {
    if (phase === "completed") return "badge ok";
    if (phase === "failed" || phase === "timed_out" || phase === "rate_limited") return "badge err";
    if (phase === "needs_input" || phase === "cancelled") return "badge warn";
    return "badge brand";
  };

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

  const renderActiveTask = (task) => {
    const card = el("div", "task-card");
    const head = el("div", "task-head");
    const left = el("div", "meta-row");
    left.appendChild(el("span", "mono", task.task_id || "-"));
    left.appendChild(el("span", phaseBadgeClass(task.phase), task.phase || task.status || "-"));
    const right = el("div", "meta-row");
    right.appendChild(el("span", "badge", "耗時 " + fmtSec(task.elapsed_sec)));
    if (task.idle_sec !== null && task.idle_sec !== undefined) {
      const idleCls = task.idle_sec >= 60 ? "badge warn" : "badge";
      right.appendChild(el("span", idleCls, "靜止 " + fmtSec(task.idle_sec)));
    }
    if (task.in_flight_calls > 0) {
      right.appendChild(el("span", "badge brand", "執行中 " + task.in_flight_calls));
    }
    head.appendChild(left);
    head.appendChild(right);
    card.appendChild(head);

    if (task.prompt_preview) {
      card.appendChild(el("p", "prompt", task.prompt_preview));
    }
    card.appendChild(renderStages(task.phase));

    if (task.progress && (task.progress.title || task.progress.focus || (task.progress.steps && task.progress.steps.length))) {
      const heading = task.progress.title ? "步驟清單：" + task.progress.title : "步驟清單";
      card.appendChild(el("div", "subhead", heading));
      if (task.progress.focus) {
        card.appendChild(el("div", "meta-row", "目前焦點：" + task.progress.focus));
      }
      if (Array.isArray(task.progress.steps) && task.progress.steps.length > 0) {
        const ul = el("ul", "steps");
        task.progress.steps.forEach((step) => {
          const li = el("li");
          const icon = STATUS_ICON[step.status] || "○";
          li.appendChild(el("span", "badge", icon));
          li.appendChild(el("span", "", step.title || ""));
          ul.appendChild(li);
        });
        card.appendChild(ul);
      }
    }

    if (Array.isArray(task.touched_files) && task.touched_files.length > 0) {
      card.appendChild(el("div", "subhead", "即時改動檔案 (" + task.touched_files.length + ")"));
      const chips = el("div", "chips");
      task.touched_files.forEach((f) => chips.appendChild(el("span", "chip mono", f)));
      card.appendChild(chips);
    }

    if (Array.isArray(task.recent_tools) && task.recent_tools.length > 0) {
      card.appendChild(el("div", "subhead", "最近工具流"));
      const stream = el("div", "tool-stream");
      task.recent_tools.slice().reverse().forEach((tr) => {
        const row = el("div", "tool-item");
        row.appendChild(el("span", "mono", (tr.ok ? "✓ " : "✕ ") + (tr.tool || "-")));
        row.appendChild(el("span", "", (tr.duration_ms || 0) + " ms"));
        stream.appendChild(row);
      });
      card.appendChild(stream);
    }
    return card;
  };

  const renderHistoryTask = (task, isOpen) => {
    const det = el("details", "hist");
    if (task.task_id) det.dataset.taskId = task.task_id;
    if (isOpen) det.open = true;
    const sum = el("summary");
    const left = el("span", "meta-row");
    left.appendChild(el("span", "mono", task.task_id || "-"));
    left.appendChild(el("span", phaseBadgeClass(task.phase), task.phase || task.status || "-"));
    const right = el("span", "meta-row");
    const calls = task.telemetry ? task.telemetry.total_calls : 0;
    right.appendChild(el("span", "badge", calls + " 次呼叫"));
    right.appendChild(el("span", "badge", fmtSec(task.elapsed_sec)));
    sum.appendChild(left);
    sum.appendChild(right);
    det.appendChild(sum);

    if (task.prompt_preview) {
      det.appendChild(el("p", "prompt", task.prompt_preview));
    }
    if (task.telemetry && task.telemetry.by_tool) {
      const entries = Object.entries(task.telemetry.by_tool).sort((a, b) => (b[1].calls || 0) - (a[1].calls || 0));
      if (entries.length > 0) {
        const chips = el("div", "chips");
        entries.forEach(([name, st]) => {
          const avg = st.calls ? Math.round((st.total_duration_ms || 0) / st.calls) : 0;
          chips.appendChild(el("span", "chip mono", name + " ×" + st.calls + " (avg " + avg + "ms)"));
        });
        det.appendChild(chips);
      }
    }
    return det;
  };

  const render = (data) => {
    document.getElementById("version").textContent = "v" + (data.version || "-");
    document.getElementById("root").textContent = data.root || "-";
    const conn = document.getElementById("conn");
    conn.className = "badge ok";
    conn.textContent = data.delegate ? "Delegate 啟用" : "即時連線";
    const activeIds = Array.isArray(data.active_task_ids) ? data.active_task_ids : [];
    document.getElementById("active-count").textContent = "活躍任務 " + activeIds.length;
    document.getElementById("inflight-count").textContent = "執行中呼叫 " + (data.in_flight_calls || 0);
    document.getElementById("updated-at").textContent = new Date().toLocaleTimeString();

    const tasks = Array.isArray(data.tasks) ? data.tasks : [];
    const activeTasks = tasks.filter((t) => !TERMINAL.has(t.phase));
    const historyTasks = tasks.filter((t) => TERMINAL.has(t.phase));

    const activeBox = document.getElementById("active-tasks");
    if (activeTasks.length === 0) {
      activeBox.replaceChildren(el("div", "empty", "目前沒有進行中的任務。"));
    } else {
      activeBox.replaceChildren(...activeTasks.map(renderActiveTask));
    }

    const histBox = document.getElementById("history-tasks");
    const openHist = new Set(
      Array.from(histBox.querySelectorAll("details.hist[open]"))
        .map((node) => node.dataset.taskId)
        .filter(Boolean)
    );
    document.getElementById("hist-count").textContent = historyTasks.length + " 筆";
    if (historyTasks.length === 0) {
      histBox.replaceChildren(el("div", "empty", "尚無歷史任務。"));
    } else {
      histBox.replaceChildren(
        ...historyTasks.map((t) => renderHistoryTask(t, openHist.has(t.task_id)))
      );
    }

    const ts = data.tool_summary || {};
    const totalCalls = ts.total_calls || 0;
    const fastCalls = ts.fast_tool_calls || 0;
    const legacyCalls = ts.legacy_search_calls || 0;
    const ratio = totalCalls > 0 ? Math.round((fastCalls * 100) / totalCalls) + "%" : "-";
    document.getElementById("fast-ratio").textContent = "高速佔比 " + ratio;

    const kpis = document.getElementById("tool-kpis");
    kpis.replaceChildren(
      el("span", "badge", "總呼叫 " + totalCalls),
      el("span", ts.total_errors ? "badge err" : "badge", "錯誤 " + (ts.total_errors || 0)),
      el("span", "badge ok", "高速工具 " + fastCalls),
      el("span", "badge", "傳統搜尋 " + legacyCalls)
    );

    const tbody = document.getElementById("tool-rows");
    const rows = Array.isArray(ts.by_tool) ? ts.by_tool : [];
    if (rows.length === 0) {
      const tr = el("tr");
      const td = el("td", "empty", "尚無工具呼叫紀錄。");
      td.colSpan = 5;
      tr.appendChild(td);
      tbody.replaceChildren(tr);
    } else {
      tbody.replaceChildren(...rows.map((r) => {
        const tr = el("tr");
        tr.appendChild(el("td", "mono", r.tool || "-"));
        tr.appendChild(el("td", "num", r.calls || 0));
        tr.appendChild(el("td", "num", r.errors || 0));
        tr.appendChild(el("td", "num", r.avg_ms || 0));
        tr.appendChild(el("td", "num", r.max_ms || 0));
        return tr;
      }));
    }
  };

  let timer = null;
  const poll = async () => {
    if (document.hidden) return;
    try {
      const res = await fetch("/ui/state", { cache: "no-store" });
      if (!res.ok) throw new Error("HTTP " + res.status);
      render(await res.json());
    } catch (_) {
      const conn = document.getElementById("conn");
      conn.className = "badge err";
      conn.textContent = "連線中斷";
    }
  };

  const start = () => {
    if (timer) clearInterval(timer);
    poll();
    timer = setInterval(poll, 2000);
  };

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      if (timer) { clearInterval(timer); timer = null; }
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
