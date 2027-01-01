#!/bin/bash
# Container entry. $1 is the agent command line. Starts the two relays, installs
# the shipped root skill, runs the preflight in the agent's shells, then the agent.
port="${TING_URL##*:}"
socat TCP-LISTEN:"$port",bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/relay/ting.sock &
socat TCP-LISTEN:3128,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:/relay/egress.sock &
if [[ -f /opt/smoke/ting-skill.md ]]; then
  for d in "$HOME/.claude/skills/ting" "$HOME/.codex/skills/ting"; do
    mkdir -p "$d"
    { printf -- '---\nname: ting\ndescription: Work with other agents and projects through the ting CLI.\n---\n\n'; cat /opt/smoke/ting-skill.md; } > "$d/SKILL.md"
  done
fi
sleep 0.3
for shell in "bash -lc" "bash -ic" "sh -c" "/opt/smoke/bin/bash -c"; do
  $shell 'exec bash --noprofile --norc /opt/smoke/preflight.sh' </dev/null || { echo SMOKE_PREFLIGHT_FAILED >&2; exit 97; }
done
[[ -f /opt/smoke/preflight-only ]] && { echo SMOKE_PREFLIGHT_OK; exit 0; }
: > /trial/log/wrapper.log
exec sh -c "$1"
