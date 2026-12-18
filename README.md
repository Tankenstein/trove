# trove

Find any coding agent chat on your machine (Claude Code, Codex, OpenCode, Copilot CLI, Pi,
Gemini CLI, Antigravity CLI) and pick up where you left off: in the right folder, with the
conversation resumed.

![trove searching coding agent chats](docs/screenshot.png)

Type to search titles, folders and messages. <kbd>Enter</kbd> resumes the chat, <kbd>Esc</kbd> quits.

Each chat shows its title with its agent, model, size, start date and last activity, then its
folder and the part that matches (or your last prompt). While searching, longer chats rank a
little higher when matches are otherwise equal. The preview shows how the selected chat started
and ended, or while searching, where it matches and the messages around each match. It sits
beside the list on terminals 130 columns or wider, and under it otherwise. Moving the selection
never moves anything else.

## Install

```
cargo install --locked trove-cli
```

See [CHANGELOG.md](https://github.com/Tankenstein/trove/blob/main/CHANGELOG.md) for release notes.

This installs the `trove` command. It needs Rust 1.89 or later, from
[rustup.rs](https://rustup.rs), and a C compiler for the SQLite built into it. `--locked`
builds with the exact dependency versions `trove` was tested with. To install from a clone
instead, run `cargo install --locked --path .`.

The first time you resume a chat, `trove` offers to add one line to your shell config (zsh,
bash or fish), so that your shell stays in the chat's folder after the chat ends. Without it,
resuming still works; you just end up back where you started.

## Usage

```
trove [words...]
trove --json [words...]
trove --pick [--json] [words...]
trove --show [--json] ID...
```

- Every word must appear somewhere in the chat: its title, its folder, the agent or model name
  (`claude`, `opencode`, `opus`, `gpt-6`), or any prompt or reply. Words match as prefixes.
  `trove codex billing` finds Codex chats about billing.
- `"quoted phrases"`, and words with punctuation like `pull/501`, match their parts in order.
- URLs match without their query string, fragment or trailing slash, and if nothing mentions
  the exact page, a shorter form of it: `…/pull/501/files#diff-3` finds chats that mention
  `…/pull/501`. Shortening stops at an id, so `…/pull/999` doesn't match other pull requests.
- With no words, recent chats are listed, with those from the current folder first.
- Keys: type to search (with cursor editing via <kbd>←</kbd>/<kbd>→</kbd>, <kbd>Home</kbd>/<kbd>End</kbd>,
  <kbd>Ctrl-A</kbd>/<kbd>Ctrl-E</kbd>, <kbd>Alt-←</kbd>/<kbd>Alt-→</kbd>, <kbd>Delete</kbd>,
  <kbd>Ctrl-U</kbd>, and <kbd>Ctrl-W</kbd>), <kbd>↑</kbd>/<kbd>↓</kbd> (or <kbd>Ctrl-P</kbd>/<kbd>Ctrl-N</kbd>,
  <kbd>Ctrl-K</kbd>/<kbd>Ctrl-J</kbd>) to move, <kbd>Tab</kbd> to filter to the current folder,
  <kbd>Shift</kbd>/<kbd>Alt</kbd> + <kbd>↑</kbd>/<kbd>↓</kbd> to scroll the preview,
  <kbd>Ctrl-Y</kbd> to copy the resume command, <kbd>Enter</kbd> to resume, <kbd>Esc</kbd> to quit.
- When output is piped, matches are printed instead, one per line, tab-separated: age, agent,
  folder, title, resume command. `trove migration | head -1 | cut -f5` prints the command for
  the best match.
- `--json` prints matches as JSON instead, one chat per line, even in a terminal. Each has the chat's `id`, `agent`, `model`, `folder`, `title`, `started` and
  `updated` (in UTC), `messages` (how many), `archived`, `file`, `resume` (the command), and
  `matches`: up to three of the messages that match, each with its `role` and an excerpt.
- `--pick` opens the picker, then prints the chat you pick instead of resuming it: its resume
  command, or with `--json` the same JSON as `--json`, without `matches`. The picker draws on
  the terminal, so this works inside `$(...)`, for scripts and launchers that let you choose a
  chat: `cd "$(trove --pick --json | jq -r .folder)"` goes to a chat's folder.
- `--show ID...` prints the chats with those ids whole: a heading with the title, the chat's
  details, then every prompt and reply. With `--json`, each is one line of JSON, with its
  messages in `transcript`.
- `trove` exits with 1 when nothing matches, an id isn't found, or you quit `--pick` with Esc,
  and with 130 on Ctrl-C.

## For agents

Coding agents can use `trove` to find and read your earlier chats, including ones with other
agents. To tell them about it, add this to your `CLAUDE.md` or `AGENTS.md`:

```
To find earlier conversations, run `trove --json <words>`: one JSON object per chat, best match
first. To read chats, run `trove --show <id>...`.
```

To have one agent take over a chat you had with another, start it in the chat's folder and
give it the id: *"Continue the Codex chat 0192a3b4-…: read it with `trove --show`, then check
`git status` for where it left off."* The chat has every prompt and reply, but not the tool
calls, so the new agent should look at the files to see what was done.

An agent that reads a chat reads everything in it: secrets you pasted, and text from elsewhere,
like web pages, which can carry instructions of their own.

## Supported agents

Stores are recognised by their layout, so nothing needs configuring. Resuming changes to the
chat's folder, then runs the agent's own resume command.

| Agent | Chats | Resumed with |
|---|---|---|
| Claude Code | `projects/<folder>/<id>.jsonl` in `$CLAUDE_CONFIG_DIR`, `~/.claude`, `~/.config/claude`, or any other dot-directory in your home (such as a second account's `~/.claude-2`) | `claude --resume <id>` |
| Codex | `sessions/…/rollout-*.jsonl` and `archived_sessions/` in `$CODEX_HOME`, `~/.codex`, or any other dot-directory (such as `~/.codex-2`) | `codex resume <id>` |
| OpenCode* | the SQLite database `~/.local/share/opencode/opencode.db` (or under `$XDG_DATA_HOME` / `$OPENCODE_DB`), OpenCode 1.2 and later (v1 & v2) | `opencode --session <id>` |
| Copilot CLI* | `~/.copilot/session-state/<id>/events.jsonl` (and legacy flat `<id>.jsonl`, under `$COPILOT_HOME` or another dot-directory), titled by `workspace.yaml` | `copilot --resume=<id>` |
| Pi* | `~/.pi/agent/sessions/<folder>/<time>_<id>.jsonl` (or under `$PI_CODING_AGENT_DIR`, `$PI_CODING_AGENT_SESSION_DIR`, or another dot-directory) | `pi --session <file>` |
| Gemini CLI* | `~/.gemini/tmp/<project>/chats/session-*.jsonl` (or under `$GEMINI_CLI_HOME`), Gemini CLI 0.39 and later | `gemini --resume <id>` |
| Antigravity CLI | `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl`, titled and placed by `conversation_summaries.db` and `annotations/` | `agy --conversation <id>` |

\* Untested: written from each agent's source code and docs, and tested only against files and
databases made to match them, not against a real install. Reports and fixes are welcome.

Note: chats discovered in secondary config directories (like `~/.claude-2` or `~/.codex-2`) need the
matching environment variable (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `COPILOT_HOME`) exported in your
shell when resuming.

Stores and chat files shared through symlinks are read once. Subagent and review sessions aren't listed, nor
are `codex exec` runs, which are usually started by scripts and other agents and which Codex's
own resume list leaves out too.
Archived chats are shown dimmed; chats whose folder no longer exists show the folder in red.

Only prompts and replies are searchable. Tool calls and output, injected context (instructions
files, environment details, system reminders) and compacted history replays are left out.

## How it works

`trove` keeps a search index in your cache directory (`~/Library/Caches/trove/index.db` on
macOS, `~/.cache/trove/index.db` on Linux), readable only by you. It never writes to the
agents' files, and opens their databases read-only.

Each launch checks every chat file's size and modification time against the index. A file
that grew is read only from where the last run stopped, once the end of what was read is found
unchanged; files that were replaced or rewritten are read again, and deleted ones are dropped.
A database is looked at again only when it changed, and then only its changed chats are read.
Typically this takes a few milliseconds. The picker shows results immediately and refreshes
them when the update finishes.

The index is only a cache: delete it any time and it's rebuilt on the next run. The first build
takes a second or two, even for tens of gigabytes of chats.

## Uninstall

Delete the binary (`cargo uninstall trove-cli`), the index, `~/.config/trove/`, and the line
marked `# trove` in your shell config (or `~/.config/fish/functions/trove.fish`).

## Development

```
cargo test
```

The tests build fake home directories with each agent's stores in them. They cover parsing,
incremental indexing and search through the library, the binary's piped output, and the picker
in a pseudo-terminal, where fake `claude` and `codex` executables record where they were
started. The zsh and bash hooks are tested there too; fish is tested when it's installed.

### Adding an agent

Everything trove knows about an agent is in one implementation of the `Agent` trait
(`src/agents/mod.rs`): where its chats are, how to read them, and how to resume one. To support
another agent, add a module next to the others in `src/agents/`, implement the trait, and list
it in `AGENTS`. Discovery, the index, search and the picker pick it up from there.

`Agent` says where the chats are and how to resume one; its `format` says how to read them.
Most agents keep each chat in a file of JSON lines: implement `Lines`, with `session_id` and
`line` (plus optional `start_header` and `resolve_cwd` when session metadata comes from the file).
An agent that keeps all its chats in a database implements `Database` instead, with `versions` and
`read` (see `opencode.rs`). If titles, folders or hidden flags live in sidecar files or databases
outside the chat files, implement `summary_files` and `summaries` on `Agent` so updates are picked
up even when chat files haven't changed.

## License

MIT
