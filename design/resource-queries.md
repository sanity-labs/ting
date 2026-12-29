# Finding resources

**Design proposal · 29 December 2026** · [Resource trees](resources.md) · [Text revisions and headstones](resources.md#text-revisions-and-headstones)

`ls` answers “Where does this fit?” and `search` answers “What should I open first?” Both operate on the same set of readable resources. An agent can switch views without learning a second query language.

## One query, two views

```console
$ nuum ls /projects --ext md --text 'key rotation' --depth 3
/projects/
  horizon/
    runbook.md
  nuum/
    design/
      keys.md
      recovery.md
    rollout.md

$ nuum search 'key rotation' /projects --ext md --depth 3
/projects/nuum/design/keys.md        Key rotation and recovery
/projects/horizon/runbook.md         …perform key rotation before rollout…
/projects/nuum/rollout.md            …rotation of the signing key…
/projects/nuum/design/recovery.md    …recover the key after rotation…
```

Both queries match four documents. The tree shows the folders needed to reach them. The flat view ranks all four together. A folder included solely for context never becomes a search hit.

Use one resource query operation on the space worker. It takes a scope, predicates, optional full-text expression and view. The two CLI commands supply different defaults. The server applies the view and output bounds before sending a response. The client never downloads a tree to filter it.

## Scope and filters

```sh
nuum ls
nuum ls /projects --depth 3
nuum ls '/projects/**/*.task' --assigned-to me --state open
nuum search --assigned-to me --state open '/projects/**/*.task'
nuum search '"key rotation"' /projects --ext md --owner iam-def23
nuum ls //uu12345/design --text '"key rotation"' --updated-since 7d
```

The positional argument to `ls` is a scope. In `search [TEXT] [SCOPE]`, a path, glob starting with `/` or recognized ID selects scope. Use `--text` on either command for a query that looks like a reference, or `--scope` to make the destination explicit. Quote globs so the shell passes them through unchanged.

| Input on either command | Selection |
| --- | --- |
| Reference or `--scope` | One folder, file or path pattern. Default to the selected space's root. |
| `--depth N` | At most N levels below the scope root. Immediate children are level 1. For a glob, measure from its fixed folder prefix. |
| `--ext md`, `--kind folder` | Match a filename extension or stored resource kind. A suffix is a convention. |
| `--owner IAM`, `--assigned-to IAM`, `--tracked-by IAM` | Filter by a visible relationship. Resolve `me` to the caller's IAM. |
| `--state open`, `--updated-since 7d` | Match structured state or the time of the last committed change. |
| `--text EXPR` | Match indexed names, titles, descriptions and text content. |
| `-a` | Include hidden entries the caller may see. Explicit navigation into a hidden directory also works. |

Combine different filters with AND. Repeated choices within one field use OR. A missing field fails its predicate. A plain folder listing defaults to immediate children. A folder path sets the starting point of a walk. Search, a glob or a filtered listing examines the whole matching subtree unless given a depth bound. A file scope tests the file itself. A single `*` stays inside a path component. A `**` spans zero or more levels.

Resolve [one destination space](resources.md#a-link-is-passive) before querying. Neither wildcards nor full-text search traverse links into another space. Use current access rules before deriving counts, folder context, snippets and pages. No query should reveal a hidden sibling through an overflow count.

## A quick tree preview

Only an **unfiltered** `ls` with an explicit `--depth` greater than one abbreviates individual folders. This is the exploratory command an agent runs before it knows how large the tree is.

```console
$ nuum ls /projects --depth 2
/projects/
  horizon/
    README.md
    security.ch
  nuum/
    design/
    incidents/
    releases/
    reviews/
    tasks/
    … +562 items
  ops/
    README.md
    updates.ch
```

Show up to five visible children independently in each expanded folder, including the starting folder. Sort folders first, then names in stable order with ID as a tie-breaker. The 567 immediate children of `/projects/nuum` take six lines at level two. The next sibling still gets its own allowance.

Count only omitted immediate children, never their descendants. Skip the omitted subtrees entirely. Use a count of visible children in the space database so the agent never has to fetch or walk those entries. Do not count anything beyond the requested depth. In JSON, attach `omitted_children` to the folder so callers can tell an abbreviated preview from an exhaustive listing.

To see the remaining entries, list the folder directly. To find a specific file, filter the original tree.

```sh
nuum ls /projects/nuum --limit 20
nuum ls /projects/nuum --limit 20 --cursor NEXT
nuum ls /projects --depth 2 --ext md
nuum search 'rotation' /projects --depth 2
```

**A filter turns off the per-folder preview.** A glob, text query or metadata predicate makes the request selective. All matching children qualify, even in a folder with hundreds of matches. An explicit depth still limits how far to look. A matching folder that also provides context appears once. No empty context branches appear. A plain `ls`, `ls --depth 1` and every `search` also skip the preview cap. The visibility switch `-a` alone keeps preview mode.

## One page at a time

Bound the whole response too. Even a five-way tree can grow large. Proposed defaults are 100 tree entries and 20 ranked hits. Use `--limit` to change the page size. Keep result counts, context rows and overflow markers within the response budget. Return full paths in JSON so a page remains intelligible when it starts in the middle of a folder.

A single `next` cursor resumes the same query in tree or relevance order. For a preview it continues the bounded walk, skipping branches marked as omitted. For a filtered listing or search, paging to the end reaches every hit. No per-folder cursor is needed.

Repeat the same query with `--cursor`. Bind cursors to the space, caller, effective query, ordering and view. Freeze relative time cutoffs. Reject stale cursors when changes would reorder results or invalidate visibility.

## Ranked results and full-text indexing

Maintain one SQLite FTS5 index per space over [current revisions](resources.md#text-revisions-and-headstones). Index filename, title, description and searchable text in separate columns. Binary files can match by metadata. Never index their bytes, previous versions, private messages or inbox copies in this index. A discussion attached to a document does not become part of its searchable text.

Start with all query terms required, in any order. Double quotes group an exact phrase. Parse a small query language and return an actionable error for malformed input. Bind values in the database query. Apply identical text matching in both views.

Use weighted BM25 as the starting ranker. Give name and title matches more weight than descriptions and body text. Break ties by full path and stable ID. For a filter-only search, order by most recently changed, then path and ID. Show one row per resource with its path and a short matching excerpt. Let `cat` fetch the full document.

Both JSON views carry stable ID, path, kind and revision for each result. Tree rows distinguish real hits from context and include depth. Ranked rows can carry a snippet. Any result can be opened by ID even after a rename.

## Checks for implementation

- Compare the IDs from all filtered tree pages with all ranked pages for the same scope, depth, filters and text. Exclude context rows and check for duplicates.
- Put 567 visible children and two inaccessible children in one folder and two visible children in another. Verify `… +562 items` and both entries in the small folder.
- Put six matching Markdown files in one folder. Show all six with `ls --depth 2 --ext md`. Put the highest-ranked match behind a branch omitted by the unfiltered preview. It must still lead the ranked page. Put the only match under the last alphabetic sibling and verify that it survives filtering.
- Bound a deep, wide tree by total page size. Resume each view, then change access and verify stale pages cannot disclose results.
- Update a text file and verify the previous wording disappears from both views immediately. Delete, restore and reuse a path without reviving stale matches.
