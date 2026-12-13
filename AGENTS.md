# Repository Guidelines

## Project Structure & Module Organization

- `src-tauri/src/`: Rust + Tauri v2 backend — `lib.rs` (tray, lifecycle, IPC handlers), `*_quota.rs` (official CLI adapters, e.g., `codex_quota.rs`, `pty_quota.rs`), `token_index.rs` / `token_usage.rs` / `request_metrics.rs` / `retention_audit.rs` (offline log analytics), `storage.rs`, `alerts.rs`, and `updater.rs`.
- `ui/`: Bundler-free frontend (`index.html`, `app.js`, `styles.css`, `share-card.js`, `hover.*`, `toast.*`, `icons/*.svg`) served via `frontendDist: "../ui"`.
- `tests/e2e/`: Isolated Node + Playwright smoke suite (`e2e.spec.mjs`) with mocked Tauri IPC.
- `scripts/`, `src-tauri/icons/`, `assets/readme/`, `release-notes/`: Static checks (`ci-ui-check.mjs`), macOS bundler (`build-macos-app.sh`), app/README assets, and `v<version>.md` release notes.

## Build, Test, and Development Commands

- `cd src-tauri && cargo run`: Build and launch the desktop tray app locally.
- `cd src-tauri && cargo test --locked`: Run all Rust unit tests.
- `cd src-tauri && cargo clippy --locked --all-targets -- -D clippy::correctness -D clippy::suspicious -D unused_imports -D unused_variables -D dead_code`: Run CI Rust lint checks.
- `node scripts/ci-ui-check.mjs`: Verify version parity, JS syntax, HTML asset links, `I18N` `en`/`zh` parity, DOM IDs, and Tauri `invoke` handlers.
- `npm --prefix tests/e2e ci && npm --prefix tests/e2e test`: Install E2E deps and run headless Chromium tests.
- `./scripts/build-macos-app.sh` or `cd src-tauri && cargo tauri build`: Package `dist/VibeBar.app` or cross-platform installers.

## Coding Style & Naming Conventions

- **Rust**: Standard `rustfmt` (4-space indent), `snake_case` files/functions, `PascalCase` types, `SCREAMING_SNAKE_CASE` constants; name provider adapters `<provider>_quota.rs`.
- **Frontend**: Vanilla HTML/CSS/ES JS with 2-space indent, double quotes, semicolons, `camelCase` JS symbols, and `kebab-case` HTML IDs/CSS classes. Keep `I18N.en` and `I18N.zh` keys/types matched in `ui/app.js`; do not add a bundler or root `node_modules`.

## Testing Guidelines

- Add Rust tests in inline `#[cfg(test)] mod tests` blocks (`#[test]` with descriptive `snake_case` names). CI runs `cargo test --locked` on macOS, Windows, and Linux, plus advisory `cargo llvm-cov` PR coverage.
- For UI or IPC changes, run `node scripts/ci-ui-check.mjs` and add mocked-IPC `describe`/`it` cases in `tests/e2e/e2e.spec.mjs`.

## Commit & Pull Request Guidelines

- Use Conventional Commits: `<type>(<scope>): <summary>` (e.g., `feat(providers): ...`, `fix(codex): ...`, `chore(release): ...`).
- PRs must pass `rust-test`, `rust-lint`, and `ui-e2e`. Include a clear summary, linked issues, and UI screenshots for visual changes. Keep `src-tauri/Cargo.toml`, `src-tauri/tauri.conf.json`, and `release-notes/v<version>.md` synchronized on releases.

## Security & Architecture Invariants

- Preserve the **Zero-OAuth** boundary: never read OS Keychains, API keys, or OAuth tokens, and never call AI vendor HTTP APIs. Query quotas only via unmodified official CLIs, keep log scans read-only, and limit network calls to `updater.rs` (GitHub Releases).
