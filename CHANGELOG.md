# VibeBar Extended — v0.1.16-ext.2

Fork of [NanmiCoder/VibeBar](https://github.com/NanmiCoder/VibeBar) (MIT). All original features are kept.

## Added

- New local-only providers, parsed natively on this machine (no external collector):
  - **WorkBuddy** — `~/.workbuddy/projects/**/*.jsonl` (`providerData.rawUsage`)
  - **豆包工作 (Doubao Work)** — Chromium IndexedDB LevelDB (+ WAL, snappy) → V8 structured clone → `context_window_usage`
  - **DeepSeek Harness (dsh)** — `~/.dsh/sessions/**` multi-frame zstd → `assistant/message` usage
- **自定义 Agent (custom)** provider: point it at any agent folder, it scans `*.jsonl` and recognises common usage fields; name/path editable in Settings → CLIs & Updates.
- Sidebar sorts installed / data-bearing providers first.
- Local session counts and the Share heatmap include the new providers.
- Incremental WorkBuddy index (`%APPDATA%\vibebar\workbuddy-index.json`): first scan of 1.38 GB ≈ 30 s, later scans ≈ 1.3 s.

## Notes

- Doubao Work only keeps token usage while a task is running; finished-task records are deleted upstream. Historical rows are optionally read from a pre-existing `~/.tokenmeter/tokenmeter.db` if present — a plain file read, no program launched.
- VibeBar auto-update is disabled in this build so the fork is not overwritten.

## Credits

Thanks to **NanmiCoder** for VibeBar — https://github.com/NanmiCoder/VibeBar
