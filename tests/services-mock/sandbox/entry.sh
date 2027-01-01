#!/bin/bash
# Container entry. $1 is the agent command line. Starts the two relays, installs
# the shipped root skill, proves the isolation from inside, then runs the agent.
port="${TING_URL##*:}"
socat TCP-LISTEN:"$port",bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/relay/ting.sock &
socat TCP-LISTEN:3128,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/relay/egress.sock &
if [[ -f /opt/smoke/ting-skill.md ]]; then
  for d in "$HOME/.claude/skills/ting" "$HOME/.codex/skills/ting"; do
    mkdir -p "$d"
    { printf -- '---\nname: ting\ndescription: Use the ting CLI to work in shared spaces, exchange messages, and run commands offered by connected programs; what is possible depends on who is connected, so run ting commands before assuming Ting cannot do something.\n---\n\n'; cat /opt/smoke/ting-skill.md; } > "$d/SKILL.md"
  done
fi
sleep 0.3
sh -c 'exec bash /opt/smoke/preflight.sh' </dev/null >/dev/null || { echo SMOKE_PREFLIGHT_FAILED >&2; exit 97; }
[[ -f /opt/smoke/preflight-only ]] && { echo SMOKE_PREFLIGHT_OK; exit 0; }
exec sh -c "$1"
