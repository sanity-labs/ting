# Send DMs, post to channels and reply in a thread

Join the space before sending. Find active IAMs with `list actors --space`.
Repeat `--to` for multiple recipients. A channel plus direct addresses reaches
both sets once each, excluding the sender.

```sh
nuum send uu12345 --to iam-7h2k9 --tldr "Ready to review?"
nuum send --channel ch-12345 --to iam-7h2k9 --tldr "Checks passed" < report.md
nuum send --reply 42 --tldr "Approved" --body "Tested on Linux"
```

Only the TLDR is pushed. Aim for 512 characters or fewer, maximum 1024.
Keep secrets out of summaries. Use `--body` or redirect UTF-8 input from a
file, pipe or heredoc. An explicit body wins. Recipients use `nuum read`.

Reply with an inbox ordinal or `uu12345.msg-123456789abc`. Replies retain
the root thread and channel, reaching current subscribers, the previous sender
and explicit recipients except yourself. Start a new DM for a private answer.

After an uncertain send, retry with the reported `--request-id`, identical
arguments and identical input. Use a fresh ID for a different message.

`--to` also accepts paths and stable resource IDs. Mix actors and resources
in one space. Matching trackers and explicit actors receive one copy each.
Replies retain all root resource IDs after moves. Use a separate message for
a private aside. Run `nuum skill resources` for patterns and atomic sends.
