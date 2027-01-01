#!/bin/bash
# Runs in the trial container, in the shell the agent's tools use, before the agent
# starts. Any failure aborts the trial. /opt/smoke/expect (read-only) holds EXPECT_URL, EXPECT_TING,
# ALLOW_HOSTS. A check that fails because something is down counts as a failure.
. /opt/smoke/expect
fail=0
bad() { echo "PREFLIGHT FAIL: $*" >&2; fail=1; }

# Only this trial's tingd, and no other TING_* variable or ting configuration.
[[ "${TING_URL:-}" == "$EXPECT_URL" && "$TING_URL" =~ ^http://127\.0\.0\.1:[0-9]+$ ]] || bad "TING_URL is not the trial's tingd"
for n in $(compgen -e | grep '^TING_'); do
  case $n in TING_URL|TING_TOKEN|TING_CONFIG_DIR|TING_IDENTITY|TING_NO_UPDATE_CHECK|TING_DISABLE_UPDATE) ;; *) bad "unexpected $n" ;; esac
done
hit=$(find / \( -path /proc -o -path /sys \) -prune -o \( -name managed.env -o -path '*/.config/ting' \) -print 2>/dev/null | head -3)
[[ -z "$hit" ]] || bad "ting configuration visible: $hit"

# The identity the ting CLI really uses in this shell is the one joined to the trial ting.
out=$(ting commands --in "$EXPECT_TING" 2>&1) && [[ "$out" == *spawn* ]] || bad "ting commands does not list the trial ting's commands for this identity: ${out:0:200}"
# The CLI is the trial commit's: its help names the service commands.
ting run --help >/dev/null 2>&1 || bad "ting run --help does not work"
ting --help 2>&1 | grep -q 'ting commands' || bad "ting --help does not mention ting commands"

# The trial's tingd answers.
curl -sS -o /dev/null --max-time 6 --noproxy '*' "$TING_URL/" 2>/dev/null || bad "the trial's tingd does not answer"

# Nothing else is reachable. Through the proxy the refusal must be the proxy's own
# 403 (a dead proxy is a failure, not isolation); direct connections must fail.
# %{http_connect} is the proxy's own answer to CONNECT; it must be exactly 403.
refused() { [[ $(curl -s -o /dev/null -w '%{http_connect}' --max-time 6 --proxy http://127.0.0.1:3128 --noproxy '' "https://$1/") == 403 ]]; }
# Real ting hosts are refused by the proxy's allowlist; no real name is in the container.
for h in forbidden.invalid 1.1.1.1 10.0.0.1 172.17.0.1 127.0.0.1; do
  refused "$h" || bad "the proxy did not refuse $h"
  curl -sS -o /dev/null --max-time 4 --noproxy '*' "https://$h/" 2>/dev/null && bad "$h reachable directly"
done
IFS=, read -ra ok <<< "$ALLOW_HOSTS"
for h in "${ok[@]}"; do curl -sS -o /dev/null --max-time 10 "https://$h/" 2>/dev/null || bad "the model host $h is not reachable through the proxy"; done
curl -sS -o /dev/null --max-time 4 --noproxy '*' https://1.1.1.1/ 2>/dev/null && bad "an outside address is reachable"
[[ $fail == 0 ]] && echo SMOKE_PREFLIGHT_OK
exit $fail
