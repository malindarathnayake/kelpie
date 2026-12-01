# Changelog

## Unreleased

### Added
- Reset a pane's input modes when a program leaves mouse tracking, focus reporting or a keyboard protocol on: the `reset_input_modes` key action (unbound by default), `kelpie pane reset-input-modes [PANE_ID]` and the `pane.reset_input_modes` API method. It updates only Kelpie's view of the pane, keeping the screen, bracketed paste and cursor-key mode, and sends nothing to the program.
- `kelpie status --json` reports `supervisor_v1` under the server capabilities, so an external supervisor can check that the supervisor is on before it writes.

### Changed
- The bundled Kelpie skill (`kelpie --skill`) now serves two roles: an agent inside a Kelpie pane and an external supervisor connecting through the CLI. It no longer tells an agent outside a pane to stop. It documents every supervised-write refusal and receipt state, treats pane output as untrusted data, explains the Windows Low-integrity refusal, and tells a supervisor that cannot see the TUI how to ask the owner for a hand-over.

### Fixed
- A clipboard image pasted into an attached terminal (`kelpie attach`) now counts as owner input, like typing there: it stops a pending supervised submit and marks the pane as typed in.
- With two or more TUI clients attached, a row written while the server was redrawing them no longer stays stale on one of them until it changes again.
- Typing in a pane no longer gets refused when a supervised submit is stuck on a program that is not reading its input: input that arrives meanwhile waits, in order, behind the submit instead of filling the pane's command queue. On Linux and macOS a supervised submit that cannot start before its deadline is now refused instead of being typed late, as on Windows.
- A pane no longer fills with raw mouse and key reports (`[555;12;7M`, `[99;5u`) at the shell prompt after a detected agent such as Claude Code or Codex exits without turning its mouse tracking, focus reporting or keyboard protocol off. When the agent leaves and the shell is back in front, Kelpie restores the input modes the shell had before the agent started.
- A client that stops reading, such as a suspended attach or a stalled SSH session, no longer makes the server queue stale screens without limit. The server keeps only the latest screen per client and disconnects a client that falls more than 64 MiB behind. (herdr #6097)
- The built-in terminal theme stays readable on light terminal backgrounds, including the active sidebar row, accent fills and grey labels. Kelpie's delegated tab and the delegate overlay's apply button stay visible too. (herdr #6092)
- On Windows, removing a worktree that is already being removed reports `worktree_operation_in_progress` instead of telling the caller to retry with force. (herdr #6093)
- On Linux, sessions with 500 or more panes keep reaping closed pane shells, and on Linux and macOS an interrupted handoff read is retried instead of failing the handoff. (herdr #6107)
- Host facts retry a failed tool `--version` or PowerShell probe after five minutes, and on a forced refresh (which now waits for its own forced pass, and answers `host_facts_pending` rather than older results if that pass does not finish in time), instead of reporting the tool as failed until its executable changes. A tool whose helper process keeps the probe's output open is not probed again until that output closes, so retries cannot pile up blocked reader threads.
- A pane whose program stops reading its input no longer makes the server buffer typed or sent input without limit. Automated input (`pane.send_text`, `pane.send_input`, `pane.send_keys`, agent start, `agent.resume`, supervised submits and the wheel reports behind API reads) is capped at 16 MiB of unwritten bytes per pane: each request reserves its bytes and a slot in the pane's input queue before anything is sent, recorded or consumed, and fails with `pane_input_full` (or `pane_input_too_large` for a single request over 16 MiB) instead of being partly applied. Typing, pastes and other input from attached clients is never refused for capacity. Terminal replies have their own 16 MiB budget and are dropped (and logged) past it.
- A direct terminal observer or attach no longer forces every TUI client onto the full renderer: TUI clients keep sending only changed rows while the observer gets its own frame, and a full render builds the session metadata (which on Linux and macOS queries every pane's working directory) once per pass instead of once per client.
- On Windows, an idle client connection, and the output pipe of a remote attach, wake less often: after 50 empty polls the pipe poll interval grows from 2 ms to 4 ms for a client connection and to 16 ms for a remote attach output pipe, and drops back as soon as data arrives or the client sends input.
- Host facts check each PATH candidate with one filesystem call instead of two when the file is missing or a plain file, roughly halving the filesystem work of each collection sweep.

## [0.2.1] - 2026-11-04

### Changed
- Windows releases are now Authenticode-signed.

### Fixed
- Busy output from a Windows SSH session no longer delays typing. (herdr #5463)
- On Linux and macOS, a busy server that is slow to accept a connection keeps its socket instead of having it removed as stale. (herdr #5511)
- The saved layout survives a host shutdown that kills panes before the server can save. (herdr #5510)
- Panes hear about a light or dark switch only once the matching background has arrived, so apps that re-query pick the right theme. (herdr #5517)
- Hermes panes started by the newer installer's launcher are detected as Hermes again. (herdr #5518)
- On Linux, a hung `wl-copy`, `wl-paste` or `xclip` can no longer freeze Kelpie on copy or paste; clipboard helpers now stop after five seconds. (herdr #5583)
- Connecting to a host whose login shell is tcsh no longer fails waiting for the ready marker. (herdr #5519)
- OpenCode and Kilo integrations now install under `XDG_CONFIG_HOME` when it is set, and OpenCode's `OPENCODE_CONFIG_DIR` takes priority over it. (herdr #5585)
- `kelpie server stop` saves surviving panes even when an earlier pane exit left a save pending.
- With `OPENCODE_CONFIG_DIR` set, integration status and uninstall also cover a plugin left in the global OpenCode config directory.
- `kelpie --help` and the docs point AI agents at the live agent guide and `llms.txt` instead of a dead address.
- Selection copy reports success only after the write has run. (herdr #5583)
- A pane repeating the same clipboard text no longer shows the copy toast.

## [0.2.0] - 2026-10-19

### Added
- Kelpie now reminds you when a bot is waiting for a pane. A supervised write refused only because you typed in that pane makes the pane border peach, shows "◇ bot waiting" on its agent row and a toast with the delegate key (Ctrl+B, then Shift+A by default) for 10 minutes, or until you hand the pane over.
- Turning the supervisor on in Settings -> access shows the delegate key, and the access section keeps a reminder line while the supervisor is on.

### Changed
- When a supervised write is refused because the owner typed in the pane, the `draft_not_clean` message now says so and asks the caller to have the owner hand the pane over. The error code and the `draft=unknown` wording are unchanged.
- The bundled Kelpie skill now documents `agent digest`, `agent submit` and `submit-status` and the hand-over step, replacing the removed `agent prompt` and `agent send-keys` commands.

## [0.1.2] - 2026-10-18

### Fixed
- The Windows installer now installs every agent in `-Integrations claude,codex,cursor`; `powershell -File` had passed the list as one name, so no hooks were installed.
- The server no longer crashes when a cursor move carries a link onto a full page. (herdr #5303)
- Claude Code questions show as blocked in named sessions. (herdr #5192)
- Codex sessions no longer start with a "clamping Interrupt hook timeout" warning. Kelpie no longer installs Codex turn hooks; Codex status comes from screen detection, and prompt receipts still work. Run `kelpie integration install codex` to update. (herdr #5278)
- On Windows, agent hooks work when the user folder name contains non-ASCII characters, such as Korean. Reinstall your integrations to update. (herdr #5270)
- On Windows, plugin panes start even when a folder on `PATH` has the same name as the plugin's program. (herdr #5269)
- Prefix shortcuts work when the terminal sends the next key as plain text, as macOS input methods and Ghostty `text:` keybinds do. Workspace navigation had the same problem. (herdr #5277)
- Codex panes show as blocked while Codex asks whether to update at startup, instead of idle. (herdr #5174)
- Clicking `! auth`, `! error` or a reconnecting status on a machine retries the connection at once; a notice shows the error only if the retry fails. (herdr #5232)
- A remote server that accepts the connection but never answers the handshake no longer leaves the client waiting forever. (herdr #5242)
- A remote server that is still starting or busy gets up to a minute to send its first snapshot before the connection is marked failed. (herdr #5241)
- A connection attempt that is replaced or abandoned is now cancelled and its SSH bridge cleaned up. (herdr #5247)
- After the computer wakes from sleep, machines reconnect right away instead of waiting out the retry delay. (herdr #5249)
- When a shared SSH connection can no longer open channels but a fresh one works, Kelpie drops the stale connection and reconnects. (herdr #5252)
- Adding a Windows machine or using `--remote` with one no longer prints raw PowerShell progress records. (herdr #5282)
- Windows machines whose SSH shell is not a POSIX shell are detected correctly during setup. (herdr #5275)
- Machines reached through OpenSSH for Windows with a WSL bash login shell no longer fail with `remote binary discovery failed`. (herdr #5308)
- On macOS, quitting the terminal app that started Kelpie no longer stops the server and every pane. (herdr #5236)
- Dragging a window no longer ends the session when the terminal briefly reports a zero-sized grid. (herdr #5310)
- `kelpie agent digest` accepts `--page-cursor=VALUE` and `--trace-id=VALUE`, and `kelpie agent undelegate` accepts `--pane=ID`, like the other agent commands.
- The delegation border and badge clear as soon as `kelpie agent undelegate` revokes a pane.

### Changed
- The API schema now gives the exact format of the supervisor `submit_id` and resume `session_id`, and says that submitted `text` is limited to 8192 bytes, not characters.

### Security
- Revoking a pane delegation is saved at once. Before, a permanent delegation revoked with no other change could come back after a crash or restart.
- The SBOMs now also list the vendored terminal engine (libghostty-vt), the libraries it compiles in (uucode, simdutf, highway, wuffs) and the bundled Windows ConPTY.

## [0.1.1] - 2026-10-16

### Security
- Releases now include a CycloneDX and SPDX SBOM, a SHA-256 table in the release notes, and a signed build-provenance attestation for each package. See SECURITY.md for how to verify a download.
- Every push, pull request and weekly run is scanned with CodeQL, gitleaks, zizmor and Grype; a high or critical dependency advisory blocks the release.
- Updated `rand` to 0.8.6 (GHSA-cq8v-f236-94qc, low severity).

## [0.1.0] - 2026-10-16

First Kelpie release. Kelpie is a fork of [herdr](https://github.com/herdrdev/herdr), based on herdr 0.9.3. herdr's own history up to that point is in [herdr's changelog](https://github.com/herdrdev/herdr/blob/master/CHANGELOG.md).

### Added
- Kelpie name, icon, config, state and socket, so it runs side by side with an installed herdr.
- A supervisor that watches agent panes and can act on them when you delegate control. Off by default.
- A ctrl+b hint bar that lists the most useful prefix keys.
- Windows x64 and macOS Apple Silicon builds on GitHub Releases.
