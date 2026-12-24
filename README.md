<p align="center">
  <img src="apps/wackcode/icons/128x128@2x.png" width="112" height="112" alt="WackCode icon: a black rubber duck on a lime tile">
</p>

<h1 align="center">WackCode</h1>

<p align="center">
  <strong>A native macOS coding agent built in Rust and GPUI.</strong><br>
  Your own models, API keys or ChatGPT plan. No WackCode account, backend or telemetry.
</p>

<p align="center">macOS 26+ · Apple Silicon · AGPL-3.0</p>

![WackCode coding chat over a frosted glass backdrop, showing an inline file-changes card, a commit milestone row, and the composer.](docs/images/hero.png)

WackCode is a home on your Mac for working with coding models. Open a project, ask for what you want, and let the agent read files, write code, run tests, check its work in a browser or native Mac app, and lay out UI options on a canvas beside the chat.

Version 3 is a ground-up rewrite in Rust on top of GPUI (the Metal-rendered UI framework behind Zed), with its own agent core. There is no Electron, no web view drawing the app, no Node worker, and no wrapper around someone else's CLI. Your prompts go straight from your Mac to the API endpoints you configure.

## Where WackCode stands apart

- **Native Rust + GPUI, not Electron.** The UI, terminal grid, diff viewer, pan-and-zoom canvas, and agent loop all run in one native process drawn on Metal. There is no web view rendering the app, no Node worker, and no forked code editor wrapped around a chat panel.
- **Open harness, any model, no lock-in.** First-party agent apps tie their best features to one vendor's subscription or cloud relay. WackCode is AGPL-3.0, talks straight to Anthropic, OpenAI, Google Gemini, Mistral, OpenRouter, DeepSeek, Ollama, or any compatible endpoint with your own keys, and lets you read or edit every built-in system prompt.
- **Mix providers in one chat with Team mode.** Split the composer's model pill between a frontier **Lead** for planning and review and a fast, cheap **Crew** model (even on a different provider) for parallel exploration and file edits.
- **Side-by-side UI exploration on a Canvas.** Instead of rewriting project files just to try one idea at a time, the agent draws multiple offline HTML artboards side by side on an infinite board with live zero-token CSS Tweaks controls and click-to-pin element comments.
- **Background Mac app testing without losing your cursor.** Alongside its shared Chromium pane for web apps, WackCode captures covered macOS windows with ScreenCaptureKit and clicks or types through Accessibility in the background while you keep using your Mac.
- **No tool-approval popups.** WackCode never stops to ask whether it may read a file or run `cargo test`. Safety comes from automatic pre-message file checkpoints you can selectively rewind, read-only Plan modes, and one-time per-app access cards for Computer use.

---

## Steering, planning, and rewinding

### Queue first, steer when needed

While the agent is working, pressing <kbd>Return</kbd> queues your next message as a waiting bubble above the composer instead of cutting the model off. If it heads down the wrong path, click **Steer** on any queued message to interrupt the active turn and redirect it immediately while keeping the rest of your queue intact.

Long-running commands don't block the chat either. Press <kbd>⌘B</kbd> while the agent waits on a command to move it to the background, or let WackCode detect a dev server port automatically and hand control back. Background commands outlive the turn and wake an idle chat when they finish.

### Plan and Ultra Plan

Press <kbd>⇧Tab</kbd> to cycle **Build → Plan → Ultra Plan**:

- **Plan** keeps the agent read-only. It explores the codebase, asks clarifying multiple-choice questions if needed, and finishes with a structured plan card you can approve (switching straight into Build), copy, save as `PLAN.md`, or discard.
- **Ultra Plan** runs an exhaustive interview first. The agent asks focused questions above the composer with its recommended choice first, and a **Write the plan now** button whenever you've said enough.

Pair any mode with **Ultra** on the reasoning slider to push the model to its maximum thinking effort with deeper verification rules.

![Ultra Plan interviewing one question at a time above the composer, with the recommended option first and a Write the plan now button.](docs/images/planning.png)

### Checkpoints and rewind

Before every message you send, WackCode snapshots your project's files into a private shadow store outside your `.git` history. Hover or right-click any earlier message to **Retry**, **Edit** it in place, or **Rewind** the chat back to that point, picking which changed files to restore and which to keep. If you change your mind, an **Undo** row sits at the bottom of the transcript until the next run starts.

When the agent spots an unrelated bug or rough edge while working, it doesn't derail the turn or bury a note in prose. It files a **Suggested task** card under its reply that you can dismiss, start right here, or spin out into a new chat tab.

---

## A workspace of panes, not just a chat column

Every project chat owns a flexible dock beside and below its transcript (<kbd>⌥⌘B</kbd>). Drag tabs to split, stack, or resize panes; the layout solver guarantees the chat column never gets crushed, and closing a pane never kills a running shell or reloads a page.

### Canvas (<kbd>⌘⇧K</kbd>)

Instead of editing your codebase just to preview one layout at a time, the agent can draw multiple full HTML artboards side by side on an infinite GPUI pan-and-zoom board: layout directions, light and dark themes, or desktop beside phone.

![The Canvas pane beside the chat, displaying seven UI artboard directions on the pan-and-zoom board with a canvas summary card and an active comment.](docs/images/canvas.png)

- **Checked before you see it:** every `canvas` call renders offscreen first and hands the agent an automatic report of dimensions, content overflow, and console errors so broken layouts get fixed before the turn ends.
- **Live Tweaks, zero tokens:** the agent can wire sliders, toggles, and colour pickers to CSS variables and data attributes so you can dial in spacing, corner radius, or palettes instantly without another model call.
- **Pin comments to elements:** pick the Comment tool (<kbd>C</kbd>), click any button or card on an artboard, and write feedback; your pinned notes and element paths ride along with your next message.
- **Play, Present, Export:** press <kbd>Return</kbd> to turn an artboard into a live interactive page, <kbd>⌘Return</kbd> to present full-window, or export to PNG, self-contained offline HTML, or PDF. Canvases run on a locked offline origin with zero network access.

### Browser (<kbd>⌘⇧B</kbd>)

A real Chromium browser embedded in the pane. The agent can start your project's Run command, open `localhost`, inspect the accessibility tree, read console errors and network requests, click, fill forms, and capture screenshots at desktop, tablet, or phone viewports.

You and the agent share the tab cleanly: the moment you type an address or click inside the page, the tab becomes yours and the agent steps back. Scripts and response-body inspection only work on `localhost`, never on the open web.

![The built-in Browser pane running a localhost app at a Desktop 1280×800 viewport beside the chat.](docs/images/browseruse.png)

### Computer use

Turn on **Settings › Computer use** to let coding chats test and inspect native macOS apps, Electron/Tauri builds, or the iOS Simulator.

- **Works in the background:** WackCode reads windows with ScreenCaptureKit (even when covered by other windows) and clicks or types via macOS Accessibility without moving your cursor or stealing focus.
- **Per-app access cards:** the first time a chat wants to touch an app, a card above the composer asks *Allow for this chat*, *Always allow*, *Deny*, or *Never allow*.
- **Hard off-limits:** WackCode itself, terminals, password managers, Keychain, installers, and System Settings are blocked in code. If an app ever needs real pointer control, every display glows in your theme's accent and the Stop button at the top of the screen (or <kbd>⌃⌥⌘.</kbd>) takes the screen right back.

### Changes, Terminal, Build & Run, Tasks, and Agents

- **Changes (<kbd>⌘⇧G</kbd>):** every finished turn summarises the files it created or edited with expandable inline diffs right in the transcript, and commits stand out as milestone rows. Open the Changes pane to inspect the full working-tree diff file by file, virtualised so huge diffs stay instant.
- **Terminal (<kbd>⌃`</kbd>):** a native login shell rendered on GPUI's Metal grid in your active theme's colours. Highlight any terminal output and click **Add to draft** to attach the snippet straight to your prompt.
- **Build & Run:** save one-click Build and Run commands per project in the chat header. Sessions are shared across chats in the same repo and keep running when you close the pane.
- **Tasks & Agents (<kbd>⌘⇧A</kbd>):** watch live logs from background shell commands, or open the Agents pane to inspect every sub-agent's transcript, token spend, and changed files, and message a running or finished sub-agent directly.

---

## Sub-agents and Team mode

When a job splits cleanly, like exploring three subsystems at once or reviewing a diff with fresh eyes, the agent can spawn **Explore**, **Review**, and **General** sub-agents (or your own custom `.md` roles, plus any in `~/.claude/agents` if you switch them on). Up to six run in parallel, each with its own context window and session log.

For a single job, try `/swarm Review the parser and its tests in parallel, then verify the findings`. The coordinator, workers and verifier all use the chat's selected model, even with Team enabled. Pick a small model first to keep the cost down. The **Agents** pane opens with a shared board where you can follow the conversation, inspect individual sessions and send a public message to a worker. In Build, workers share the project folder. In Plan and Ultra Plan they research the plan. The next message uses your usual settings.

Turn on **Team** from the model picker to split the composer's model pill in two:

- **Lead:** your chat's main model plans the approach, coordinates tasks, reviews diffs, and talks to you.
- **Crew:** a faster or cheaper model you pick handles the bulk reading and file edits in parallel, reporting back with an automatic list of every file it touched.

![Team mode splitting the composer pill between Lead and Crew models across providers, with the Agents pane showing live token split and parallel workers.](docs/images/team.png)

In **Settings › Sub-agents**, you can also pick a small, cheap model for **Automatic titles** and **Step summaries**, turning settled groups of tool calls into short past-tense lines like *"Checked the build and fixed two warnings"* without spending your main model's tokens.

---

## Code area, Chat area, and `wack` CLI

WackCode isn't only for repositories:

- **Code (<kbd>⌥⌘1</kbd>) vs. Chat (<kbd>⌥⌘2</kbd>):** switch to the **Chat** area for everyday thinking, writing, research, or quick mockups without a project. It draws like a clean messenger (bubbles, time dividers, folded activity chips) and confines file tools to a private per-chat scratchpad with no shell access. Type `@` to reference files in Code chats, or other conversations in Chat mode.
- **`wack` in your terminal:** prefer no window for a quick job? The `wack` CLI runs the exact same Rust engine, connections, skills, MCP servers, and Team mode straight from your shell (`wack connect`, `wack run --mode plan "…"`).

## Make it yours, extend what it knows

![Settings › Appearance showing the ten built-in themes, backdrop library, and texture controls over frosted glass.](docs/images/theme.png)

- **Themes and glass backdrops:** choose Light, Dark, or System across ten built-in themes (*WackCode, Midnight, Lagoon, Verdant, Grape, Nebula, Rosé, Solar, Ember, Mono*). Drop photos into your backdrop library: crisp (or dithered, ASCII, halftone, scanlined) on the new-chat screen, softening under frosted glass once a conversation starts. Each picture remembers the theme you last paired with it, and WackCode measures luminance on import so text stays readable over every pixel.
- **Bring any model:** connect **Anthropic Messages**, **OpenAI Responses**, **Google Gemini**, **Mistral**, or any **OpenAI-compatible Chat Completions** API (OpenRouter, DeepSeek, Groq, Ollama, LM Studio, vLLM, and friends). Fetch models straight from your endpoint, and WackCode's bundled [models.dev](https://models.dev) catalogue fills in context windows, max output, vision support, and reasoning levels automatically.
- **MCP servers:** connect stdio or Streamable HTTP / SSE servers, scoped globally, to Code or Chat only, or to specific projects. Servers share connections per project, cache their tool lists so chats start without waiting, and stay deferred so their schemas don't bloat every prompt.
- **Skills, Commands, Memory, and Prompts:** write or import `SKILL.md` folders in `~/.agents/skills` (and optionally read skills from Claude Code, Codex, or OpenCode), create reusable `/command` prompt templates with live argument preview, keep per-project Markdown memory notes you can read or edit anytime, and inspect or customise every built-in system prompt in **Settings › Prompts**.
- **Web Fetch & Search:** `web_fetch` converts public web pages to clean Markdown while blocking localhost and private IPs at DNS resolution. Add DeepSeek, Brave, Tavily, SearXNG, or any custom JSON search API in **Settings › Web**, with a local meter tracking monthly search spend.

---

## Privacy and security

- **Zero telemetry.** There is no WackCode account, cloud relay, analytics SDK, crash reporter, or auto-updater. Launching the app makes zero network requests.
- **Keys stay where they belong.** ChatGPT registrations and tokens, API keys, search keys, and MCP secrets live in `secrets.json` (`0600`) inside your local Application Support folder. They are stripped from shell and MCP environments, scrubbed from error messages, never placed on command lines, and never followed across cross-origin redirects.
- **Untrusted repos don't auto-execute.** Opening a repository reads its `AGENTS.md` / `CLAUDE.md` instructions, and never loads skills, sub-agents, or MCP servers from inside the project folder.
- **Local usage ledger.** WackCode writes token counts, timing, model IDs, and outcomes (never prompts, replies, titles, or keys) to a local ledger that [TokenTrail](docs/wackcode-usage-v1.md) can chart. Switch it off anytime in **Settings › Integrations**.

Full details on network origins, browser isolation, scratchpad confinement, and computer-use boundaries live in [`docs/security.md`](docs/security.md).

---

## Getting started

WackCode builds from source with Cargo. No Node, pnpm, or full Xcode app required.

### Requirements

- A Mac with **Apple Silicon** running **macOS 26** or later
- [Rust](https://rustup.rs) (rustup installs the version pinned in [`rust-toolchain.toml`](rust-toolchain.toml)) and Xcode Command Line Tools (`xcode-select --install`)
- `git` on your `PATH` (core `grep` and `find` tools are built into the binary in Rust)

### Build the app

```sh
git clone https://github.com/Intelios/wackcode.git
cd wackcode
cargo build                # first build downloads the pinned CEF runtime (~100 MB) into target/cef/
cargo xtask bundle         # assembles, ad-hoc signs, and installs WackCode
```

The signed app remains in `target/release/WackCode.app` and is copied to `/Applications/WackCode.app`, replacing any existing install.

Open WackCode, press <kbd>⌘,</kbd> to add a provider in **Settings › Providers**, press <kbd>⌘O</kbd> to add a project folder, and send a message. Try `/init` on a repo to draft its `AGENTS.md`.

### Use your ChatGPT plan

Choose **Continue with ChatGPT** on the welcome screen or in **Settings › Providers**. Sign in through your usual browser, allow plan usage and return to WackCode. Review the account and choose **Enable ChatGPT plan**. The picker lists the models OpenAI makes available to that account. Eligibility and limits can vary by account and workspace. See [OpenAI’s guide to plan usage](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference).

When you use that connection, WackCode sends conversation context, attachments and tool results directly to OpenAI. The plan or credits can also cover sub-agents, compaction, automatic titles, step summaries and chats resumed by background tasks. Each feature uses its selected connection. The CLI can use a connection you enabled in the desktop app, for example `wack run --connection ChatGPT "Explain the project structure"`.

- **Manage usage** opens [ChatGPT usage settings](https://chatgpt.com/settings/usage). A plan limit stops the request. WackCode never retries it against a paid API key.
- **Refresh models** checks the account’s latest model list. You can rename the connection or adjust context, vision and reasoning under **Settings › Providers**.
- **Sign out** clears local tokens and asks OpenAI to revoke access. WackCode keeps the registration, account details, preferences and chats so you can reconnect the same account. **Remove connection** also drops the local registration and its model settings. Your chats stay on your Mac.
- To use another account, add another ChatGPT connection. API keys and local providers still work independently.

### Useful commands for contributors

```sh
cargo dev --smooth         # build and run WackCode Dev.app at full 60/120 Hz refresh
cargo wack connect         # add a provider connection from the terminal
cargo wack run "…"         # run the agent from your shell without opening the window
cargo test --workspace     # run the unit and integration test suites
cargo snap --list          # list headless Metal UI gallery scenes (render with `cargo snap <scene>`)
```

If you're digging into the codebase, start with [`AGENTS.md`](AGENTS.md) and [`docs/architecture.md`](docs/architecture.md). Version 2 (the Tauri + React + Pi build) remains on the `2.5-Legacy` branch.

## License

WackCode is free software licensed under the [GNU Affero General Public License v3.0](LICENSE.txt). Bundled model metadata comes from [models.dev](https://models.dev) (MIT), and the embedded browser builds on [CEF](https://bitbucket.org/chromiumembedded/cef) and Chromium. Model and provider logos come from [WackCore](https://github.com/Intelios/WackCore), mostly [Lobe Icons](https://github.com/lobehub/lobe-icons) (MIT); the marks are trademarks of their owners and appear only to identify whose model is shown. Their notices ship in the app's `Contents/Resources` folder.
