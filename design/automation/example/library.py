# ting: name = Library editor
"""Review one outstanding notice per invocation and publish a source-linked report."""

from pathlib import Path
from ting import custodian, decision, resource, schedule, subscribe


@subscribe("/changes/*.md", events="resource", exclude_self=True)
@schedule("0 7 * * *", tz="Europe/Oslo", missed="latest")
def review(event):
    page = resource.list("/changes/*.md")
    while True:
        for row in page.items:
            notice = resource(row.path)
            if not notice or notice.archived or notice.content_revision is None:
                continue
            rev = notice.content_revision
            destination = Path(f"/reviews/{notice.id}-{rev}.md")
            if destination.is_file():
                continue
            text = resource.read(notice.id, revision=rev)
            assessment = decision(
                role="judgement",
                state={"notice": text},
                questions={
                    "exception": {
                        "type": "binary",
                        "instructions": "Does the notice contain an exception, condition or ambiguity?",
                    },
                },
            )
            current = resource(row.path)
            if (
                not current
                or current.id != notice.id
                or current.revision != notice.revision
            ):
                return
            result = custodian(
                prompt="prompts/librarian.md",
                role="flash"
                if assessment.answers["exception"].probability < 0.05
                else "review",
                mission=f"Apply notice {notice.id} revision {rev} to /knowledge.\n\n{text}",
            )
            current = resource(row.path)
            if (
                not current
                or current.id != notice.id
                or current.revision != notice.revision
            ):
                print("Source changed during review. Inspect the tool receipts.")
                return
            if result.status == "completed" and not destination.is_file():
                destination.write_text(
                    f"# Review of {row.path}\n\n{notice.id} revision {rev}\n\n{result.report}\n"
                )
            else:
                print(result.status, result.report)
            return
        if page.complete:
            return
        page = page.next()
