# Ting structure

**Design · 30 December 2026** · [Resources](resources.md) · [Execution](execution.md) · [Routing](routing.md)

A ting can describe how to use its [resource tree](resources.md). An agent arriving in a project should be able to find out where to file an issue, what to put in it and where to discuss it, even before the first issue exists. The same description guides agents and lets Ting reject changes that would break the structure.

## Named types for folders and files

A named type describes a folder or a file. A folder declares its immediate children and chooses where to use each type. The same knowledge base can live at `/knowledge`, at `/projects/bashkit/knowledge` or under a completely different name.

Keep the files in the ting itself. Only `root.yaml` starts the structure. Copying a type into the library never adds a location to the tree. A parent must bind it with `$use`.

```text
/.config/structure/
  root.yaml
  project.yaml
  design.yaml
  issues.yaml
  issue.yaml
  knowledge.yaml
  article.yaml
  channels.yaml
  patterns.yaml
  schemas/
    issue.yaml
    article.yaml
  templates/
    project/
      basic/
      software/
      research/
    article/
      tutorial/
```

Keys ending in `/` describe folders. Other resource keys describe files. Use `$` for Ting keywords so that a file called `purpose` is unambiguous. A type defaults to a folder. For a file, declare `$kind: file`. `$purpose` explains what belongs here. `$usage` tells an agent how to work with it.

### Bind a pattern by name or by matching a path segment

In `root.yaml`, every project gets the same structure. The shared knowledge base and general discussion area have fixed names.

```yaml
projects/:
  $purpose: All ongoing and completed projects.
  "{slug}/":
    $use: project

knowledge/:
  $use: knowledge

general/:
  $use: channels
```

In `project.yaml`, the project chooses which folders must exist. Each referenced file defines what goes inside.

```yaml
$purpose: A self-contained project workspace.

README.md:
  $presence: required
  $purpose: Project objectives and current status.
  $format: markdown

design/:
  $use: design
  $presence: required

knowledge/:
  $use: knowledge

issues/:
  $use: issues
  $presence: recommended

channels/:
  $use: channels
```

For example, `design.yaml` can be as small as this.

```yaml
$purpose: Design proposals and decisions.
"{slug}.md":
  $format: markdown
  $addressable: true
```

### Separate a collection from its members

`issues.yaml` defines the tracker and names its children.

```yaml
$purpose: Track problems and proposed improvements.
"{issue-id}-{slug}/":
  $use: issue
```

`issue.yaml` describes one issue. A different tracker could reuse it with a different naming convention.

```yaml
$purpose: An individual issue.
$usage: Discuss progress by addressing this folder.
$addressable: true
$workflows: [task]

issue.md:
  $presence: required
  $format: markdown
  $frontmatter: schemas/issue.yaml

resolution.md:
  $purpose: Document the eventual resolution.
  $format: markdown
```

`patterns.yaml` holds the named regular expressions used in resource names.

```yaml
issue-id: 'ISS-\d{4,}'
slug: '[a-z0-9]+(-[a-z0-9]+)*'
```

Match the whole name within one path segment. For `ISS-0042-broken-login/`, the captures are `issue-id = ISS-0042` and `slug = broken-login`. A literal name takes precedence over a pattern. Reject ambiguous matches between patterns instead of depending on YAML order.

### Recurse through ordinary references

In `knowledge.yaml`, each subtopic is another knowledge base. The literal `index.md` has its own role even though its name also matches `{slug}.md`.

```yaml
$purpose: A collection of related knowledge.

index.md:
  $presence: recommended
  $purpose: Introduce this topic.
  $format: markdown

"{slug}.md":
  $use: article

"{slug}/":
  $use: knowledge
```

`article.yaml` gives the file its own purpose, content rules and templates.

```yaml
$kind: file
$purpose: A standalone knowledge article.
$usage: Explain one topic and link related articles.
$format: markdown
$frontmatter: schemas/article.yaml
$addressable: true
```

Indirect recursion works the same way. A knowledge base can contain collections, collections can contain topics, and topics can contain knowledge bases. Follow each reference as the path descends one folder. Reject cycles that would require an infinite tree.

### Say where discussion belongs

`channels.yaml` makes each channel a destination for messages.

```yaml
$purpose: Topical discussions.
"{slug}.ch":
  $purpose: A discussion channel.
  $usage: Describe the channel in the file. Send messages to it.
  $addressable: true
  $format: markdown
```

Once a ting has a structure, only resources explicitly marked `$addressable: true` can receive messages. Omission means false. A folder’s setting applies only to that folder. In the issue example, send to the issue folder and link to `issue.md` in the body. The rule applies to paths, resource IDs and targets inherited by [replies](routing.md#write-path). Existing permissions still apply. Direct messages between actors have no resource target.

### Say where work can start

`$workflows` lists the workflow types that may start on this file or folder. The issue above accepts `ting workflow start /projects/bashkit/issues/ISS-0042-login --type task`. Its `issue.md` accepts no workflows. The only supported type today is `task`. Reject unknown and duplicate names.

In a structured ting the list defaults to empty. A binding inherits its `$use` type’s list or replaces it in full, including with `$workflows: []`. Children and undeclared entries under `$additional` inherit nothing from their parent. Message addressability is independent.

Both `workflow start` and `workflow create` check the resource’s final path at commit, even for a task recorded as already completed. A denied start rolls back the transaction. Later moves and rule changes leave existing workflows intact. See [workflows](workflows.md).

## What a valid tree means

A ting without a structure keeps its current behavior. **Once defined, the structure is closed by default.** Every project child needs a matching declaration. An explicit `$additional: true` can open a folder to arbitrary extra entries and their subtrees. The virtual `/.actors/` tree sits outside the user-defined rules.

**Configuration boundary.** Exclude the root `/.config` directory and all its descendants from project rules during adoption, full validation and incremental checks. Each subsystem validates its own definitions. For example, Ting still validates the structure and its templates, and [automations](automations.md#keep-behavior-with-the-project) validate their subscriptions. Normal authorization, versioning and atomic commits apply throughout. Moving content into the project subjects it to the destination rules.

This is a design change. The current validator exempts only `/.config/structure/` and its parent directory by default in closed projects.

| `$presence` | If no child matches |
| --- | --- |
| `required` | Reject the transaction. |
| `recommended` | Report a suggestion and accept the transaction. |
| `allowed` (default) | Accept without a suggestion. |

Presence applies within each existing parent. A required pattern needs at least one match. Every matching child must be valid, including optional ones. A project may omit its issue tracker, but every issue in an existing tracker must have an `issue.md`.

For `$format: json` or `$format: yaml`, apply `$schema` to the parsed data. For `$format: markdown`, `$frontmatter` requires a YAML header and applies the referenced schema to that header. These references point to JSON Schema documents stored as YAML or JSON under `/.config/structure/`. Keep references local so copying a pattern with its dependencies makes it self-contained.

## Named templates

A type describes every valid instance. A template gives an agent one useful starting instance. A type can have any number of templates, including none. Keep them under `/.config/structure/templates/<type>/<name>/`. For example, a software project and a research project can start with different files and satisfy the same project type.

Give every template a descriptive name. Use `basic` for a general starting point. Mark at most one template per type with `default: true` in its `template.yaml`. Changing that choice preserves names and explicit invocations. In this example, the project default is `software`.

```text
templates/
  project/
    basic/
      template.yaml
      content/
        README.md
        design/
    software/
      template.yaml
      content/
        README.md
        design/
          overview.md
        issues/
        channels/
          general.ch
          decisions.ch
    research/
      template.yaml
      content/
        README.md
        design/
        issues/
        knowledge/
          index.md
  article/
    tutorial/
      template.yaml
      content.md
```

A folder template supplies the entire starting tree under `content/`, including empty directories. A file template supplies one file such as `content.md`. The destination supplies its final name. Only the content goes into the ting at the destination. Even when a child uses another type, creating the parent never runs a child template.

### Parameters

`templates/project/software/template.yaml` describes when to use this template and the values it takes.

```yaml
default: true
description: Start a software project with design notes and discussion channels.
parameters:
  name:
    description: Human-readable project name.
    type: string
    required: true
    example: BashKit
  description:
    description: What the project does in one sentence.
    type: string
    required: true
    example: A Bash interpreter written in Rust.
  language:
    description: Primary implementation language.
    type: string
    default: Unspecified
  maturity:
    description: Current development stage.
    enum: [experimental, development, production]
    default: experimental
```

The template's `content/README.md` uses these parameters.

```markdown
# {{name}}

{{description}}

- Language: {{language}}
- Maturity: {{maturity}}
```

Interpolate declared values in names and text, leaving binary content unchanged. A value in a name must keep it a single valid path segment. Reject undeclared placeholders and collisions between rendered names.

| Operation | Missing required value | Missing optional value |
| --- | --- | --- |
| Validate a template | Use its example | Use its default |
| Preview with `--dry-run` | Use its example and label it | Use its default |
| Create | Report the missing parameter | Use its default |

Require an example for every required parameter and a default for every optional one. Check those values against their declarations. Validate the sample rendering against its type, including nested requirements and content schemas. A sample proves that one combination works. Check every actual rendering too.

### Create an instance

```sh
ting structure create project /projects/bashkit --template software \
  --name "BashKit" --description "It's just bash, but in Rust"

ting structure create article /knowledge/getting-started.md \
  --template tutorial --title "Getting started"
```

An explicit `--template` selects by name. Otherwise use the template marked `default: true` for that type. If none is marked, list the available names and require an explicit choice, even for a single template. If the type has no templates, explain what to create by hand. Check that the destination accepts the requested type. For example, `/knowledge/index.md` has a literal rule and cannot receive an `article` just because the filename also matches `{slug}.md`.

Preview the rendered paths and content with `--dry-run` without publishing. On creation, validate the result at its actual location and commit the entire instance atomically. Reject an occupied destination.

## CLI

### Start with the things you can create

Run `ting structure` on arrival. Group templates by type, lead with what each type is for and show where it belongs. Include types without templates so an agent can discover what it can write by hand. Here is an excerpt.

```text
$ ting structure
project    A self-contained project workspace.
           /projects/{slug}/
  basic               Start with a README and a design folder.
  software (default)  Start with design notes and discussion channels.
  research            Start with a knowledge base.

issue      An individual issue. Discuss progress on the issue folder.
           /projects/{slug}/issues/{issue-id}-{slug}/
  No templates. See ting structure type issue

article    A standalone knowledge article.
           /knowledge/ and /projects/{slug}/knowledge/ at any depth
  tutorial  Walk a reader through a task.

Inspect a type     ting structure type project
Inspect a template ting structure template project/software
Inspect a location ting structure /projects/bashkit
```

List each reachable type once. Show recursive locations symbolically and keep unbound definitions separate from usable destinations. If the ting has no structure, say so. `ting structure templates` lists all available templates grouped by type. `ting structure templates project` narrows that list. Mark the selected template with `(default)` in both listings and expose `default` as a boolean alongside its name in JSON.

### Inspect a type, a path or a template

| Command | What the agent learns |
| --- | --- |
| `ting structure type issue` | Purpose, usage, possible locations, immediate children, naming patterns, presence, message rules, workflow types, templates and source definition. |
| `ting structure /` | Which top-level entries belong in this ting, including inline declarations without a named type. |
| `ting structure /projects/bashkit/issues/ISS-0042-login` | Which rule applies here, which values the name captures, whether the path exists and what can go inside it. |
| `ting structure type article --schema` | The JSON Schema for article frontmatter. For JSON or YAML files return the whole-file schema. |
| `ting structure template project/software` | Purpose, parameters, constraints, examples, defaults, starting tree and a runnable preview command. |
| `ting structure validate` | Problems in definitions, live resources and template examples, grouped by source. |

Inspect a path against the rules even if it does not exist. Show the matching declaration and the referenced definition. For folders, expand one level. For files, summarize the format, required fields and schema location. Offer `--schema` on file paths too. If no declaration matches, show the nearest matching parent and its accepted names.

```text
$ ting structure /projects/bashkit/issues/ISS-0042-login
issue   Folder, not yet created. Messages welcome here. Workflows  task
Discuss progress by addressing this folder.

Matched  {issue-id}-{slug}/ in issues.yaml
Values   issue-id = ISS-0042, slug = login
Rules    issue.yaml

required  issue.md       Markdown with YAML frontmatter. Send to the folder.
allowed   resolution.md  Document the eventual resolution.

Inspect fields  ting structure /projects/bashkit/issues/ISS-0042-login/issue.md --schema
```

```text
$ ting structure template project/software
project/software (default)
Start a software project with design notes and discussion channels.

Required
  --name         Human-readable project name. Example "BashKit"
  --description  What the project does in one sentence.
                 Example "A Bash interpreter written in Rust."

Optional
  --language     Primary implementation language. Default "Unspecified"
  --maturity     experimental | development | production. Default "experimental"

Creates
  README.md  design/overview.md  issues/  channels/general.ch  channels/decisions.ch

Preview
  ting structure create project /projects/bashkit --template software --dry-run
```

Follow [ting selection](ting.md#scope) and support `--json` throughout. In the catalog, return types with their bindings and template summaries. Preserve names and parameter declarations as data so an agent can construct a call without parsing help text.

### Show what needs to change in one pass

The default report is for an agent fixing a batch of edits. Every line should help it identify a gap, understand the rule or correct the script. Check the final staged state, collect every independent violation and group them by path. State the commit outcome once. Keep shell output separate. An agent needs to retry all intended changes, including those that passed validation.

For this example, an issue requires a string title and a status in its YAML frontmatter. The script created two misnamed folders, edited two other issues, added a knowledge base and staged a message.

```text
Nothing committed. No messages sent.

/projects/bashkit/issues/
  Rename ISS-42-login/ and ISS-43-sync/ to match {issue-id}-{slug}/
    issue-id  ISS- followed by at least 4 digits
    slug      lowercase letters or digits in hyphen-separated words
    Examples  ISS-0042-login/  ISS-0043-sync/
    Contents of both misnamed folders could not be checked.

  ISS-0044-search/
    Missing issue.md (Markdown with YAML frontmatter)
    notes.txt is unexpected. Only issue.md and resolution.md belong here.

  ISS-0045-export/issue.md
    Line 3  Invalid status "done" in YAML frontmatter
    Send to the issue folder with --to /projects/bashkit/issues/ISS-0045-export

  Both issue.md files require YAML frontmatter
    title   string
    status  open | in-progress | closed

Recommended
  /knowledge/index.md  Introduce this topic.

Original exec script saved to /tmp/ting-exec-q7m2k9xb.sh
Fix the script and rerun:
  ting exec --in t-12345 < /tmp/ting-exec-q7m2k9xb.sh
```

- Show shared constraints once near the affected entries. Name every offending path. Expand named patterns into their actual rules and give a valid example. Separate examples from verified corrections.
- Include the fields needed to create a missing file. For an existing file, give the line or field, the offending value when safe and the accepted type, range or choices. For a misdirected send, suggest a recipient only when the rules and permissions confirm it.
- Report missing parents once. If an invalid name or definition prevents checking a subtree, identify what remains unchecked. Continue checking independent paths. Keep recommendations separate from blockers.
- Apply the same grouping to previews and `ting structure validate`. For a broken template, point to the source under `/.config/structure/templates/`. For a missing argument, supply the exact flag and expected input. For example, `project/software needs --name <string> and --description <string>`.

Send diagnostics to stderr. Validation exits nonzero on blocking problems. Keep stable codes in `--json` only. Return each finding with its severity, absolute path or argument, field or line, rule source, expected and actual values when safe, and suggested correction. Preserve the transaction outcome separately.

### Recover a rejected edit

When Ting confirms that it rejected an edit, the client saves the exact script it submitted to `ting exec` as `/tmp/ting-exec-<random>.sh` on the client host. This works for inline scripts and standard input, including heredocs. The absolute path works from any working directory. The agent edits only the affected lines and reruns the entire script.

Identify the saved file as the original exec script and end the report with a ready-to-run command as above. Pin the resolved ting with `--in` and preserve any `--message` with shell quoting. An edited script gets a fresh request ID. Expose the recovery path and invocation in `--json` too.

Create a fresh, owner-only file without overwriting existing files or following symlinks. If saving fails, keep the original findings and say why the script could not be saved. Never rerun automatically. If the commit outcome is unknown, resolve the [original request](execution.md#from-snapshot-to-commit) before suggesting a fresh execution.

## Keep a consistent ting consistent

Validate the complete candidate tree and template examples when first adopting a structure or changing its rules. Check changes to templates against their types in the same transaction. Allow a rule change and the corresponding migration in one [transaction](execution.md#from-snapshot-to-commit).

For ordinary commits, aim for millisecond validation. Compile the patterns and schemas once per structure revision. Reuse validation results for templates whose inputs and dependencies have not changed. Check changed resources, the parents that gained or lost children, moved subtrees under their new rules and the final locations of message targets and new workflows. Recheck the structure revision at commit. Reject the whole transaction on failure and return the same actionable diagnostics. Intermediate edits may be incomplete.

Anyone who can edit the ting can edit its structure. Access control is separate. Structure authors need no special role.

### Implementation limits

Each definition set and template library can contain up to 8,192 entries. The server reads up to 32 MiB of definition text and up to 32 MiB per JSON, YAML or frontmatter-bearing file. Rendered text must fit the 8 MiB staging budget per instance. Binary files keep immutable content references. Use `--param KEY=VALUE` for parameters whose names coincide with CLI options. Creating an instance also creates missing parent folders when their rules permit it.
