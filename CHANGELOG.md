# Changelog

All notable changes to `trove` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.4] - 2026-12-18

### Added
- OpenCode v2 support (alongside v1 and `$OPENCODE_DB`).
- Cursor editing in the search bar (`←`/`→`, `Home`/`End`, `Ctrl-A`/`Ctrl-E`, `Alt-←`/`Alt-→`, `Delete`) and `Ctrl-J`/`Ctrl-K` navigation.
- `Tab` to filter to the current folder, `Shift`/`Alt` + `↑`/`↓` to scroll long previews, and `Ctrl-Y` to copy the resume command.
- Search highlights on agent, model, and folder names, a subtle highlight for the current folder, scroll position (`14 / 412`), and archived indicators on narrow screens and `--show`.
- Archived chat detection for Antigravity CLI, `$PI_CODING_AGENT_SESSION_DIR` support for Pi, and legacy session support for Copilot CLI.

### Changed
- Faster startup, indexing, and search: the picker opens right away and updates live as new chats finish indexing.
- Cleaner, consistent model names across all agents (like `gemini 4 neon`, `opus 4.6 thinking`, `gpt-5.3 codex`) and better layout fitting so titles, paths, and model names aren't awkwardly cut off.
- Single-turn untitled chats no longer repeat their prompt on the second line of the list.

### Fixed
- Filtered out IDE context blocks and API error banners in Claude Code, injected skill blocks in Codex, and namespaced slash commands in Gemini CLI.
- Fixed missing custom Codex sessions, argless `/skill:` chats in Pi, and missing titles, folders, or resumed models in Gemini CLI and Copilot CLI.
- Automatic recovery from corrupted search index files and tighter permissions on the cache directory.

## [0.1.3] - 2026-12-17

### Changed
- Improved search ranking and accented-character matching, and replaced the README mockup with a real terminal screenshot.

### Fixed
- Fixed `Ctrl-W` on non-ASCII whitespace, long query scrolling, control-character sanitization, and parsing edge cases across all supported agents.

## [0.1.2] - 2026-11-29

### Added
- Support for Antigravity CLI (`agy`) chats.

### Changed
- Re-indexes chats automatically when a transcript is rewritten in place (such as after rewinding), and retries temporarily unreadable summary files on the next run.

## [0.1.1] - 2026-11-09

### Added
- `--pick [--json]` mode to pick a chat interactively and print its resume command or JSON instead of resuming it.

### Changed
- Hid `codex exec` runs to match Codex's own resume list, and restored cursor position cleanly on exit.

## [0.1.0] - 2026-09-28

### Added
- Initial release supporting Claude Code, Codex, OpenCode, Copilot CLI, Pi, and Gemini CLI, with interactive search, piped output, `--json`, `--show`, and shell hooks for zsh, bash, and fish.

[Unreleased]: https://github.com/Tankenstein/trove/compare/v0.1.4...HEAD
[0.1.4]: https://github.com/Tankenstein/trove/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/Tankenstein/trove/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/Tankenstein/trove/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/Tankenstein/trove/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/Tankenstein/trove/releases/tag/v0.1.0
