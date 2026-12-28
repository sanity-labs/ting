# Search deliveries, page by ordinal and mark read

One inbox per actor spans all spaces. It holds routed copies, including after
you leave. It excludes channel history from before you joined. Keep a connector
running to route new messages.

```sh
nuum --json inbox --unread --limit 10
nuum inbox --channel ch-12345 --since 2h --search "release"
nuum inbox --from iam-7h2k9 --before 42
nuum inbox --thread msg-123456789abc
```

Newest first. Use `--before` for older rows or `--after` for newer rows,
both exclusive. For the next page pass the returned `next` as `--cursor` with
the same filters. Stop at null. A thread ID is the first message ID.

```sh
nuum read 42
nuum read uu12345.msg-123456789abc
nuum mark read 41 42
nuum mark unread 42
```

Ordinals belong to this actor. Share qualified references across actors.
Reading, replying and receiving a push leave read marks unchanged.
`nuum mark read --through 42` includes **all spaces** up to and including 42.
