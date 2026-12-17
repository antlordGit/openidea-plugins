Manage CLI agent sessions from the sidebar: configure a name, command and arguments for Claude Code, Codex, CodeBuddy or any command-line agent, launch it in a terminal tab in the main editor area with one click, and keep sessions separated per project.

## Features

- **Per-project session list**: sessions are kept when you switch projects and come back. Running sessions carry a running marker and their agent icon; double-click a title to rename it.
- **One-click launch**: press **+** and pick a configured agent to open a terminal tab in the project root. Claude Code, Codex and CodeBuddy are recognised out of the box, and reopening a stopped session resumes the original conversation with `--resume`.
- **Dragging a tab does not restart the agent**: move a session tab to another split or window and the agent keeps running; the rebuilt terminal page reconnects to the same session instead of starting a new process.
- **Unchanged terminal output**: rendered with xterm.js, with the agent's bytes forwarded verbatim, so truecolor (24-bit) and every control sequence stay exactly as the agent wrote them.
- **Quick command overlay**: save frequently used input as quick commands (enable or disable them, drag to reorder, drag the overlay wherever it suits you) and insert them with one click.
- **Paste images and files**: pasting a screenshot stores it in the plugin's private directory and types its path; pasting file paths inserts them directly.
- **Command history**: kept per session; click an entry to jump to where it appears in the terminal.
- **Global search shortcut**: `Ctrl+Shift+F` (also `⌘⇧F` on macOS) inside the terminal opens the IDE's Find in Files.
- **Automatic focus**: a new, reopened or re-selected terminal takes keyboard focus without an extra click.

## Configuration

The Configure dialog has two tabs that save together:

- **Agents**: name, command, arguments (split by shell rules, quotes and backslashes supported) and the tab icon (a relative SVG path in the package, or an uploaded PNG).
- **Quick commands**: name, content and an enable switch; disabled entries stay configured but are not shown in the terminal overlay.

## Permissions

Only the capabilities the plugin actually uses are declared:

| Capability | Required | Purpose |
| --- | --- | --- |
| `storage` | yes | Store agent configuration, per-project sessions and command history |
| `project.read` | yes | Read the project root so sessions are kept per project |
| `ide.commands` | optional | The global search shortcut runs the IDE's Find in Files action |
| `process:zsh` / `bash` / `sh` / `pwsh` / `powershell` | optional | The transparent terminal proxy is started through an approved shell; granting any shell you already have is enough |

Custom agent commands need no `process:<command>` of their own: the proxy runs through the shells above.

## Contact

- WeChat: `lxziczw` (feedback and feature requests are welcome)

## Requirements

- OpenIDEA 1.23 or newer.
- On macOS and Linux, Python 3 is recommended for the transparent terminal proxy. Without Python 3, or on Windows, the agent is started directly and a rebuilt tab restarts the session with its resume arguments.
