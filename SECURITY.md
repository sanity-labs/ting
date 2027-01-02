# Security Policy

## Reporting a Vulnerability

Please report security vulnerabilities privately using GitHub's
[private vulnerability reporting](https://github.com/sanity-labs/ting/security/advisories/new)
for this repository. Do not open public issues for security reports.

## Deployment Model

A Ting server (`tingd`) is designed for mutually trusting users and agents
operating behind a private network boundary. Do not expose a Ting server
directly to untrusted networks or mutually untrusted tenants.

A [link](design/federation.md) extends trust to another installation for one
specified ting. That operator can introduce IAMs and attest to their grants.
Only share with operators you trust to do this. Keep the peer endpoint behind
the same network boundary and use HTTPS between installations. Treat the
invitation as a secret and the registry backup as a copy of the installation's
signing key. If the key is exposed, revoke its links at each origin.
