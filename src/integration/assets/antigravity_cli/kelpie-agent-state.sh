#!/bin/sh
# installed by kelpie
# managed by kelpie; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# KELPIE_INTEGRATION_ID=antigravity_cli
# KELPIE_INTEGRATION_VERSION=5

# Reports the Antigravity conversation so Kelpie can resume the pane, and a hash
# of the prompt so Kelpie can confirm supervisor prompts. Lifecycle state comes
# from Kelpie's screen detection.
#   invocation (PreInvocation): session report, then the prompt report; kelpie
#     reports only the first model call of each turn.
#   stop (Stop): ends the turn so an identical next prompt is reported again.

set -eu

# Antigravity CLI expects a JSON object on stdout and this hook never injects
# anything, so every exit path emits an empty object.
emit_and_exit() {
  printf '{}\n'
  exit 0
}

action="${1:-}"
case "$action" in
  session | invocation | stop) ;;
  *) emit_and_exit ;;
esac
[ "${KELPIE_ENV:-}" = "1" ] || emit_and_exit
[ -n "${KELPIE_PANE_ID:-}" ] || emit_and_exit

hook_input_file="$(mktemp "${TMPDIR:-/tmp}/kelpie-agy-hook.XXXXXX")" || emit_and_exit
trap 'rm -f "$hook_input_file"' EXIT HUP INT TERM
cat >"$hook_input_file" 2>/dev/null || true

# The prompt report: kelpie reads the hook JSON and reports only a hash of the
# prompt. Open the hook JSON, then unlink it before spawning so a hung child
# cannot leave prompt text behind. The watchdog bounds the child to 5 seconds.
report_prompt() {
  exec 3<"$hook_input_file"
  rm -f "$hook_input_file"
  "${KELPIE_BIN_PATH:-kelpie}" pane report-prompt-submitted "$KELPIE_PANE_ID" \
    --source kelpie:antigravity_cli --agent agy <&3 >/dev/null 2>&1 &
  report_pid=$!
  exec 3<&-
  ( sleep 5; kill -KILL "$report_pid" 2>/dev/null ) >/dev/null 2>&1 &
  watchdog_pid=$!
  wait "$report_pid" 2>/dev/null || true
  kill "$watchdog_pid" 2>/dev/null || true
  wait "$watchdog_pid" 2>/dev/null || true
}

if [ "$action" = "stop" ]; then
  report_prompt
  emit_and_exit
fi

if [ -n "${KELPIE_SOCKET_PATH:-}" ] && command -v python3 >/dev/null 2>&1; then
  KELPIE_HOOK_INPUT_FILE="$hook_input_file" python3 -I -c '
import json
import os
import socket
import time

try:
    with open(os.environ["KELPIE_HOOK_INPUT_FILE"], encoding="utf-8-sig") as handle:
        payload = json.load(handle)
except Exception:
    raise SystemExit(0)

if not isinstance(payload, dict):
    raise SystemExit(0)

def text(name):
    value = payload.get(name)
    return value if isinstance(value, str) and value else None

session_id = text("conversationId")
if session_id is None:
    raise SystemExit(0)

seq = time.time_ns()
params = {
    "pane_id": os.environ["KELPIE_PANE_ID"],
    "source": "kelpie:antigravity_cli",
    "agent": "agy",
    "seq": seq,
    "agent_session_id": session_id,
}

transcript_path = text("transcriptPath")
if transcript_path is not None:
    params["agent_session_path"] = transcript_path

request = json.dumps({
    "id": f"kelpie:antigravity_cli:{seq}",
    "method": "pane.report_agent_session",
    "params": params,
})
try:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(0.5)
        client.connect(os.environ["KELPIE_SOCKET_PATH"])
        client.sendall((request + "\n").encode())
        client.recv(4096)
except Exception:
    pass
' 2>/dev/null || true
fi

[ "$action" = "invocation" ] && report_prompt
emit_and_exit
