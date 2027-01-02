# Page through files, messages and history in Monty

Manual scripts and handlers share these reads with `resource.read`.

```python
from ting import history, message, resource, search

page = message.list(to="/decisions/**", limit=20)
while True:
    for post in page.items:
        print(post.seq, post.reference, post.tldr)
    if page.complete:
        break
    page = page.next()
print(page.through)
```

`message.get(ref)` returns a visible message or `None`. Inspect flags per target under `post.resources`. Each flagged target has `flags` with name, actor, time (`at`) and change sequence (`seq`). Page through `message.thread(ref)`, `message.list(to=..., sender="me")` or `history()`. Use `after` exclusive, `through` inclusive and `limit` 1–500 (default 128). Save the fixed `page.through` only after full coverage. Explicit `through` excludes staged sends. Otherwise finish paging before sending.

`resource(path)` returns `None` or a record with `id`, `path`, `owner`, `revision`, `content_revision`, `created_ms`, `updated_ms`, `flags`, `approved`, `archived`, `fields`. `flags` lists current assertions. `superseded_flags` lists names covering older content. Use `resource.read(ref)` for text or pass `revision=` for exact retained content. Use IDs across moves or deletion. Unavailable revisions raise errors.

`resource.history(ref)` lists revisions newest first with `available`. Use `resource.list("/articles/**")` for inventory or `search("exception", scope="/articles")` for ranked hits. These three use the same paging loop without `through`. Full selection must fit memory and 8,192 rows.

For the newest files and folders, use `search(scope="/articles", sort="created", created_since="7d")`.
Use `sort="updated"` and `updated_since="24h"` for recent changes. Add
`reverse=True` for oldest first. Each hit includes both timestamps in Unix milliseconds.
