# Relay

**Switch agents. Keep your context.**

Relay is a local-first Windows development workspace for Codex, Claude Code, Antigravity and Ollama. Its Rust core keeps project memory, session history and selected skills available across agent switches.

Relay opens folders and text files in a desktop workbench. The Rust application owns provider runs and project memory. Tauri 2 hosts the workbench in a native Windows window using Microsoft Edge WebView2.

## Open a project

Extract the ZIP and double-click **relay.exe**. Select a folder, check the full path, then choose **Yes**. Use **File → Open Folder** to switch folders or **File → Open File** to select a file directly. If the selected file is outside the current folder, Relay opens its containing folder and shows the file in the editor.

You can also open a project from PowerShell:

```powershell
.\relay.exe 'C:\path\to\your-project'
```

Git enables Source Control when a repository root is open. File browsing and editing also work without Git. Windows must have the Microsoft Edge WebView2 Runtime. Installed coding-agent CLIs must be on PATH. Ollama uses its local server on port 11434 and curl.

## Workbench

The sidebar is the project Explorer. The left rail opens the task workspace or file editor. Use its **More** menu for Agents, Project Memory, and Source Control.

| View | What you can do |
| --- | --- |
| Task workspace | Open separate session tabs, follow live run activity, read earlier turns, or stop a run |
| Explorer | Expand folders, filter paths, and open files from the sidebar |
| File editor | Edit and save UTF-8 files up to 128 KiB, or reload the version on disk |
| Project memory | Edit project notes, review a checkpoint, or search the archive on the current branch |
| Source control | See the branch, revision, and changed paths |
| Agents | See installed agents, enable and reorder them, and manage models and accounts in Settings |

Use **Ctrl+Shift+P** to search commands, **Ctrl+O** to open a folder, **Ctrl+Shift+O** to open a file, **Ctrl+N** for a new session, **Ctrl+Shift+T** to reopen a closed tab, **Ctrl+Enter** to run the selected task, and **Ctrl+S** to save the active file or context note.

Explorer stays visible while you work in other views. It shows empty folders and files ignored by Git. Relay keeps internal Git and Relay data and symbolic links out of Explorer. Select a file to open it in the editor. Larger UTF-8 files have a read-only preview. If a file changes on disk after you open it, Relay keeps your edits in the editor and asks you to reload before you can save. File saves wait until the active agent finishes.

Right-click a file or folder for its Explorer actions. Right-click blank space or use the **Explorer actions** button to create an item at the root. **Delete** asks before moving the item to the project’s `.relay/trash/` recovery folder. Each recovery record contains the item under `contents/` and its original relative path in `original-path.txt`. Restore by moving the item back to that path.

Each open folder has its own project ledger under `.relay/`. Open **Project memory → IDE global memory** to save preferences shared by all Relay projects on this Windows account. The note is stored in `%LOCALAPPDATA%\Relay\Memory\GLOBAL.md`. Relay includes a limited, redacted excerpt in provider prompts. Save project-specific details in that project’s ledger.

Each tab keeps its own saved runs and earlier turns. You can draft or review tasks in another tab while an agent works. Relay runs one agent at a time in this workbench. Open **Chat History** in the sidebar menu to search and page through saved prompts and responses for any session, including closed tabs. The recent conversation shows a bounded set of turns, while the history table retains completed turns. A session-scoped SQLite full-text index ranks earlier task and response matches for context retrieval. Existing histories are indexed on upgrade without discarding turns. The Memory screen shows session and checkpoint counts, and the composer displays the configured handoff route. Unsent drafts stay in the open window. Upgrading imports the turns still retained by older versions.

Open **Skills** from the sidebar menu to import a `SKILL.md` file or create Markdown instructions. Choose **This project** or **All projects**, then enable the skill. Enabled skills are selected by task relevance, explicit `/skill-name` invocation, or the **Include on every task** option. Project skills with the same name take precedence over global skills. Relay passes bounded, redacted instruction excerpts to all supported provider adapters. Imports include the Markdown file itself. If a skill relies on supporting files or scripts, make those available separately in the project and reference them explicitly when needed.

Use **Set model** in a provider's row to pass a model ID or alias accepted by that CLI. **Use default** clears an override for a cloud provider. Ollama requires an installed local model name. Each fallback uses the model set in its own provider row.

Choose **Browse models** to load the Codex or Antigravity CLI catalog or list models installed in Ollama. Claude Code shows supported aliases. When a catalog fails to load, you can retry or enter a model ID directly in Settings.

### Account profiles

Open **Agents** to see the CLIs Relay detects from PATH and standard native installation folders. Use **Scan again** after installing an agent. Check the agents you want to use and move them up or down to set their run order. Open an agent’s **Settings** for its model, accounts, and account order.

Choose **Add account** in an agent’s Settings and give the account a nickname. Under **Starting account**, choose the profile to use for that agent in the current project. Relay keeps the same workspace, project ledger, and task tabs when you switch profiles. **CLI default** uses the agent’s regular configuration, including an existing sign-in.

- **Codex**. Choose **Add and sign in** in Relay and complete Codex’s own browser sign-in. Repeat with the other account. Each named profile uses its own Codex credential file.
- **Claude Code**. Give each profile its own Anthropic Console API key. Relay shows the environment variable name for the profile. Set that variable securely in the environment that launches Relay, then restart Relay. The unmodified Claude Code CLI receives only the selected profile key.
- **Antigravity**. For a Google Cloud project with Antigravity access, set `CLOUDSDK_CONFIG` to the displayed profile folder in a separate terminal and run `gcloud auth application-default login --project YOUR_PROJECT`. Relay uses that profile’s Application Default Credentials. Native Google account sign-in remains available through **CLI default**.

The profile folders live under `%LOCALAPPDATA%\Relay\Profiles`. Keep them outside the codebase. Relay passes credentials to the selected provider's local CLI and keeps them out of the project ledger and UI.

Choose **Remove** beside a named account and confirm to remove it from Relay’s account list on this device. Relay clears that account from the current project’s route and keeps its local profile under `%LOCALAPPDATA%\Relay\Profiles\Removed`. An already open or saved project pointing to a removed account may ask you to select another account.

In the agent’s **Settings**, turn on **Switch accounts on usage limits**. Check the accounts Relay may use automatically and use the arrows to set their order. Turn on **Start with the first ready account below** to let the list choose the first account too. Setup-required profiles are skipped during automatic switching. Unchecked profiles remain available for manual selection.

Relay saves a handoff checkpoint before starting the next account with the same task, workspace, and session. When account fallback runs out of eligible profiles, Relay can move to the next provider if provider fallback is enabled. The activity feed shows the profile used for each attempt.

For a Codex-to-Claude handoff, enable both agents, put Codex above Claude, and enable **Switch on rate or usage limit**. Relay keeps the original task and workspace when a recognized quota response moves it to the next enabled provider. Native provider permissions still govern edits and commands. Ollama returns text suggestions.

## Project memory

The desktop edition opens the same project-local .relay/ files and SQLite database. Relay prepares up to 18,000 bytes of project evidence for each provider turn, including bounded excerpts of earlier turns in the selected session. It archives older checkpoints by count and age and keeps relevant history searchable. Each enabled cloud fallback can receive the task and selected project context. Run activity shows recognized provider events as they arrive and uses a waiting status while an adapter has no new output.

## Build and test

Use a current stable Rust toolchain and the MSVC linker:

```powershell
cargo build --locked --release
cargo test --locked --release
```

The Cargo build produces `target/release/relay-desktop.exe`. The portable archive calls the same executable `relay.exe`.

The portable release includes Tauri's Rust configuration and the frontend files. Tauri manages the window, and rfd opens the native folder picker. Axum and Tokio continue to run the local project API and agent processes. The packaged runtime uses a free loopback port for the workspace UI. For local API diagnostics, use `relay.exe --headless <project folder> [port]` with redirected command output.

The in-window navigation policy restricts the workbench to its assigned loopback origin. The native project picker is opened by one same-origin navigation action. Project content flows through Relay's existing authenticated API.

## Contributing and privacy

See [CONTRIBUTING.md](CONTRIBUTING.md) for development and verification. See [SECURITY.md](SECURITY.md) for local data, credentials and reporting security issues. Relay is licensed under the [MIT License](LICENSE).

The desktop build currently targets Windows. Provider CLI availability, authentication, model choices and rate-limit handling depend on the installed tools. Automatic handoff follows the enabled account and agent route after recognized quota failures; ordinary execution errors stop the run for review. An interrupted task can be restored to the composer before the user sends it again. Existing work remains in the selected folder.
