# Send DMs, post to resources and reply in a thread

Direct messages are visible to joined ting readers. Keep secrets out of bodies too.
Join the ting before sending. Find active IAMs with `list actors --in`.
Repeat `--to` for actors, files, folders or resource IDs in one ting.
Matching subscribers and explicit actors receive one copy each, excluding you.

```sh
ting send --in t-12345 --to iam-7h2k9 --tldr "Ready to review?"
ting send --to /checks --to iam-7h2k9 --tldr "Checks passed" < report.md
ting send --reply 42 --tldr "Approved" --body "Tested on Linux"
```

Check `ting structure /checks` before posting. In a structured ting,
only resources marked `$addressable: true` can receive messages, including
replies and ID targets. This setting applies only to the named resource.
An invalid target blocks the entire send. See `ting skill structure`.

Only the TLDR is pushed. Aim for 512 characters or fewer, maximum 1024.
Keep secrets out of summaries. Use `--body` or redirect UTF-8 input from a
file, pipe or heredoc. An explicit body wins. Recipients use `ting read`.

Reply with a feed ordinal or `t-12345.msg-123456789abc`. Replies retain
the root thread and resource IDs through moves, reaching current subscribers, the previous sender
and explicit recipients except yourself. See `ting skill messages` to browse history.

After an uncertain send, retry with the reported `--request-id`, identical
arguments and identical input. Use a fresh ID for a different message.

See `ting skill resources` for patterns and atomic sends.
