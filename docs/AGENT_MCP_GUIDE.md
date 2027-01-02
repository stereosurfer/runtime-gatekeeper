# Runtime Gatekeeper：Agent MCP 操作指南

需要執行工單時，用 `mcp` 申請與釋放本單租約。日常盤點用 `mcp-observe`，直接查詢 `runtime.observe`，無須建立工單或租約。兩種入口均由本次隨附的 Apple Silicon 執行檔提供。

## 需要准入的工單流程

1. **每個新工作只送一次 `runtime.request`。** 在同一份 request 中列出這項工作必需的所有服務，不要逐項試服務，也不要自行查程序、port、RAM 或執行環境。
2. **只有收到 `READY` 才開始依賴這些服務的工作。** 記下回傳的 `runtime_id`。
3. 收到 `BLOCKED_RESOURCE` 時，停止需要該環境的工作，把下方列出的資源數字和服務名稱原樣回報使用者，等待使用者裁決。不得自行停止服務、呼叫 cleanup、殺程序或降低工作需求。
4. 使用者處理資源後若仍要繼續，使用**相同 `job_id` 和完全相同的 request** 重試。不要在等待重試時 release；blocked 工作不持有服務 lease。若使用者取消且不再重試，可用回傳的 `runtime_id` 呼叫 `runtime.release` 關閉工作紀錄。
5. 收到 `BLOCKED_SERVICE` 時，回報 `unavailable` 服務及錯誤原因。不要假設服務已就緒；由使用者或管理員處理後，才用相同 request 重試。
6. 工作完成、失敗或取消後，若曾取得 `READY`，以該次回傳的 `runtime_id` 呼叫一次 `runtime.release`。Release 只解除工作租約，**不會停止共享服務**。

不可自行呼叫 `services.start`、`services.stop`、`services.restart` 或 `runtime.cleanup`。`runtime.request` 會按設定啟動所需的 managed 服務；其餘服務控制保留給使用者。也不要把 Agent 名稱當成已驗證的使用者身分。

## 開始前：管理員設定一次

Runtime Gatekeeper daemon 必須先運行。MCP stdio bridge 是客戶端啟動的連線程式，不會代替 daemon；若連線失敗，回報 MCP 服務目前不可用，不要自行啟動第二個 daemon 或改查系統環境。

若尚未部署 daemon，可在專案目錄前景啟動：

```sh
shasum -a 256 -c bin/SHA256SUMS
./bin/runtime-gatekeeper check runtime.yaml
./bin/runtime-gatekeeper serve runtime.yaml
```

如果已由 LaunchAgent 或其他管理方式運行，不要再啟動第二份。設定檔中只有已登錄的 service ID 能放進 `requires`。範例設定的 `demo-worker` 是安全的內建 HTTP fixture；`omlx`、`lmstudio`、`comfyui` 是唯讀 discovered 項目，Gatekeeper 不會替它們啟動程序。個人設定中的 service ID 以該機器的 `runtime.yaml` 為準，不要猜名稱，也不要把尚未登錄的程序冒認為服務。

GitHub 附帶的 macOS 執行檔目前未經 Developer ID 簽章與 Apple 公證，系統可能會阻擋執行。若遇到此情況，請依 README 的建置方式從可信任的原始碼編譯；不要為了讓 Agent 連線而停用 Gatekeeper。

### 驗證唯讀觀察

依 [README](../README.md) 啟動獨立測試 daemon 後，在第二個終端進入同一個專案目錄。下例以 stdio 完成 MCP 握手、列工具，再讀取主機及 `sample` 的觀察值：

```sh
./bin/runtime-gatekeeper mcp-observe runtime-smoke.yaml <<'JSONRPC'
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"read-only-check","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"runtime.observe","arguments":{}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"runtime.observe","arguments":{"service_id":"sample"}}}
JSONRPC
```

回覆 2 應列六項查詢工具，包含 `runtime.observe`。回覆 3、4 的 `result.isError` 應為 `false`，`result.structuredContent.observation_only` 為 `true`，並有 `snapshot.id`。回覆 4 的服務列應有 `sample`；範例未設定原生佇列來源，佇列數量為未知。面板與 MCP 的 CPU、RAM 和 swap 可在 `snapshot.id` 相同時逐項核對。

### Hermes Agent

在 Hermes 使用的設定檔（預設 profile 為 `~/.hermes/config.yaml`）加入以下區段。將兩個路徑換成此機器上的絕對路徑；試跑時，設定檔路徑須指向測試 daemon 的 `runtime-smoke.yaml`。本例供需要申請租約的執行器使用，觀察專用 profile 應將第一個參數 `mcp` 改為 `mcp-observe`。

```yaml
mcp_servers:
  runtime-gatekeeper:
    command: "/absolute/path/runtime-gatekeeper/bin/runtime-gatekeeper"
    args:
      - mcp
      - "/absolute/path/runtime-gatekeeper/runtime.yaml"
    enabled: true
```

保留既有 `config.yaml` 內容，將 `mcp_servers` 合併到原有設定，不要整份覆寫。重新啟動 Hermes 或依 Hermes 文件重新載入 MCP。管理員可用下列方式確認連線及工具探索：

```sh
hermes mcp test runtime-gatekeeper
```

Hermes 的 MCP 設定只會讓 Hermes 看見這些工具；每個 MCP 客戶端都要各自設定。設定 Hermes 不會自動把工具加到 Codex 或 ChatGPT。詳見 [Hermes MCP 官方文件](https://github.com/NousResearch/hermes-agent/blob/main/website/docs/user-guide/features/mcp.md)。

### 其他支援 MCP 的客戶端

若客戶端使用 JSON `mcpServers` 設定，以下為唯讀盤點範例。需准入的執行器將第一個參數改為 `mcp`；設定檔均須與目標 daemon 一致。

```json
{
  "mcpServers": {
    "runtime-gatekeeper": {
      "command": "/absolute/path/runtime-gatekeeper/bin/runtime-gatekeeper",
      "args": [
        "mcp-observe",
        "/absolute/path/runtime-gatekeeper/runtime.yaml"
      ]
    }
  }
}
```

請依該客戶端的 MCP 設定格式放置這段設定。不要把私人的絕對路徑或使用者設定檔提交到 GitHub。

## Agent 呼叫範本

先取得工作流程已核准的 service ID、Agent 名稱和唯一 `job_id`。`requires` 必填且不可為空；Gatekeeper 會依目前設定自動展開服務相依，回傳 `expanded_requires`。`memory_bytes` 可省略，若提供，代表**經量測的額外工作記憶體**，單位是 bytes，不是服務總 RAM。不要自行估算或填入未經工作定義提供的需求。

```json
{
  "job_id": "research-20260923-01",
  "agent": "hermes",
  "requires": ["demo-worker"]
}
```

在 MCP 客戶端選擇 `runtime.request` 工具，將上面的物件作為 arguments 傳入。實際工作應使用該工作流程在本機 `runtime.yaml` 登錄的 service ID；`demo-worker` 僅供範例測試。

## 判讀回覆

### `READY`

工作可以開始。保存 `runtime_id`，不要因每個後續子步驟或工具呼叫再次 request。Gatekeeper 已核對監聽程序身分及設定的 HTTP 健康路徑；專項技能仍需核對模型、節點與輸出。若回覆 `memory_assurance: unknown`，READY 只代表互斥與目前可核對的准入條件成立，**不保證未量測的生成容量**。

### `BLOCKED_RESOURCE`

先讀 `resource`。若為 `memory`，以結果內的原始值回報使用者：

- `required`：本次額外需求，bytes。
- `available`：扣除安全保留量及現有估算後可供本次准入的量，bytes。
- `shortfall`：仍不足的量，bytes。
- `reclaimable`：daemon 擁有、沒有工作 lease 且允許手動停止的服務候選；只供使用者裁決，不代表 Agent 可停止它。
- `protected`：目前不應停止的已登錄服務及其工作使用者。

可將 bytes 換算成易讀單位，但同時保留原始數值與 service ID。不要只說「記憶體不夠」，也不要推測某個服務可以犧牲。資源狀態變更由使用者在 Dashboard 或自行管理後，Agent 才以同一 `job_id`、同一 arguments 重試。

若 `resource` 是 `exclusive_group`，回報 `protected` 中的工作與同組名稱；這表示另一筆重型工作持有租約，不表示記憶體數值不足。若 `resource` 是 `group_isolation`，表示跨組重載隔離規則生效（`protected` 含 `direction`、`effective_memory_bytes` 與 `min_memory_bytes`）；若 `resource` 是 `memory_pressure`，表示系統記憶體壓力達 `warning` 或 `critical`（見 `pressure`）。兩者若帶 `transient: true`，依 `retry_after_secs`（至少 30 秒）低頻重試相同 `job_id` 與參數；若為 `transient: false`（如 `INTERRUPTED` 舊租約）則回報管理員處理。若為 `unknown_service_startup_memory`，回報尚未量測的 managed 服務 ID，待管理員補入經量測的啟動估計。`exclusive_group`、`group_isolation` 與 `unknown_service_startup_memory` 不含 `shortfall`，`memory_pressure` 則由 `gate()` 回傳 `shortfall: 0`；這四種情況均不可回報為數值型記憶體不足，也不可編造缺額。

### `BLOCKED_SERVICE`

回報 `unavailable`、`service`、`reason` 及 `rollback`（若回傳）。常見原因是 discovered 服務尚未運行、監聽埠並非已登錄程序所有、HTTP 健康路徑失敗，或 managed 服務啟動失敗。discovered 服務只能觀察，Gatekeeper 不會接管或啟動外部程序。

### MCP 工具錯誤

如 service ID 未登錄、arguments 不合法或 daemon 無法連線，原樣回報錯誤及使用的 `job_id`。不要以 shell、PID、port 掃描或更改客戶端 provider 作為替代流程。

## Release 範本

只在 `READY` 工作結束後使用，填入 `runtime.request` 的回傳值：

```json
{
  "runtime_id": "rt-回傳的識別碼"
}
```

在 MCP 客戶端呼叫 `runtime.release`。如果工作因資源或服務阻擋而取消，且不打算重試，可用該 blocked 回覆的 `runtime_id` 關閉工作紀錄；這不會停止任何服務。若要稍後重試，保留 blocked 紀錄並重送原 request。

## 可用工具與 Agent 使用範圍

需要判讀資源時，先查本次會話實際列出的工具。若有 `runtime.observe`，傳入 `{"service_id":"已登錄的服務 ID"}` 可取得該服務的快照和可用的原生佇列證據。省略參數可查全機預留與壓力。讀取 native_queue 的 value、availability、reason、instance 及 timestamp。sampler_busy 可稍後再查一次；未取得請報未知。running/pending 只屬於該服務實例。即使只有一張租約，也缺少把這些數量配給該工單的依據。留意每個值的來源、單位、取樣時間與可用性。舊版只有 `runtime.status` 時，將缺少的佇列及圖形記憶體列為未知；需要確認服務閒置的工單請等擁有者核對。唯讀 client 使用 `runtime-gatekeeper mcp-observe runtime.yaml`。

Runtime Gatekeeper 也提供唯讀工具 `runtime.status`、`services.list/get`、`jobs.list/get`，供使用者或明確要求檢查狀態的工作查閱。正常工作路徑只需 `runtime.request` 和 `runtime.release`。服務控制與清理工具由管理員按明確決策操作，不屬於 Agent 自動排障流程。
