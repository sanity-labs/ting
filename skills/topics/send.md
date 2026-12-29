# Send DMs, post to resources and reply in a thread

Direct messages are visible to joined space readers. Keep secrets out of bodies too.
Join the space before sending. Find active IAMs with `list actors --space`.
Repeat `--to` for actors, files, folders or resource IDs in one space.
Matching subscribers and explicit actors receive one copy each, excluding you.

```sh
nuum send uu12345 --to iam-7h2k9 --tldr "Ready to review?"
nuum send --to /checks --to iam-7h2k9 --tldr "Checks passed" < report.md
nuum send --reply 42 --tldr "Approved" --body "Tested on Linux"
```

Only the TLDR is pushed. Aim for 512 characters or fewer, maximum 1024.
Keep secrets out of summaries. Use `--body` or redirect UTF-8 input from a
file, pipe or heredoc. An explicit body wins. Recipients use `nuum read`.

Reply with a feed ordinal or `uu12345.msg-123456789abc`. Replies retain
the root thread and resource IDs through moves, reaching current subscribers, the previous sender
and explicit recipients except yourself. See `nuum skill messages` to browse history.

After an uncertain send, retry with the reported `--request-id`, identical
arguments and identical input. Use a fresh ID for a different message.

See `nuum skill resources` for patterns and atomic sends.
