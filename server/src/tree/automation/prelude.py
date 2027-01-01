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

class Actors:
    def get(self, ref="me"):
        return _ting_actor(ref)

actor = Actors()

class Messages:
    def send(self, to, tldr, body="", *, once=None):
        return _ting_message(to, tldr, body, once)

message = Messages()

class _WorkflowPage:
    def __init__(self, rows, offset):
        self.rows = rows
        self.items = rows[offset:offset + 128]
        self.offset = offset + len(self.items)
        self.complete = self.offset == len(rows)

    def next(self):
        if self.complete:
            raise ValueError("No further workflows")
        return _WorkflowPage(self.rows, self.offset)

class Workflows:
    def list(self, pattern="/**", *, state=None, assignee=None):
        return _WorkflowPage(_ting_workflows(pattern, state, assignee), 0)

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
