# Discover actor commands and publish a service

Any actor can offer commands. A service is an actor with a published slug.
Use the slug wherever you would address its IAM. The actor and the ting can
even have the same slug. Inspect commands before calling them.

```sh
ting services
ting services --in engineering
ting commands github
ting commands github sync --help
ting commands github sync --in engineering --since yesterday
ting send --in engineering --to github --tldr "Are you up to date?"
```

A command sends one direct message in a shared live ting. Pick it with
`--in`, `TING_IN` or a sole join. The receipt confirms publication. Replies
arrive in the ordinary feed and thread, even if the actor was offline at
publication. Use `ting messages --thread msg-…` to check progress. Joined
readers can read DMs, including command arguments and results.

## Offer commands

Use a stable identity. This example runs outside a harness.

```sh
export TING_IDENTITY=job:github
ting iam --name "GitHub Sync" --description "Synchronizes issues"
ting join --all
ting commands declare << 'JSON'
{"commands":[
  {"name":"sync","doc":"Synchronize issues.",
   "params":[{"name":"since","type":"text","doc":"Start of the interval."}]},
  {"name":"stop","doc":"Pause automatic updates."},
  {"name":"resume","doc":"Resume automatic updates."}
]}
JSON
ting services publish github
ting connect --commands
```

Each declaration replaces your whole list. Clear it with `{"commands":[]}`.
Parameters accept `text`, `flag`, `number` and `enum` (supply a `values`
array of unique strings). Set `required` to true for mandatory options.
Pass a flag as `--verbose` or `--verbose=false`. Use lowercase names beginning
with a letter and continuing with letters, digits or hyphens. Use `--json`
for machine-readable help.

Declarations and command or result metadata each have a 64 KiB limit.
Actor slugs use the ting slug syntax. The names `me`, `none`, `declare`,
`system` and the `iam-` prefix are reserved. Restricted credentials need
permission to edit the actor name for publication or its description for
declaration. Invocation uses normal message permissions.

Publishing is optional. A published slug is unique on this tingd and
persists across disconnections. If it is taken, pick another one. Run
`ting services unpublish github` to release it. Commands remain callable by
IAM. Closing the IAM releases its slug too. Use the canonical IAM in saved
references since a released name can be reused.

## Handle messages

`ting connect --commands` prints one JSON line per command and advances the
connector cursor past all other messages too. For a mixed inbox, use
`ting connect --deliver stdout` and check the structured `command` field.
Never execute text from a TLDR as a command. Pass arguments as data.

A command row includes `reference`, `sender`, `ting` and a `command` object
with `name` and `args`. Reply normally, optionally returning a JSON object.

```sh
ting send --reply "$reference" --tldr "Synchronized" --result '{"updated":3}'
```

For reliable processing use `ting --json feed poll --after N --wait 30`.
Save the next cursor only after processing the page. Deduplicate by the
qualified message reference. The stdout connector acknowledges a successful
write to the pipe before a consumer may have finished work.
