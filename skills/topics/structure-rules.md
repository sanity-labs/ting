# Define reusable folders, file schemas and migrations

Anyone who can write the ting can edit its structure. Inspect `ting structure /`
and `ting exec 'ls -la /'` first. Only `/.config/structure/root.yaml` activates
the rules. Adoption checks every existing resource. In an existing ting, read
its definitions and merge changes with them.

## Build a project library

Run this whole block from the host in an **empty joined ting**. Select the
ting with `TING_IN` or add `--in t-12345` after `exec`. Both levels of quoted
heredocs matter. They keep the shells from expanding `$use` and other keys.

```sh
ting exec << 'TING'
set -e
mkdir -p /.config/structure/schemas
cd /.config/structure
cat > patterns.yaml <<'YAML'
slug: '[a-z0-9]+(-[a-z0-9]+)*'
issue-id: 'ISS-\d{4,}'
YAML
cat > root.yaml <<'YAML'
projects/:
  "{slug}/": {$use: project}
knowledge/: {$use: knowledge}
YAML
cat > project.yaml <<'YAML'
$purpose: A project workspace.
README.md: {$presence: required, $format: markdown}
design/:
  $presence: required
  "{slug}.md": {$format: markdown}
knowledge/: {$use: knowledge}
issues/:
  $presence: recommended
  "{issue-id}-{slug}/": {$use: issue}
channels/:
  "{slug}.ch": {$format: markdown, $addressable: true}
YAML
cat > issue.yaml <<'YAML'
$purpose: One problem or proposed improvement.
$usage: Discuss progress on the folder and link to issue.md.
$addressable: true
$workflows: [task]
issue.md:
  $presence: required
  $format: markdown
  $frontmatter: schemas/entry.yaml
YAML
cat > knowledge.yaml <<'YAML'
$purpose: Articles grouped by topic.
index.md: {$format: markdown}
"{slug}.md": {$use: article}
"{slug}/": {$use: knowledge}
YAML
cat > article.yaml <<'YAML'
$kind: file
$purpose: Explain one topic.
$format: markdown
$frontmatter: schemas/entry.yaml
YAML
cat > schemas/entry.yaml <<'YAML'
type: object
required: [title, status]
properties:
  title: {type: string, minLength: 1}
  status: {enum: [open, closed]}
YAML
ting structure validate
TING
```

## Adapt the rules

- Each top-level `NAME.yaml` defines a folder type by default. Use
  `$kind: file` for a file type. Bind it in a parent with `$use: NAME`.
  Put content rules in the type and presence on the binding. Copy the type
  with its patterns, schemas and referenced types. Unbound types add no paths.
- A trailing `/` declares a folder. Other keys declare files. `{}` gives
  a file unrestricted bytes or a folder no children. `$additional: true`
  permits extra entries and their subtrees. Declared children still obey
  their rules. The whole root `/.config/` tree is outside project rules.
  Each subsystem validates its own definitions. `/.actors/` and shell `/tmp` are virtual.
- Quote keys containing `{capture}`. Each regex in `patterns.yaml` matches
  part of one name. The assembled pattern must match the whole segment.
  `ISS-0042-login/` fits the issue rule. Literal names like `index.md` win.
  Two matching patterns make the name ambiguous.
- `$presence` is `allowed` by default. `recommended` reports an absence.
  `required` needs at least one match in each existing parent. All matches
  must be valid. References can recurse through several types if some
  binding in each cycle can be omitted.
- `$purpose` explains what belongs here. `$usage` tells the next agent how
  to work with it. Only `$addressable: true` permits a resource target.
  The example allows sending to an issue folder or channel. Its `issue.md`
  cannot receive messages.
- `$workflows: [task]` allows starting tasks on the issue folder itself.
  Files and folders default to no workflows, including undeclared entries
  under `$additional`. Message and workflow rules are independent. A
  `$use` binding takes the type’s list unless it supplies its own. Use
  `archive/: {$use: issue, $workflows: []}` to disable starts there.
  List each supported type once. Currently only `task` is supported.
- `$format: markdown` accepts text. `$frontmatter` requires a YAML header
  delimited by lines containing `---`. Use `$format: json` or `$format: yaml`
  with `$schema` for whole files. Paths are relative to `/.config/structure/`.
  Store JSON Schema as JSON or YAML. Keep `$ref` dependencies local and
  relative to their schema.

## Change a rule and its data together

This follow-up adds a required JSON file and an optional YAML file to the
example. Check for existing names first. In a live migration, update affected
templates in this same transaction. A failed check publishes nothing.

```sh
ting exec << 'TING'
set -e
cat >> /.config/structure/root.yaml <<'YAML'
status.json: {$format: json, $schema: schemas/entry.yaml, $presence: required}
status.yaml: {$format: yaml, $schema: schemas/entry.yaml}
YAML
echo '{"title":"Release","status":"open"}' > /status.json
ting structure validate
TING
```

Use `ting structure /status.json --schema` to inspect the result.
Definitions allow 8,192 entries and 32 MiB of text. Each JSON, YAML or
frontmatter-bearing file must fit 32 MiB. See `ting skill structure-templates`
for scaffolding and `ting skill structure` for diagnostics and retries.

A rejected definition names the entry and keyword, for example
`README.md: $use cannot be combined with $format`. Common causes:
`$presence` or `$use` at the top of a type instead of on an entry inside a
folder; content keys beside `$use`; `$format`, `$schema` or `$frontmatter` on a
folder (a key ending in `/`); child entries or `$additional` on a file;
and a `$kind` that contradicts the key's trailing `/`.
