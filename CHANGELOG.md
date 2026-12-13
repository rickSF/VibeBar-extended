# VibeBar Extended — v0.1.16-ext.1

Fork of [NanmiCoder/VibeBar](https://github.com/NanmiCoder/VibeBar) (MIT). All original features are kept.

## Added

- New local-only providers: **WorkBuddy**, **豆包工作 (Doubao Work)**, **DeepSeek Harness (dsh)**.
- New **自定义 Agent (custom)** provider: aggregates agents discovered by Agent Meter that have no built-in card; name and install path can be edited in Settings → CLIs & Updates.
- Sidebar now sorts installed / data-bearing providers first, missing ones last.
- Local session counts and the Share heatmap now include the new providers.
- New providers run in "Local Token" mode (no account, no quota windows).

## Notes

- Data source for the new providers is Agent Meter's normalized DB (`~/.agent-meter/meter.db`).
- VibeBar's auto-update is disabled in this local build so the fork is not overwritten.

## Credits

Thanks to **NanmiCoder** for VibeBar — https://github.com/NanmiCoder/VibeBar
