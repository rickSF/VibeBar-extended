# VibeBar 本机定制版改动说明

基于 `NanmiCoder/VibeBar` v0.1.16 源码（MIT），保留原有全部功能，只新增三家数据来源。

## 新增的 provider

| provider id | 显示名 | 数据位置 | 说明 |
| --- | --- | --- | --- |
| `workbuddy` | WorkBuddy | `~/.workbuddy/projects` | 本地日志，纯离线 |
| `doubaowork` | 豆包工作 | `%LOCALAPPDATA%\DoubaoWork\User Data` | 桌面端 IndexedDB，纯离线 |
| `dsh` | DeepSeek Harness | `~/.dsh/sessions` | 多帧 zstd 会话文件，纯离线 |

三者都是「本地 Token 模式」：卡片显示累计 / 今日 / 轮对话与模型明细，没有账号与额度窗口（本来也没有官方额度接口）。

## 数据来源

为不重复造解析器，三个 provider 统一读 Agent Meter 的归一化库 `~/.agent-meter/meter.db`（events 表），
口径与 Agent Meter 面板完全一致。Agent Meter 或它的定时扫描停掉后，这三项数据会停在最后一次扫描，
重新跑一次 `AgentMeter.exe scan` 即可刷新。想改成原生解析，只替换 `src-tauri/src/extra_usage.rs` 的
`scan_local_usage`，上层接口不变。

## 改了哪些文件

- `src-tauri/src/storage.rs`：新增 `PROVIDER_WORKBUDDY / PROVIDER_DOUBAOWORK / PROVIDER_DSH`，加入 `ALL_PROVIDERS`，`normalize_provider` 增加别名（`wb`、`doubao`、`deepseek-harness` 等），并把原来 `workbuddy -> codebuddy` 的映射拆开。
- `src-tauri/src/extra_usage.rs`（新增）：读 meter.db、聚合 (日期, 模型)、构造本地模式快照。
- `src-tauri/src/token_usage.rs`：扫描入口增加三家分支，事件并入同一份 `UsageEvent` 流。
- `src-tauri/src/token_index.rs`：`local_token_usage` / `range_token_usage` 把三家事件并入聚合（这三家不进磁盘索引管线）。
- `src-tauri/src/lib.rs`：`is_networked_provider` 归类为本地、`has_local_provider_logs`、`provider_custom_path` 返回 None、`fetch_provider_quota_once` 增加三分支。
- `ui/app.js`：`PROVIDERS`、`LOCAL_TOKEN_PROVIDERS`、`PROVIDER_META` 三份元数据。
- `ui/index.html`：侧栏三个 nav 项。
- `ui/icons/`：`workbuddy-color.svg`、`doubaowork-color.svg`、`dsh-color.svg`。

## 构建与安装

```powershell
cd src-tauri
cargo build --release
# 产物 target\release\vibebar.exe，覆盖 %LOCALAPPDATA%\VibeBar\vibebar.exe 即可
```

原版 exe 已备份为 `%LOCALAPPDATA%\VibeBar\vibebar.exe.orig-<时间戳>`。

## 已知限制

- 「本地会话」计数仍是 0（报告结构里没有这三家的 sessions 字段，轮对话数正常）。
- 分享页的热力图只统计原索引管线内的 CLI，不含这三家。
- VibeBar 内置的自动更新会拉官方 Release 并覆盖本定制版，需要关掉自动更新或每次更新后重新覆盖 exe。
- 设置里的「CLI 路径」没有给这三家加输入框（它们不是 CLI）。

## 追加（第二轮）

- 三家新增来源补上「本地会话数」与分享页热力图（`token_index.rs` 的 `local_token_usage` / `range_token_usage` / `heatmap_token_usage` 都并入 extra 事件）。
- 新增 `custom` 供应商：聚合 Agent Meter 已识别但不是内置卡片的 Agent；配置文件 `%APPDATA%\vibebar\custom-agents.json`，设置页「CLI 与更新」底部可自动扫描、补名称与安装路径、删除。
- 侧栏排序：`btn.style.order` —— 已安装(0) → 本地日志模式(1) → 未安装(2)。
- `ui/icons/custom-color.svg` 新增；`ui/app.js` 增加 `setupExtraAgentsPanel / renderExtraAgents`。
- Tauri 命令：`list_extra_agents`、`upsert_extra_agent`、`remove_extra_agent`。

## agy 说明

Antigravity（agy）本来就是 VibeBar 内置供应商，原生解析 `~/.gemini/antigravity` 的会话库，无需再作为自定义 Agent 接入；
本机 `agy` CLI 在 `~/.gemini/bin/agy.exe`，IDE 在 `%LOCALAPPDATA%\Programs\antigravity\Antigravity.exe`，
前者用于额度查询，后者只是 IDE 安装位置，不参与 CLI 探测。

## 第三轮：改为完全原生解析（不依赖 Agent Meter）

- 删除对 `~/.agent-meter/meter.db` 的依赖，`extra_usage.rs` 重写为本机原生解析：
  - WorkBuddy：`~/.workbuddy/projects/**/*.jsonl` → `providerData.rawUsage`
  - dsh：`~/.dsh/sessions/**/session*.jsonl(.zstd)` 多帧 zstd → `assistant/message` 的 usage
  - 豆包工作：`%LOCALAPPDATA%\DoubaoWork\User Data\<profile>\IndexedDB\chrome_doubaowork-chat*.indexeddb.leveldb`
    原生 LevelDB（.ldb 表 + .log WAL + snappy）→ V8 structured-clone → `context_window_usage`
  - 自定义 Agent：按设置里的安装路径递归扫 jsonl，通用 usage 字段识别
- WorkBuddy 首次全量扫描 1.38 GB 约 30 秒；新增增量索引 `%APPDATA%\vibebar\workbuddy-index.json`
  （按文件 mtime/size 记录已解析字节），之后扫描 1.3 秒。
- 豆包工作上游只在任务进行中保留 usage，任务结束即删除；若本机有旧 `~/.tokenmeter/tokenmeter.db`
  会作为历史回填读入（纯文件读取，没有该文件也不影响运行）。
- 实测：WorkBuddy 77,365 条 / 536 会话；dsh 1,928 条 / 17 会话。
