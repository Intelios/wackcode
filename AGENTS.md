# AGENTS.md

WackCode is a native macOS coding agent built in Rust and drawn with GPUI, with its own agent core.

**Keep this file short:** it is sent with every agent request. Area detail lives in `docs/`, and file-level invariants live in module header comments: read a file's header comment before changing it.

## Role

- You may commit freely once your work is verified and working, without asking permission first. Include a clear title and description of your changes in the commit message; never push unless asked.
- `todo.md` (gitignored) is the owner's idea list: ask before starting anything from it.

## Map

- **`apps/wackcode/`**: the app binary; opens the window and hands it to `wack-ui`.
- **`apps/gallery/`**: renders headless UI scenes to PNGs (`cargo snap`).
- **`apps/xtask/`**, **`apps/wackcode-helper/`**: assemble the `.app` bundles CEF requires (`cargo dev`, `cargo xtask bundle`) and its helper processes.
- **`crates/wack-ui/`**: views, pane tree and layout solver, theme, typography. The only crate below `apps/` that may depend on GPUI.
- **`crates/wack-core/`**: engine: projects, chats, settings, secrets, checkpoints, Git, PTYs, events.
- **`crates/wack-agent/`**: turn loop, features (plan, questions, todos, sub-agents, team, suggestions, memory, skills), sessions, compaction.
- **`crates/wack-tools/`**: core file and shell tools.
- **`crates/wack-web/`**, **`wack-browser/`**, **`wack-canvas/`**, **`wack-computer/`**, **`wack-mcp/`**: web fetch/search and public-address guard; CEF browser and browser tools; offline HTML canvases; macOS Accessibility computer use; MCP client.
- **`crates/wack-cli/`**: `wack`, the headless CLI (`cargo wack`).
- **[WackCore](https://github.com/Intelios/WackCore)** (its own repository, pinned in `Cargo.toml`): `wack_llm` (provider wire formats, streaming events, usage, retries), `wack_catalog` (model metadata from models.dev), `wackcore_agent` (when to compact, where to cut) and `wackcore_logos` (model/maker marks and matching). Other apps use it too: change it there, then bump it here as its own task.

| Touching… | Read first |
|---|---|
| Crate boundaries, engine/UI split, `v3/` data layout | [docs/architecture.md](docs/architecture.md) |
| GPUI pin, GPU costs, bumping | [docs/gpui.md](docs/gpui.md) |
| Network origins, credentials, isolation, automation socket | [docs/security.md](docs/security.md) |
| Gallery scenes, dev app automation, `cargo wack`, real LLMs | [docs/testing.md](docs/testing.md) |
| Usage ledger contract read by TokenTrail | [docs/wackcode-usage-v1.md](docs/wackcode-usage-v1.md) |

## Hard boundaries

- **Platform & toolchain:** macOS 26+ on Apple Silicon, Cargo only (`rust-toolchain.toml` is pinned on purpose). Unix/macOS-only APIs are deliberate; don't "fix" them for other platforms.
- **Security is not a trade-off:** never add a network origin, let a credential leave `secrets.json` except into the request that needs it, read or write the installed app's `~/Library/Application Support/com.wackcode.desktop/`, or ship the automation socket outside debug builds. Stop and say so if a change seems to need any of these. [Security boundaries](docs/security.md) lists the approved origins, including opt-in ChatGPT.
- **GPUI boundary & pin:** nothing in `wack-core` or below may depend on GPUI. All GPUI crates in `Cargo.toml` must share one `rev`; bumping GPUI or CEF is always its own task ([docs/gpui.md](docs/gpui.md)).
- **Tokens only in UI:** read every colour from `Theme` (`crates/wack-ui/src/theme.rs`, enforced by test) and every text style from `Type` (`typography.rs`), never raw colours or font sizes.
- **Data isolation:** app state lives under `v3/` in the data folder; never read or write legacy root files outside the shared usage ledger ([docs/wackcode-usage-v1.md](docs/wackcode-usage-v1.md)).
- **Non-goals:** do not propose or add embedded code editors, per-action tool-call approval prompts (Computer use's once-per-chat app card is the sole access prompt), automatic branch merging, notarization, or auto-updates.

## Design & conventions

- **Native macOS character:** window frame around frosted-glass sidebar and stage panes over optional image backdrops; pills and circles; serif (`Type::Display` / `Title`) reserved for display hierarchy; centred chat, new-chat, and welcome columns; custom draggable title strip, `⌘⇧⌥⌃` glyphs, and `Settings › Section` naming.
- **Themes & motion:** fifteen fixed themes in light and dark (no custom colour pickers). Check UI changes across light, dark, vivid/sweeping themes, Mono, and a backdrop. Accent recolours interaction only; danger, warning, diff, success, and Ultra's prism stay fixed. Every animation must honour Reduce Motion with a still end state. Anything needing screen space beside the chat is a pane, keeping the transcript above its minimum width.
- **Rust & state:** fallible functions return `Result<T, String>` with user-facing sentences; no `anyhow` or `thiserror` in workspace crates. Git runs via the `git` CLI (no `git2`). Keep state in models rather than views so closing or switching panes loses nothing.
- **Tests:** unit tests live in inline `#[cfg(test)]` modules using `tempfile` for disk I/O. UI changes require adding or updating gallery scenes and inspecting the rendered PNGs.

## Commands

| Command | Purpose |
|---|---|
| `cargo check --workspace` | Fast compile check |
| `cargo test --workspace` | Run workspace test suite |
| `cargo clippy --workspace` | Lint workspace |
| `cargo snap --list`, `cargo snap <scene> --theme dark` | Render headless UI scenes to PNG |
| `cargo dev` (`--smooth` for 60/120 Hz) | Build and run `WackCode Dev.app` with `target/automation.sock` |
| `cargo xtask bundle` | Build, ad-hoc sign, and install `target/release/WackCode.app` into `/Applications` |
| `cargo wack run "…"` | Run the agent from the shell ([docs/testing.md](docs/testing.md)) |
| `cargo deny check licenses` | Verify dependency licences after adding or bumping crates |

**Real LLMs:** use only the connection named **Testing (AI Agents may use this too)** via the dev app or `cargo wack`. Never read keys from `secrets.json`, copy connections from the installed app's folder, or use another connection.
