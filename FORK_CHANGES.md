# GemLatch-Fast 個人修改紀錄

本倉庫為個人維護的強化分支版本，對外稱作 **GemLatch-Fast**（建構於上游 `DicSeek/gemlatch` 之上，融入 `agy-fast` 與 `Gemini Space` 的高價值實戰能力）。

為了確保未來隨時能無衝突同步上游更新，並且讓原本的啟動批次檔與連線設定免重設即可沿用，程式碼內部的套件名與執行檔名維持 `gemlatch` / `gemlatch.exe`，所有個人新增改動統一記錄於本檔。

---

## 1. 版本與基準資訊

- **個人版名稱**：GemLatch-Fast
- **個人分叉倉庫**：`https://github.com/Kerrychencl/gemlatch-fast`
- **上游原始倉庫**：`https://github.com/DicSeek/gemlatch`
- **目前對齊的上游基準版本**：`v0.8.3`（`9587a7c`，已包含上游 PR #58、#60、#61、#62、#63、#64、#65、#68、#69 修復：含 Worker Schema 精簡與傳輸量減半、Neon `Connecting` 卡頓自動自救、統一脫敏 DOM 錯誤日誌 `errors.jsonl`、Lexical 新版輸入框 `@應用名` 辨識與訪客頁登入檢查修正）
- **核心合併版本**：個人分叉 PR #2–#14（涵蓋兩波功能整合、實戰穩定度修補、品質審查加固、三批全倉體檢優化、單路超時寫檔攔截、上游 `v0.8.3` 同步，以及工具遙測、本機 `/ui` 即時進度面板、改檔自動化強化與審查修補）
- **外部依賴變動**：**0 個新增第三方套件**，並主動精簡移除 **14 個**不再需要的套件（完全純 Rust 實作，零額外執行環境依賴）

---

## 2. 個人版專屬新增與修改清單（與上游原版的差異）

### 第一波：安全改檔引擎與多語言精簡大綱

| 項目 | 個人版新增的功能 | 涉及檔案（新建標註 `[新增]`） |
|---|---|---|
| 安全補丁引擎強化 | 保留原始換行格式（CRLF/LF/混合）與編碼標記（BOM）；新增 1-based 行數範圍鎖定；行尾空白容錯（維持縮排嚴格）；新增預演（`dry_run`）與容錯（`best_effort`）模式；零命中時提供經過敏感資訊遮罩的近似行診斷。 | `src/tools/patch_match.rs` `[新增]`、`src/tools/patch.rs`、`tests/patch_engine.rs` `[新增]` |
| 多語言大綱與骨架模式 | 在不改動原版 Rust／TypeScript 行為的前提下，擴充支援 Python、JS/JSX/Go、HTML/Vue/Svelte/CSS/SCSS、Markdown/YAML/JSON/SQL 等 10+ 語言家族，並新增只看介面簽名、自動收合函式主體的精簡骨架模式（`skeleton`）。 | `src/outliners.rs` `[新增]`、`src/outliners/{brace,data_sql,js_go,markup_css,python,skeleton}.rs` `[新增]`、`src/symbols.rs`、`src/tools/read.rs`、`tests/multi_outline.rs` `[新增]` |

### 第二波：平行搜尋與執行穩定度強化

| 項目 | 個人版新增的功能 | 涉及檔案（新建標註 `[新增]`） |
|---|---|---|
| 平行批次搜尋（`batch_search`） | 單次同時執行 1–16 組查詢（支援文字、正規、檔名、模糊、符號、關聯檔、唯讀 Git 7 種模式與 3 種輸出精簡模式），自動過濾鎖定檔與壓縮檔，水填充公平分配輸出預算，並支援遮罩後溢位存檔。 | `src/tools/batch_search.rs` `[新增]`、`tests/batch_search.rs` `[新增]` |
| 網頁端介面相容清理 | 對接 Gemini 網頁端角色時自動清理不相容的 JSON Schema 欄位（保留本機與原版標準測試契約不動）。 | `src/schema_clean.rs` `[新增]` |
| 框架感知輸出壓縮 | 自動去除終端機控制碼與進度條覆寫雜訊，先執行敏感資料遮罩再針對 Cargo、TSC、Pytest、Vitest/Jest、Go、Node 等工具精簡錯誤重點（支援指令可選 `compact` 開關）。 | `src/output_compactor.rs` `[新增]`、`src/tools/exec_delegate.rs` |
| 平行唯讀檢查（`run_checks`）與強化快取 | 單次平行執行 1–12 組唯讀檢查並支援遇錯快停（即使關閉一般終端權限亦安全可用）；擴充驗證快取涵蓋更多只讀檢查工具，嚴格拒絕修改型參數，並對被 `.gitignore` 排除的原始碼變動自動失效防誤判。 | `src/tools/run_checks.rs` `[新增]`、`src/exec.rs`、`src/verification_cache.rs` |
| 45 秒自動轉背景與任務管理（`shell_task`） | 指令可選 45 秒智慧等待，超時自動轉為受管背景任務並釋放鎖定，提供列出、查詢進度與乾淨終止行程樹功能。 | `src/tools/shell_tasks.rs` `[新增]`、`src/tools/exec_delegate.rs`、`tests/exec_hardening.rs` `[新增]` |

### 第三波：實戰穩定度修補與輸出清理（PR #3）

| 項目 | 個人版新增與修復內容 | 涉及檔案 |
|---|---|---|
| 送出狀態未明防空轉與結束碼拆分（P0） | 網頁端送出確認逾時（非明確遭攔截亦非授權卡片）時，不再立刻撤銷本機閘道任務，改保留原任務進入正常等待迴圈，待延遲領單或頁面出現匹配任務編號即自動接軌完成（零重複送出）；若等滿期限仍無回應才結束並回傳專屬結束碼 `16`（`send_state_unknown`），與瀏覽器真斷線的 `12`（`cdp_unavailable`）徹底區隔。 | `src/delegate/mod.rs`、`src/delegate/watchdog.rs`、`src/delegate/batch.rs`、`src/delegate/report.rs`、`src/delegate/tests.rs`、`tests/delegate_e2e.rs`、`tests/swarm_e2e.rs` |
| 閘道內建提示詞補齊高速工具（P1） | 在委派觸發提示詞、唯讀交叉審查提示詞與多路併發 `task_id` 提醒中，補入 `batch_search`、`code_outline`（`skeleton` 模式）、`run_checks` 與 `shell_task`，讓網頁端 AI 主動使用新版工具並正確攜帶任務編號。 | `src/delegate/watchdog.rs`、`src/delegate/review.rs` |
| 自動驗收輸出壓縮與 PowerShell 進度標籤過濾（P2） | 過濾 Windows PowerShell 5.1 產生的 `#< CLIXML` 與 `<Objs ...><Obj S="progress">...</Objs>` 進度雜訊（同時保留真實錯誤／警告與穿插文字），並將輸出壓縮器接上委派自動驗收管線，嚴格維持「先執行敏感資料遮罩、再壓縮截斷至 UTF-8 安全上限」。 | `src/output_compactor.rs`、`src/tools/exec_delegate.rs`、`tests/exec_hardening.rs` |

### 第四波：品質審查安全與效能加固（PR #4、PR #5）

| 項目 | 個人版修復與優化內容 | 涉及檔案 |
|---|---|---|
| 批次搜尋沙盒溢位防護與權限檢查（PR #4） | 預設沙盒模式停用沙盒外暫存溢位寫檔並提示縮窄查詢條件（僅非沙盒模式寫入遮罩後溢位檔）；Unix 環境嚴格檢查暫存目錄權限與擁有狀態防共用目錄風險。 | `src/tools/batch_search.rs`、`tests/batch_search.rs` |
| 續接對話延遲回執嚴格核對與範本同步（PR #4） | 延遲頁面回執改為強制核對相符任務編號，杜絕續接舊對話畫面微調誤判送達；同步補齊中英文委派範例的結束碼 `16` 條目。 | `src/delegate/watchdog.rs`、`examples/delegation-rule.md`、`examples/delegation-rule.en.md` |
| 驗證快取共用指紋、背景計算與源碼過濾（PR #5） | `run_checks` 平行檢查改於背景執行緒計算一次共用工作區指紋（不阻塞非同步事件迴圈、不重複掃描），且被忽略檔案僅雜湊源碼與設定檔，避免大型日誌或備份檔使快取靜默失效。 | `src/verification_cache.rs`、`src/tools/run_checks.rs` |
| 背景終端任務改按啟動時間淘汰（PR #5） | 滿額淘汰已完成任務時改比對實際啟動時間，避免編號跨位數時字典序錯位淘汰新紀錄。 | `src/tools/shell_tasks.rs` |

### 第五波：全倉品質體檢修復、模組拆分與依賴瘦身（PR #6–PR #9）

| 項目 | 個人版修復與優化內容 | 涉及檔案（新建標註 `[新增]`） |
|---|---|---|
| 任務封存上限與網頁腳本防崩潰（PR #6） | 為歷史任務封存目錄加上數量上限（最多保留最新 200 份，自動跳過非 JSON 檔與符號連結），並以安全邊界檢查取代 `read_last_reply` 執行期強制取值，避免腳本變動時當機。 | `src/task_bus.rs`、`src/gemini_dom.rs` |
| 鎖防中毒恢復、寫盤快取與超大模組拆分（PR #7） | 全面移除任務匯流排與背景終端管理器的鎖中毒恐慌（改採無中毒恢復）；為已結案任務加上帶遮罩版本號的序列化寫盤快取（換遮罩或補寫欄位自動失效）；將過長的批次搜尋與受管路由依職責拆為獨立子模組。 | `src/task_bus.rs`、`src/tools/shell_tasks.rs`、`src/tools/batch_search.rs`、`src/tools/batch_search/{budget_spill,git_query}.rs` `[新增]`、`src/main/managed.rs`、`src/main/managed/{routes_batches_state,routes_batches_submit,routes_leases}.rs` `[新增]` |
| 單檔搜尋去重與移除舊搜尋套件（PR #8） | 讓 `code_search` 共用 `batch_search` 的逐行比對與上下文展開核心，刪除重複的搜尋接收器，並從 `Cargo.toml` 與 `Cargo.lock` 移除 `grep-regex`、`grep-searcher` 及其 7 個間接依賴（共精簡 9 個套件）。 | `src/tools/read.rs`、`src/tools/batch_search.rs`、`Cargo.toml`、`Cargo.lock`、`docs/reference.md` |
| `tokio` 依賴瘦身與搜尋提早截斷優化（PR #9） | 將 `tokio` 從全開（`full`）收斂為實際使用的 10 項功能，再於 `Cargo.lock` 移除 `parking_lot` 等 5 個無用套件；同時優化搜尋核心達上限即停掃、上下文改用零複製切片並依回應容量限制單檔展開量。 | `Cargo.toml`、`Cargo.lock`、`src/tools/batch_search.rs`、`src/tools/read.rs`、`FORK_CHANGES.md` |
| 單路超時／取消後孤兒寫檔硬攔截（PR #10） | 修補單路委派進入超時（`TimedOut`）、取消（`Cancelled`）或限流（`RateLimited`）終態後，網頁端後續改檔仍被放行的漏洞：不論呼叫端是否附帶任務編號，一律由閘道直接攔截寫入與執行型工具，直到新任務啟動為止（不影響唯讀檢視與正常結案後的手動操作）。 | `src/task_bus.rs`、`src/tools/mod.rs`、`src/tools/tests.rs`、`FORK_CHANGES.md` |

### 第六波：工具遙測、本機即時進度面板與改檔體驗強化（PR #13–PR #14）

| 項目 | 個人版新增與強化內容 | 涉及檔案（新建標註 `[新增]`） |
|---|---|---|
| 總說明書與多路提醒補齊 | 補齊 `SERVER_INSTRUCTIONS`（Windows／非 Windows）與多路併發提醒清單，明確引導優先使用 `batch_search`、`code_outline`（`skeleton` 模式）、`run_checks`、改檔白名單驗收與順路夾帶進度。 | `src/tools/mod.rs`、`src/tools/exec_delegate.rs` |
| 零開銷工具遙測與順路夾帶進度 | 擴充 `McpHeartbeat` 與 `TaskRecord`，於本機記憶體零開銷累加每個工具的呼叫次數、錯誤數、平均與最慢耗時，任務終結自動持久化至 `tasks.json`（完全向下相容舊檔）；並支援在既有 Worker 工具參數中順路夾帶可選 `progress` 步驟清單（脫敏、12 步上限、格式畸形靜默略過絕不影響工具執行）與即時追蹤改動檔案清單。 | `src/task_bus.rs`、`src/tools/mod.rs`、`src/tools/tests.rs` |
| 本機唯讀即時進度與儀表板（`/ui`） | 新增零外部依賴的純本機唯讀監控面板（`GET /ui` 與 `GET /ui/state`），嚴格置於 `local_only` 防護下（公網 `ngrok` 轉發與非本機 `Host` 回 `403`、`POST` 回 `405`）；採用對齊 Gemini Space 的極簡設計系統（支援系統／淺色／深色三態切換、工作台／歷史紀錄雙分頁與響應式表格，工具加速與耗時明細直接整合於工作台），每 2 秒非重疊增量更新被動五階段進度條、已耗時／靜止警示、AI 順路步驟打勾清單、即時改動檔、高速工具佔比與本機時區歷史明細；啟動腳本完成連線後預設於 9222 專用 Chrome 自動開啟並去重沿用本機監控分頁（可用 `-NoOpenUi` 略過）。 | `src/main/ui.rs` `[新增]`、`src/main.rs`、`src/main/server.rs`、`src/main/tests.rs`、`scripts/start.ps1`、`scripts/start-chrome.ps1`、`scripts/start-delegate.bat` |
| 改檔驗收失敗自動還原與 `.ps1` 自動 BOM | 為 `safe_patch` 新增可選 `rollback_on_verify_fail` 開關（預設 `false` 保持相容），驗收失敗時在鎖內自動還原快照並記錄帳本；以 `create=true` 新建 `.ps1` 腳本時自動補上 UTF-8 BOM 防亂碼（不影響既有檔案與 `.bat`/`.cmd`）。 | `src/tools/args.rs`、`src/tools/patch.rs`、`src/tools/tests.rs`、`tests/patch_engine.rs` |
| 進度、脫敏、改檔追蹤與遙測一致性修補（PR #14） | 針對第六波品質審查補齊 7 項邊界加固：部分更新 `progress` 時合併保留既有標題與步驟（忽略空白進度）；即時改動檔與進度清單於寫入與回傳雙階段統一脫敏（涵蓋金鑰輪替）；將進度與改檔追蹤收斂至實際 Worker 任務避免被本機／主控呼叫污染；改檔追蹤僅納入實際寫入的檔案（排除無變更、自動還原與跳過項）；遙測總呼叫次數與各工具加總嚴格對齊；移除不變序號的冗餘廣播並共用遙測快照組裝。 | `src/task_bus.rs`、`src/main/ui.rs`、`src/tools/mod.rs`、`src/tools/tests.rs` |

### 第七波：開發體驗強化、監控頁改版與多會話並發排隊

| 項目 | 個人版新增與優化內容 | 涉及檔案 |
|---|---|---|
| 多語言大綱描述與中文白話進度規範 | 更新 `code_outline` 描述完整列出 `src/symbols.rs` 支援語言並標明 `mode: "skeleton"`；於 Windows／非 Windows `SERVER_INSTRUCTIONS` 與 `progress` Schema 補齊 `run_checks` 僅接受 `read_only = true` 唯讀白名單（寫檔建置改用 `scoped_exec`）以及進度欄位全面以簡短繁體中文白話撰寫的引導。 | `src/tools/mod.rs` |
| `safe_patch` 缺檔相近路徑建議與驗證提示 | 修改既有檔案遇到 `NotFound` 時，於同父目錄與有上限工作區掃描（最多 1,500 檔，略過建置／快取與敏感／受保護路徑）依檔名精確／前綴／子字串／字根與編輯距離提供最多 3 筆脫敏相對路徑建議（`Did you mean: ...?`）；驗證 preset 未標記 `read_only` 時附上 `scoped_exec` 與 `allowlist.toml` 提示，並補齊單元測試。 | `src/tools/patch.rs`、`src/tools/tests.rs` |
| 本機 `/ui` 儀表板全文展開、工具中文化與成功率 KPI | `/ui/state` 維持全部舊欄位並新增 `prompt_summary`、`prompt_full`、`prompt_truncated` 與 `tool_summary.avg_completed_sec`；前端零 `innerHTML` 維持嚴格 CSP，將 KPI 升級為「工具成功率」（`ok`/`accent`/`warn-text` 分級與成功／失敗分解）與均任務耗時，任務說明新增保留展開狀態的「展開完整任務說明」，並將最近工具、工具明細表與歷史工具 chip 全面中文化。 | `src/main/ui.rs`、`src/main/tests.rs` |
| 雙會話跨專案並發與同專案禮貌排隊 | `WorkspaceManager` 新增路徑重疊檢查，允許不同專案目錄不開 worktree 直接並發寫入（同專案與父子目錄仍維持 `400 invalid_isolation` 嚴格保護）；委派觸發詞一律要求攜帶 `task_id` 與繁體中文白話進度；`delegate` 新增 `--wait-if-busy` 與跨專案 `409` 自動升級並發、同專案忙碌排隊等待，並於 `dispatch-delegate.ps1` 預設啟用（可加 `-NoWaitIfBusy` 關閉）。 | `src/main/managed.rs`、`src/main/cli.rs`、`src/main.rs`、`src/delegate/mod.rs`、`src/delegate/watchdog.rs`、`src/delegate/batch.rs`、`src/delegate/review.rs`、`examples/dispatch-delegate.ps1` |

### 共用接口與個人雲端打包設定

- **共用註冊與測試對齊**：`src/lib.rs`、`src/tools/args.rs`、`src/tools/mod.rs`、`src/tools/tests.rs`、`tests/{core_tools,delegate_bus,enhancements,snapshot_v065}.rs`、`tests/http_smoke.py`。
- **個人版專屬文件與手動編譯**：
  - `FORK_CHANGES.md` `[新增]`：本修改紀錄檔。
  - `.github/workflows/build-windows.yml` `[新增]`：獨立的手動觸發 Windows 正式版編譯腳本（不改動原版 `release.yml`，避免日後合併上游衝突）。
  - `.github/workflows/refresh-lockfile.yml` `[新增]`：手動觸發的雲端唯讀工作流，於 `ubuntu-latest` 執行 `cargo metadata` 與 `cargo check --locked` 精準重算 `Cargo.lock`（不升級無關套件版本）。
  - `.github/workflows/ci.yml`：新增 `workflow_dispatch` 手動觸發，讓任何推送上去的開發分支無需先開 PR 即可執行全套 8 項雲端檢查。
  - `.github/workflows/quality.yml`：移除個人環境不使用的 `macos-latest` 雲端測試，僅保留 `windows-latest`、`ubuntu-latest` 與格式／相容性／依賴檢查，避免免費蘋果機台排隊造成誤判紅叉。

---

## 3. 日後同步上游與更新本機的標準步驟

1. **合併上游最新更新**（在 `d:\AI_deploy_app\gemlatch-main`）：
   ```powershell
   git checkout main
   git fetch upstream
   git merge upstream/main
   git push origin main
   ```
2. **觸發雲端編譯 Windows 正式版**（不需在本機安裝 Rust）：
   ```powershell
   gh workflow run build-windows.yml --repo Kerrychencl/gemlatch-fast
   ```
3. **下載最新版執行檔並備份替換**：
   - 使用 `gh run download <run-id> --repo Kerrychencl/gemlatch-fast -n gemlatch-fast-windows-x86_64` 取得最新 `gemlatch.exe`。
   - 先暫停執行中的舊版程式、備份原本的 `d:\AI_deploy_app\gemlatch\gemlatch.exe`，再覆蓋新檔（保留 `allowlist.toml`、`.runtime` 與啟動批次檔不動）。
