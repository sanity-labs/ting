#!/bin/bash
# $SHELL for the agent: the shell an agent CLI starts for its tool calls. It runs
# the preflight, in a login shell so the startup files really execute, and only
# then starts bash with the original arguments. A failure exits 97 and the tool
# call never runs. It also logs every call, so the harness can tell when a CLI
# bypassed it. It is installed as `/opt/smoke/bin/bash` because some CLIs honour
# $SHELL only when it names bash.
echo "$$ $*" >> /trial/log/wrapper.log 2>/dev/null
/usr/bin/bash -lic 'exec bash --noprofile --norc /opt/smoke/preflight.sh' </dev/null 2>&1 >/dev/null \
  | grep -vE 'job control|terminal process group' >&2
if [[ ${PIPESTATUS[0]} -ne 0 ]]; then
  echo SMOKE_PREFLIGHT_FAILED >&2
  exit 97
fi
exec /usr/bin/bash "$@"
