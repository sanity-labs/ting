# Imported bindings for one fresh Monty interpreter.
def subscribe(target, events=None, because=None, exclude_self=False):
    def identity(handler):
        return handler
    return identity

def schedule(cron, tz="UTC", missed="latest", because=None):
    def identity(handler):
        return handler
    return identity

def resource(path):
    return _ting_resource(str(path))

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

def decision(*, role, questions, state):
    import json
    return _ting_async(json.dumps({"kind": "decision", "role": role, "questions": questions, "state": state}))

def custodian(*, prompt, role, mission):
    import json
    return _ting_async(json.dumps({"kind": "custodian", "prompt": prompt, "role": role, "mission": mission}))
