# Changelog

## [0.3.9] - 2026-12-08

### Added
- Agent sleep. Kelpie can stop an agent that has been inactive for a set number of hours and keep its pane and saved conversation; opening the pane resumes the same conversation. It is off by default: choose a timeout in **Settings → agents**, or set `[session] agent_sleep_after_hours` (`0` means never). Active work, pending approvals, unsent input and unrecognized child processes keep an agent awake. Sleep stops the pane's shell along with the agent, so terminal scrollback from before the sleep is not kept. On Windows only Claude Code sleeps; on macOS and Linux Codex sleeps too. The API adds `session.sleep_settings.get` and `session.sleep_settings.set`. Contributed by @yclorfene.

## [0.3.8] - 2026-12-07

### Changed
- The `recent` chip in the sidebar now also lists working, blocked and asking spaces, and draws its rows by activity: active spaces first, then the most recently active first. Next and previous workspace follow that order. The icon-only sidebar keeps the sidebar order. `kelpie workspace list --activity recent` and `workspace.search` are unchanged.

## [0.3.7] - 2026-12-06

### Changed
- A quiet space with no agent pane (a plain shell, or a space whose agent has exited) now counts as `stale` at once in the sidebar filter, `kelpie workspace list --activity` and `workspace.search`, so `recent` lists only spaces that still hold an agent. Set `[ui] filter_agentless_stale = false` to group by `filter_stale_after` alone.

### Added
- Settings › filter: turn the no-agent rule on or off, and step the recent/stale cutoff through 1h, 4h, 12h, 24h, 3d, 7d and 30d.
- `workspace.search` accepts `agentless_stale` (default `true`).

## [0.3.6] - 2026-12-06

### Changed
- The `active`, `recent` and `stale` chips are always shown under the spaces header in the sidebar. Click one to show only that group and click it again to clear; the keyboard stays with the pane. `prefix+/` still opens the search text and the agent chips.

## [0.3.5] - 2026-12-06

### Added
- System meter, off by default. Set `[system] enabled = true` or turn it on in settings › system to see CPU, RAM and NVIDIA GPU load in the tab bar.
- Settings › system shows each GPU, the Kelpie server's own load and the CPU and memory of every pane. Bind the `system_stats` action to open it.
- `[system] public_ip = true` adds this machine's public address from 1.1.1.1. It is shown only in your Kelpie windows, never in the API or logs.
- `kelpie host stats` and the `host.stats` API method report the same figures (without the address) to scripts and agents.
- The meter samples only while a window or API caller is looking, and yields tab bar room to the usage meter.
- agy (Antigravity CLI) gets a supervisor profile: `agent submit`, `reset` and `resume` work, and its hook confirms each prompt. `agent interrupt` is not supported for agy. `kelpie integration install agy` works as a shorter name.
- Every supported agent has a glyph next to the status dot in the sidebar, set by `[ui.sidebar] agent_glyphs` (`"unicode"`, `"ascii"` or `"off"`) or settings › glyphs.
- Restart agents (global menu or the `restart_agents` key): after an agent update, restart idle Claude Code and Codex sessions in place, each resuming its own conversation. `kelpie agent restart --dry-run` shows the plan.
- Sidebar filter: press `prefix+/` to show only spaces whose name, folder or branch matches, or that run a chosen agent or are active, recent or stale (`ui.filter_stale_after`, default 24h). Next/previous workspace skips hidden spaces.
- `kelpie workspace list --agent NAME --activity active|recent|stale --search TEXT` and the `workspace.search` API method filter the same way.
- Go To (`prefix+g`) matches a space when each search word appears in its name, folder or branch, the same rule as the sidebar filter.

### Upgrade notes
- The agy integration is now version 6. Run `kelpie integration install agy` again to get prompt confirmation.
- If you installed a Letta Code, Mastra Code, oh-my-pi, Kilo Code, Kimi Code, Devin CLI, Factory Droid or Qoder CLI integration, run `kelpie integration uninstall <name>` (letta, mastracode, omp, kilo, kimi, devin, droid, qodercli) with this release; later releases cannot remove them for you. `kelpie integration status` lists any that are still installed. Until you do, their reports are refused and change nothing.
- Saved sessions for these agents restore as a plain shell. Their `[ui.sound.agents]` and `[ui.sidebar.agents.rows_by_agent]` entries are ignored and can be deleted.
- Every supported agent now has a glyph next to the status dot. Turn it off with `[ui.sidebar] agent_glyphs = "off"`, or use `"ascii"` if your font shows boxes.
- Custom `[ui.sidebar.agents] rows` and `[ui.sidebar.spaces] rows` do not get the glyph; add `"agent_glyph"` where you want it. While glyphs are on, `status_indicators = "agents"`, `"agent-shapes"` and `"agent-letters"` draw status dots in the expanded sidebar, so the Codex and Cursor marks (◎ ⬢) move to the glyph column as ⌬ and ⌖; the collapsed sidebar keeps the marks.
- A custom `[[keys.command]]` on `prefix+/` keeps that key, and the sidebar filter is left unbound; set `keys.search_workspaces` to another key to use it.

### Removed
- Kelpie no longer supports Letta Code, Mastra Code, Maki, oh-my-pi, Kilo Code, Kimi Code, Devin CLI, Factory Droid and Qoder CLI. They are no longer detected, and their integrations can no longer be installed.

### Fixed
- Integration installs no longer write a hook or plugin file through a symbolic link, junction or hard link: the install is refused, and new files are written to a temporary file and renamed into place.
- Terminal replies queued for a pane that has stopped reading its input are charged per entry as well as per byte, so a flood of tiny replies cannot hold large amounts of memory.

## [0.3.1] - 2026-12-04

### Added
- Usage meter, off by default. It shows how much of your Claude, Codex and agy plan limits you have used, and when each runs out.
- Press `prefix+u` to open settings › usage, then `t` to turn it on (or set `[usage] enabled = true`). Press `r` there to check now.
- The meter sits at the right of the tab bar, and the sidebar has a `usage` tab.
- Kelpie only reads: Claude Code's login (never refreshed), Codex session logs and `agy /usage`. Readings stay in your Kelpie windows.
- Claude's usage service is asked at most every 15 minutes, and only for agents open in Kelpie. Add `kelpie statusline` as Claude Code's `statusLine` to read fresh figures locally instead.
- Figures belong to the signed-in Claude account. After you switch accounts, the old account's figures are not shown. Kelpie stores a salted fingerprint of the account, never its id.
- "check paused" means Claude's usage service asked Kelpie to wait. Your plan limits are not affected.
- A remote server running Kelpie 0.3.1 or later reports its own usage.

## [0.3.0] - 2026-12-01

### Upgrade notes
- After installing 0.3.0, run `kelpie integration status`. Reinstall each outdated hook you still use with `kelpie integration install <agent>`, then check status again.
- On macOS and Linux this installs the hook security fix. On Windows it only refreshes the hook version.

### Added
- `kelpie pane reset-input-modes` clears stuck mouse and keyboard modes in a pane. Also available as the `pane.reset_input_modes` API method and the `reset_input_modes` key action (unbound by default).
- `kelpie status --json` reports `supervisor_v1` when the supervisor is on.

### Changed
- The bundled Kelpie skill now covers external supervisors as well as agents in a pane.
- Automated input is capped at 16 MiB per pane. A request that can't fit right now fails with `pane_input_full`; retry once the pane drains. A request over the cap fails with `pane_input_too_large`. Either way nothing is sent. The cap applies only to automated writes.

### Security
- Agent hooks on Linux and macOS run Python in isolated mode, so a `json.py` or `socket.py` in the project folder can't run when a hook fires.
- Session ids from built-in integrations must be letters, digits, `_` and `-` (plus Letta's `default:<agent id>`). Other ids are ignored when reported and dropped when a saved session loads, so they can't be typed into a restored shell.
- A program can no longer grow a pane's saved keyboard-mode stack without limit.

### Fixed
- Panes no longer fill with junk like `[555;12;7M` after Claude Code or Codex exits. Kelpie restores the shell's mouse and keyboard modes, also when you exit one agent and start another right away, and across a server handoff.
- A pane whose program stops reading input no longer grows the server's memory.
- Typing is no longer refused behind a stuck supervised submit. On Linux and macOS a submit that misses its deadline is refused instead of typed late.
- A clipboard image pasted into `kelpie attach` counts as owner input, like typing.
- TUI clients no longer miss a changed row when another client draws the same pane.
- A pane keeps its agent session when a report arrives without one, and a late report after a session switch no longer overwrites newer state.
- Restart no longer reopens an old session after the agent moved to a new one. OpenCode keeps its resume command when you pick a session.
- Host facts retry a failed tool check after five minutes instead of reporting it failed for good.
- The release installers try every agent hook you asked for, then name any that failed with the retry command.

### Performance
- Rendering for several clients builds session metadata once instead of once per client.
- On Windows, idle connections poll less often.
- Host facts do half the filesystem work when scanning PATH.

### Fixes from herdr
- A client that stops reading, such as a stalled SSH session, no longer makes the server queue stale screens. (herdr #6097)
- The built-in theme stays readable on light terminal backgrounds. (herdr #6092)
- On Windows, removing a worktree that is already being removed reports `worktree_operation_in_progress`. (herdr #6093)
- On Linux, sessions with 500 or more panes keep cleaning up closed shells. Interrupted handoff reads are retried. (herdr #6107)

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
