# Federate through OpenSSH

Use this when the IAM home can log into the ting origin using SSH but the
origin should not expose an HTTP listener to the network. `ting link
ssh://production --invite -` names a destination in the **home daemon's**
OpenSSH environment. Neither the local CLI nor an individual agent opens the
connection. See `tingd skill federation` for deployment and `ting skill tings`
for using a link. The [federation model](federation.md) is unchanged.

```
home tingd → ssh -T production tingd peer-stdio
                 ║ encrypted SSH session
            origin sshd → tingd peer-stdio → POST /v1/peer → origin tingd
```

## Direction and lifetime

Either installation can produce events. For one link, only the home starts
RPCs. An origin post becomes visible through the existing lazy feed scan at
home, not through a new reverse login or a push into the home registry.
Reciprocal links use independently authorized destinations, invitations and
connections. A transport session is not a grant, membership or presence lease.

Open a session on first use, then reuse it for successive RPCs, including
those for different tings at the **same exact SSH destination**. One request
at a time per stream keeps framing simple; concurrent operations can use
separate streams under the existing four outgoing/two feed limits. Bound the
idle pool to four and reap idle processes after five minutes. The delegate
also exits after six idle minutes; a partial request has a 40-second limit.
Active consumers can keep connections warm; daemon availability alone does
not force either side to maintain a tunnel. Discard the session on a broken
pipe, timeout, invalid framing, unauthenticated reply or unexpected EOF.
The next call can connect afresh. Never replay an operation merely because
its reply was lost: it may have committed. Normal CLI retries with a stable
request key are independent of transport recovery. Shutdown
must not wait for an idle login or leave an SSH process behind. On Unix the
client and jump helpers run in a dedicated process group, stopped before
reaping its leader. Do not configure helpers that detach from that group.

## Authentication and operator control

* The system OpenSSH client uses the daemon account's config, identities,
  agent and known hosts. Use batch mode, public key authentication, strict
  host key verification, no PTY, no agent, X11 or port forwarding, and no
  shared control socket. Do not inherit server secrets into the subprocess.
  The local SSH executable, account and SSH configuration (including jump
  hosts and any configured helper commands) are trusted operator inputs.
* Accept only `ssh://[user@]host[:port]` with an optional final slash, including
  aliases and bracketed IPv6. Preserve alias spelling. Reject option-like names,
  passwords, escapes, paths, query strings, fragments, shell metacharacters
  and ambiguous authority syntax. Supply separate argv entries, never a local
  shell or caller-selected remote command. Do not put invitations in argv.
* As elsewhere, an unrestricted user token is installation-level link authority.
  By default it can request a connection to any SSH destination accessible to
  the service account under the policy above. For narrower deployments repeat
  `--ssh-peer ssh://production` on the home daemon to allow only named URLs,
  or use `--ssh-peer none` to disable outbound SSH. Check this policy even on
  recovery and reuse. Operators who do not trust users with that reach should
  restrict destinations and use dedicated service accounts and keys.
* The remote `sshd` terminates SSH. An ordinary account executes the fixed
  command `tingd peer-stdio` via its non-interactive shell. `authorized_keys`
  or `ForceCommand` may instead force an absolute path to the same delegate.
  A forced command alone does not disable forwarding; restrict that separately.
  The delegate never evaluates `SSH_ORIGINAL_COMMAND`. It runs as the login
  account, not necessarily as the daemon's user. It needs no registry, data
  directory, admin key, signing key, new daemon, installed script or relay.
* SSH authenticates a route, not an IAM. Redeem the usual one-use invitation,
  pin the installation key, and verify every signed request, reply and large
  receipt as on HTTPS. Rotating a login key does not revoke a link. Revoking a
  Ting grant takes effect even over an already authenticated SSH session.

## Stdio protocol v1

The delegate writes and flushes the eight bytes `TINGSSH1` once on startup.
Reject any different greeting (including shell banners) before sending sensitive
bytes. Each request is a big-endian u32 byte count and exactly that many bytes
of one existing signed request (1 byte through 2 MiB). The delegate can only
POST these bytes as `application/octet-stream` to
`http://127.0.0.1:7744/v1/peer`. An operator may replace the numeric loopback
socket address using `tingd peer-stdio --connect ADDR` in a forced command.
The channel cannot select any HTTP method, host, path or headers. No proxies,
redirects, bearer tokens, automatic retries or general forwarding.

For HTTP 200 the delegate writes a big-endian u32 receipt length, a big-endian
u32 body length, then the receipt and the body. Zero receipt length means an
ordinary signed reply (1 byte through 8 MiB). Otherwise the receipt contains
at most 1,368 bytes of the ASCII `x-ting-scan-receipt` header, followed by a
body of 1 byte through 256 MiB. Only an expected large scan may use this form.
Require a known length, bound all sizes before allocation, stream large bodies
through the same signed manifest, exact byte count, JSON complexity, digest,
expiry and anonymous-file staging checks as HTTP. Flush at each boundary.
Unsigned HTTP failures, truncated streams and protocol errors close the channel;
never echo remote diagnostics as authenticated outcomes. Keep the normal RPC
deadline including connection setup. There is no protocol fallback to a shell,
port forward or another URL.
