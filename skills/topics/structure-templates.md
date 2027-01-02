# Create files and folders from reusable templates

Run `ting structure type project` and `ting structure templates project`
first. Use your ting’s types and a fresh template name. The example below
uses the `project` and `article` types from `ting skill structure-rules`.

Each `/.config/structure/templates/TYPE/NAME/` contains `template.yaml`
and either a complete `content/` tree or one file such as `content.md`.
Include empty directories. The destination supplies the final name.
Child templates never run automatically. Several named templates can
satisfy the same type. Mark at most one per type with `default: true`.
Without that marker callers must pass `--template NAME` even for one choice.

## Install two templates together

Run from the host in the joined example ting. The script checks that both
template names are unused. Keep the heredoc delimiters quoted.

```sh
ting exec << 'TING'
set -e
cd /.config/structure
mkdir -p templates/project templates/article
mkdir templates/project/software
mkdir templates/article/tutorial
cd templates/project/software
cat > template.yaml <<'YAML'
description: Start a software project with design notes and a channel.
default: true
parameters:
  name:
    description: Display name.
    type: string
    required: true
    example: BashKit
  description:
    description: One sentence about the project.
    type: string
    required: true
    example: A shell in Rust.
  stage:
    enum: [experimental, stable]
    default: experimental
  channel:
    type: string
    default: general
YAML
mkdir -p content/design content/issues content/channels
cat > content/README.md <<'TEXT'
# {{name}}

{{description}}

Stage: {{stage}}
TEXT
echo 'Discuss {{name}} here.' > 'content/channels/{{channel}}.ch'
cd ../../article/tutorial
cat > template.yaml <<'YAML'
description: Walk a reader through one task.
parameters:
  title:
    type: string
    required: true
    example: Getting started
YAML
cat > content.md <<'TEXT'
---
title: |-
  {{title}}
status: open
---
# {{title}}
TEXT
ting structure validate
TING
```

Each parameter needs a `type` (`string`, `integer`, `number` or `boolean`)
or an `enum`. Use letters, digits, underscores and hyphens in parameter names.
Supply an `example` for every required value and a `default` for every
optional one. Validation renders a sample with these values and checks it
against the type. Each actual rendering must also pass.

`{{key}}` inserts literal text once in file contents and entry names.
Binary bytes stay unchanged. Names must remain single valid segments and
must stay distinct. Interpolation does no JSON, YAML or shell escaping.
The tutorial uses a YAML block scalar (`|-`) to keep a single-line title
like `123` or `Fix "login": retry` a string. Keep the two-space indent.
Multiline input needs indentation on each line.
Preview actual values and check the resulting header.

## Inspect, preview and create

```sh
ting structure templates
ting structure template project/software --json
ting structure create project /projects/bashkit --dry-run
ting structure create project /projects/bashkit --name BashKit --description "A shell in Rust" --stage stable
ting structure create article /projects/bashkit/knowledge/setup.md --template tutorial --title "Getting started"
ting structure validate
```

Use `--param KEY=VALUE` for names reserved by the CLI. Preview uses
labeled examples for omitted required values. Creation needs real values,
a free destination and the correct binding. Here `knowledge/index.md`
has a literal rule and cannot receive the `article` template.
If no preview command is shown, inspect the type and supply a free path
under an existing parent. The template library allows 8,192 entries. Rendered text must fit 8 MiB
per instance. See `ting skill structure` for recovery after rejection.
