# Read resources, messages and history in Monty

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

`message.get(ref)` returns a visible message or `None`. Page through `message.thread(ref)`, `message.list(to=..., sender="me")` or `history()`. Use `after` exclusive, `through` inclusive and `limit` 1–500 (default 128). Save the fixed `page.through` only after full coverage. Explicit `through` excludes staged sends. Otherwise finish paging before sending.

`resource(path)` returns `None` or a record with `id`, `path`, `owner`, `revision`, `content_revision`, `flags`, `approved`, `archived`, `fields`. Use `resource.read(ref)` for text or pass `revision=` for exact retained content. Use IDs across moves or deletion. Unavailable revisions raise errors.

`resource.history(ref)` lists revisions newest first with `available`. Use `resource.list("/articles/**")` for inventory or `search("exception", scope="/articles")` for ranked hits. These three use the same paging loop without `through`. Full selection must fit memory and 8,192 rows.
