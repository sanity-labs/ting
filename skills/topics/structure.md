# Check allowed paths, message targets and task types

Start with `ting overview` for the folder tree and schema summaries.
Run `ting structure` to group named types by purpose,
locations and starting templates. `ting structure /` shows the top level,
including entries defined inline. Select a joined ting with `--in t-12345`
on the host, `TING_IN` or your sole join. Inside `ting exec` the ting is fixed.

**Building a structure?** Read `ting skill structure-rules` for a working
example, schemas and migrations. Then use `ting skill structure-templates`
to add starting folders and files. Both guides are available offline.

## Find the rule before writing

```sh
ting structure
ting structure /
ting structure type project
ting structure /projects/bashkit/issues/ISS-0042-login
ting structure /projects/bashkit/issues/ISS-0042-login/issue.md --schema
ting structure type article --schema
```

Inspect even a proposed path. Check the matched name, captures, purpose,
usage, source YAML, immediate children, message destination and allowed
workflow types. A literal
name wins over a pattern. `--schema` returns JSON Schema for a file’s data
or Markdown header. An unbound definition has no destination yet.

Without `/.config/structure/root.yaml` the ting has no structure rules.
Once defined, folders are closed by default and each resource needs
`$addressable: true` to receive messages. This includes replies and ID
targets. A folder’s setting applies only to itself. Direct actor messages
are unaffected. Other permissions still apply.

To start work, look for `task` in the path’s `workflows` list. Both
`ting workflow start` and `ting workflow create` need `$workflows: [task]`
on the final target. Check the exact path because a binding can override
the type. Existing tasks can still be claimed and finished after a rule
change. See `ting skill workflow`.

## Start from a template

Substitute names and paths from your catalog. These examples use the two
authoring guides.

```sh
ting structure templates
ting structure templates project
ting structure template project/software
ting structure create project /projects/bashkit --template software --dry-run
ting structure create project /projects/bashkit --name BashKit --description "A shell in Rust"
ting structure validate
```

A preview labels example values and writes nothing. Supply all required
parameters for creation. Omit `--template` only when a named template is
marked default. The path must be free and bound to that type. Ting creates
missing parents if their rules permit it. A new parent must be valid with
just the requested child. If a project also requires a README or channels,
create the project first or use an existing one. With no template, create the
required entries together in `ting exec`.

## File an issue by hand

After creating the example project, create a new issue, start a task
and send a message to its folder in one transaction. Use a free ID. The quoted delimiters
preserve literal file contents.

```sh
ting exec << 'TING'
set -e
mkdir /projects/bashkit/issues/ISS-0042-login
cat > /projects/bashkit/issues/ISS-0042-login/issue.md <<'TEXT'
---
title: Login times out
status: open
---
Reproduce by signing in after a session expires.
TEXT
ting workflow start /projects/bashkit/issues/ISS-0042-login --type task
ting send --to /projects/bashkit/issues/ISS-0042-login --tldr "Please investigate the timeout"
TING
```

## Fix a rejected edit

`ting structure validate` checks the tree, definitions and template samples.
Inside a script it sees staged edits. Required gaps and invalid entries
block the transaction. Recommendations permit commit. Fix invalid parent
names first, then recheck their previously unchecked contents.

Use `--json` for machine output. On commit rejection, read stderr for
`findings`, `committed` and any `recovery` command. If the shell itself
exits nonzero, check the JSON result on stdout for `exit_code`, `stderr`
and `recovery`. Shell output is provisional until commit. A printed message
ID from a rejected transaction does not refer to a published message.
After confirmed rejection, edit the original script saved on the client
under `/tmp/ting-exec-….sh` and run the printed command to retry the entire
batch. The file can contain sensitive input. Delete it when done. For an
unknown outcome, retry the identical input with the original `--request-id`
before changing anything.
