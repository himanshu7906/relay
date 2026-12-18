# Contributing to Relay

Use Windows, the stable Rust MSVC toolchain, Git and WebView2. Clone the repository and run `cargo build --locked` to build Relay. Install the CLI for whichever agents you want to exercise. The frontend lives under `ui/` and is embedded in the Rust binary; no JavaScript build step is required.

## Before opening a pull request

- Keep changes focused and preserve existing project databases and settings.
- Run `cargo fmt --all -- --check`, `cargo test --locked`, and `node --check ui/app.js`.
- Exercise changes to routing with test providers and isolated workspaces. Never use production credentials in fixtures.
- For UI changes, verify keyboard navigation, dark and light appearance, and empty, running and error states.
- Include reproduction steps for bug fixes and describe migrations and compatibility changes.

## Code layout

- `src/desktop.rs` owns the native window and project picker.
- `src/main.rs` owns the authenticated workspace API and run coordinator.
- `src/providers.rs`, `src/accounts.rs` and `src/models.rs` integrate local agent CLIs.
- `src/memory.rs`, `src/sessions.rs` and `src/skills.rs` own local context and persistence.
- `ui/` contains the native WebView workbench frontend.
