# Run a scheduled job and handle missed times

Save as `/.config/scripts/automations/hourly.py`. One literal schedule per function can coexist with subscriptions using one serial group.

```python
from ting import schedule

@schedule("0 8-16 * * 1-5", tz="Europe/Oslo", missed="latest")
def hourly(event):
    print(event.scheduled_at, event.scheduled_local, event.missed_count)
```

```sh
ting automation show hourly
ting automation test hourly --at 2027-01-04T07:00:00Z
ting automation enable hourly --review REVIEW_ID --allow resource.read
```

Preview any exact minute before enabling. Replace REVIEW_ID with the reviewed script’s `review_id`. This example only prints and needs read access. Off-schedule times warn. No writes, model calls or `--apply`. Before first enable `actor.get()` returns `None`.

Numeric fields are minute, hour, day of month, month, weekday (Sunday 0 or 7). Lists, ranges and steps work. Either restricted day field can match when both are restricted. Default UTC. Missing local minutes skip, repeated minutes run once at the first occurrence.

After downtime `latest` (default) combines due times, `each` drains in order, `skip` records misses. Deliberate stops skip all. See `automation.missed` on the script.

`automation.schedule` has empty targets and matches. Other fields include `cron`, `tz`, `missed`, `scheduled_ms`, `first_at`, `previous_at` (initially null), `started_at`. Times ending in `_at` are UTC. Save evidence of completed work separately.
