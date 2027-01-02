# Imported bindings for one fresh Monty interpreter.
def process(target, *, flag, source="files", group_by="all", concurrency="group", order=None, on_failure="continue", batch=None, max_wait=None, exclude_self=False):
    def identity(handler):
        return handler
    return identity

def subscribe(target, events=None, because=None, exclude_self=False, concurrency="group", group_by="all"):
    def identity(handler):
        return handler
    return identity

def schedule(cron, tz="UTC", missed="latest", because=None):
    def identity(handler):
        return handler
    return identity

def _query(args):
    import json
    return _ting_query(json.dumps(args))

class Resources:
    def __call__(self, path):
        return _ting_resource(str(path))

    def history(self, ref, *, limit=128):
        rows = _query({"op": "resource_history", "target": str(ref)})
        return _RecordPage(rows, limit=limit)

    def read(self, ref, *, revision=None):
        return _query({"op": "read", "target": str(ref), "revision": revision})

    def list(self, pattern="/**", *, limit=128):
        rows = _query({"op": "resources", "pattern": str(pattern)})
        return _RecordPage(rows, limit=limit)

resource = Resources()

def search(text=None, scope=None, *, sort=None, reverse=False, created_since=None,
           updated_since=None, limit=128):
    rows = _query({"op": "search", "text": text, "scope": scope, "sort": sort,
                   "reverse": reverse, "created_since": created_since, "updated_since": updated_since})
    return _RecordPage(rows, limit=limit)

class _EventPage:
    def __init__(self, args):
        page = _query(args)
        self.items = page.items
        self.complete = page.cursor is None
        self.through = page.through
        self.args = args
        self.cursor = page.cursor

    def next(self):
        if self.complete:
            raise ValueError("No further events")
        args = self.args.copy()
        args["cursor"] = self.cursor
        return _EventPage(args)

def history(*, after=0, through=None, limit=128):
    return _EventPage({"op": "stream", "messages": False, "after": after,
                       "through": through, "limit": limit})

class _RecordPage:
    def __init__(self, rows, offset=0, limit=128):
        if not isinstance(limit, int) or limit < 1 or limit > 8192:
            raise ValueError("Page size must be between 1 and 8192")
        self.limit = limit
        self.rows = rows
        self.items = rows[offset:offset + limit]
        self.offset = offset + len(self.items)
        self.complete = self.offset == len(rows)

    def next(self):
        if self.complete:
            raise ValueError("No further items")
        return _RecordPage(self.rows, self.offset, self.limit)

class Actors:
    def list(self, *, limit=128):
        return _RecordPage(_ting_actors(), limit=limit)

    def get(self, ref="me"):
        return _ting_actor(ref)

actor = Actors()

class Messages:
    def get(self, ref):
        return _query({"op": "message", "target": str(ref)})

    def thread(self, ref, *, after=0, through=None, limit=128):
        return _EventPage({"op": "stream", "messages": True, "thread": str(ref),
                           "after": after, "through": through, "limit": limit})

    def list(self, *, to=None, sender=None, after=0, through=None, limit=128):
        return _EventPage({"op": "stream", "messages": True, "to": to,
                           "sender": sender, "after": after, "through": through,
                           "limit": limit})

    def reply(self, ref, tldr, body=""):
        return _ting_reply(ref, tldr, body)
    def send(self, to, tldr, body="", *, once=None):
        return _ting_message(to, tldr, body, once)

message = Messages()

class Workflows:
    def list(self, pattern="/**", *, state=None, assignee=None, limit=128):
        return _RecordPage(_ting_workflows(pattern, state, assignee), limit=limit)

    def update(self, id, *, state=None, assignee=None, description=None):
        return _ting_workflow_update(str(id), state, assignee, description)

    def ensure_task(self, project, key, description):
        return _ting_task(project.id, key, description)

    def get(self, id):
        return _ting_workflow(str(id))

workflow = Workflows()

def send(to, tldr, body=""):
    return _ting_send(to, tldr, body)

def signal(project, key, ready, tldr):
    return _ting_signal(project.id, key, ready, tldr)


def reply(ref, tldr, body=""):
    return _ting_reply(ref, tldr, body)

def decision(*, questions, state, role="decision"):
    import json
    return _ting_async(json.dumps({"kind": "decision", "role": role, "questions": questions, "state": state}))

def custodian(*, prompt, role, mission, read_only=False):
    import json
    return _ting_async(json.dumps({"kind": "custodian", "prompt": prompt, "role": role, "mission": mission, "read_only": read_only}))
