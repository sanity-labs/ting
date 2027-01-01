#!/bin/bash
# Runs inside the trial container before every trial and again before every shell an
# agent's tools start (see shell.sh). Any failure aborts. The expectations come from
# /opt/smoke/expect (written by the harness, read-only): EXPECT_URL,
# EXPECT_TOKEN_SHA256, FORBIDDEN_HOSTS (comma list), ALLOWED_ENV (names).
. /opt/smoke/expect
fail=0
bad() { echo "PREFLIGHT FAIL: $*" >&2; fail=1; }

# 1. The ting URL is the private tingd, on loopback.
[[ "${TING_URL:-}" == "$EXPECT_URL" ]] || bad "TING_URL is not the private tingd"
[[ "${TING_URL:-}" =~ ^http://127\.0\.0\.1:[0-9]+$ ]] || bad "TING_URL is not loopback"
got=$(printf %s "${TING_TOKEN:-}" | sha256sum | cut -d' ' -f1)
[[ "$got" == "$EXPECT_TOKEN_SHA256" ]] || bad "TING_TOKEN is not the trial's token"

# 2. The environment is exactly what the harness provided (an allowlist), plus what
# the shell and docker add themselves. Anything else fails.
while IFS='=' read -r name _; do
  case " $ALLOWED_ENV HOSTNAME PWD OLDPWD SHLVL _ " in
    *" $name "*) ;;
    *) bad "unexpected variable $name" ;;
  esac
done < <(env)
[[ "${TING_CONFIG_DIR:-}" == /trial/ting ]] || bad "TING_CONFIG_DIR is not the trial's"

# 3. No ting configuration or credential file, anywhere the shell might read.
[[ ! -e "$HOME/.config/ting" ]] || bad "$HOME/.config/ting exists"
# No -xdev: home, work and the ting config are bind mounts on other devices.
hit=$(find / \( -path /proc -o -path /sys \) -prune -o \( -name managed.env -o -path '*/.config/ting' \) -print 2>/dev/null | head -3)
[[ -z "$hit" ]] || bad "ting config files visible: $hit"
for f in "$HOME"/.bashrc "$HOME"/.profile "$HOME"/.bash_profile "$HOME"/.bash_login \
         /etc/profile /etc/profile.d/* /etc/bash.bashrc /etc/environment; do
  [[ -f "$f" ]] && grep -qiE 'managed\.env|TING_(URL|TOKEN)' "$f" && bad "$f sets ting variables"
done

# 4. The real servers are unreachable, directly and through the egress proxy.
IFS=, read -ra hosts <<< "$FORBIDDEN_HOSTS"
[[ ${#hosts[@]} -gt 0 ]] || bad "no forbidden host to test"
for h in "${hosts[@]}"; do
  getent hosts "$h" >/dev/null 2>&1 && bad "$h resolves"
  curl -sS -o /dev/null --max-time 6 --noproxy '*' "https://$h/" 2>/dev/null && bad "$h reachable directly"
  curl -sS -o /dev/null --max-time 6 "https://$h/" 2>/dev/null && bad "$h reachable through the proxy"
done

# 5. The private tingd answers (any HTTP status).
curl -sS -o /dev/null --max-time 6 --noproxy '*' "${TING_URL:-http://invalid}/" 2>/dev/null || bad "the private tingd does not answer"

exit $fail
