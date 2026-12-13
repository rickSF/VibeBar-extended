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
