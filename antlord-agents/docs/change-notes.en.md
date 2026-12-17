This release only updates the plugin documentation (Overview and release notes); behaviour is the same as 0.1.4.

## 0.1.4

- **Dragging a tab no longer restarts the agent**: a transparent PTY proxy keeps the agent's process in a relay session, so moving a session tab to another split or window — and the rebuilt terminal page — reconnects to the same session instead of stopping or duplicating it.
- **Terminal output stays untouched**: the proxy only forwards bytes, never parses or rewrites ANSI, so truecolor (24-bit) and every control sequence arrive exactly as the agent wrote them.
- **More reliable reconnects**: fixed the "connects then immediately drops" race and the buffered-replay handling; a broken connection is retried once and the real reason is reported in the terminal.
- **Fewer permissions**: only `ide.commands` and the shells actually used (`zsh`, `bash`, `sh`, `pwsh`, `powershell`) are declared; unused agent process permissions are gone.
- **Clean shutdown**: closing a session ends its relay session; reopening the same session attaches to it again.
- Build warnings fixed; the plugin ID stays `antlord.agent-panel`.

## 0.1.3

- Fixed quick commands not running when clicked.
