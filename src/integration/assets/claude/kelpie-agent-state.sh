#!/bin/sh
# installed by kelpie
# managed by kelpie; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# KELPIE_INTEGRATION_ID=claude
# KELPIE_INTEGRATION_VERSION=14

set -eu

action="${1:-}"
hook_input_file="$(mktemp "${TMPDIR:-/tmp}/kelpie-claude-hook.XXXXXX")" || exit 0
trap 'rm -f "$hook_input_file"' EXIT HUP INT TERM
cat >"$hook_input_file" 2>/dev/null || true

case "$action" in
  session) ;;
  prompt)
    # UserPromptSubmit: kelpie reads the hook JSON and reports only a hash of the prompt.
    [ "${KELPIE_ENV:-}" = "1" ] || exit 0
    [ -n "${KELPIE_PANE_ID:-}" ] || exit 0
    [ -z "${CURSOR_VERSION+x}" ] || exit 0
    # Open the hook JSON, then remove the file at once: a hung kelpie child can never
    # leave the prompt text behind on disk. kelpie bounds its own server exchange to
    # 2 s; a child still running after 5 s is killed.
    exec 3<"$hook_input_file"
    rm -f "$hook_input_file"
    "${KELPIE_BIN_PATH:-kelpie}" pane report-prompt-submitted "$KELPIE_PANE_ID" \
      --source kelpie:claude --agent claude <&3 >/dev/null 2>&1 &
    report_pid=$!
    exec 3<&-
    ( sleep 5; kill "$report_pid" 2>/dev/null ) >/dev/null 2>&1 &
    watchdog_pid=$!
    wait "$report_pid" 2>/dev/null || true
    kill "$watchdog_pid" 2>/dev/null || true
    exit 0
    ;;
  *) exit 0 ;;
esac

[ "${KELPIE_ENV:-}" = "1" ] || exit 0
[ -n "${KELPIE_SOCKET_PATH:-}" ] || exit 0
[ -n "${KELPIE_PANE_ID:-}" ] || exit 0
command -v python3 >/dev/null 2>&1 || exit 0

KELPIE_ACTION="$action" KELPIE_HOOK_INPUT_FILE="$hook_input_file" python3 -I - <<'PY'
import json
import os
import random
import socket
import time

source = "kelpie:claude"
action = os.environ.get("KELPIE_ACTION", "")
pane_id = os.environ.get("KELPIE_PANE_ID")
socket_path = os.environ.get("KELPIE_SOCKET_PATH")
hook_input_file = os.environ.get("KELPIE_HOOK_INPUT_FILE")

if not pane_id or not socket_path:
    raise SystemExit(0)

hook_input = {}
if hook_input_file:
    try:
        with open(hook_input_file, encoding="utf-8") as handle:
            content = handle.read()
        if content.strip():
            hook_input = json.loads(content)
    except Exception:
        hook_input = {}

if "CURSOR_VERSION" in os.environ or "cursor_version" in hook_input:
    raise SystemExit(0)
hook_event_name = str(hook_input.get("hook_event_name") or "")
if hook_event_name != "SessionStart":
    raise SystemExit(0)
is_subagent = bool(hook_input.get("agent_id"))
if is_subagent:
    raise SystemExit(0)
request_id = f"{source}:{int(time.time() * 1000)}:{random.randrange(1_000_000):06d}"
report_seq = time.time_ns()
session_id = hook_input.get("session_id")
agent_session_id = session_id if isinstance(session_id, str) and session_id else None
transcript_path = hook_input.get("transcript_path")
agent_session_path = transcript_path if isinstance(transcript_path, str) and transcript_path else None
session_start_source = hook_input.get("source") if hook_event_name == "SessionStart" else None
if not isinstance(session_start_source, str) or not session_start_source:
    session_start_source = None
if agent_session_id:
    params = {
        "pane_id": pane_id,
        "source": source,
        "agent": "claude",
        "seq": report_seq,
        "agent_session_id": agent_session_id,
    }
    if agent_session_path:
        params["agent_session_path"] = agent_session_path
    if session_start_source:
        params["session_start_source"] = session_start_source
    request = {
        "id": request_id,
        "method": "pane.report_agent_session",
        "params": params,
    }
else:
    raise SystemExit(0)

try:
    client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    client.settimeout(0.5)
    client.connect(socket_path)
    client.sendall((json.dumps(request) + "\n").encode())
    try:
        client.recv(4096)
    except Exception:
        pass
    client.close()
except Exception:
    pass
PY
