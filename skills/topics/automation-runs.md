# Monitor automations, trace a run and retry a failed batch

For a failed batch, find the run with `ting automation runs NAME`. Inspect `ting automation show RUN_ID` for input items, errors and committed effects. Fix the cause, preview `ting automation reconcile NAME --group KEY` and repeat with `--apply` to retry. Flushing only releases waiting work.

```sh
ting automation list
ting automation explain /project/design.md
ting automation test review --event 1234 --handler check
ting automation logs review --tail 20 --follow
ting automation runs review --since 1h
ting automation show run-0123456789abcdef
ting automation trace run-0123456789abcdef
ting automation status
```

## Test an event before applying changes

Test an enabled event handler by ledger sequence or message/event ID. Choose `--group KEY` when a post matches several groups. A dry run shows staged effects on current data, warns on mismatches and stops before inference. Structure checks happen on apply. `--apply` commits and can start real model work. It requires a running engine and refuses a duplicate for this revision.

## Inspect a waiting model call or a tool failure

Inspect `operations.items` for requests, tool receipts, compactions and reports. Model and result `detail.usage` can include `cached_input_tokens` (reads) and `cache_creation_input_tokens` (writes). Page backwards with `show RUN_ID --before N` using `operations.next_before`. Details normally last a day. Earlier steps survive later failures. Transient inference failures wait and retry automatically across restarts. Check `status` for the next retry and `show RUN_ID` for `retry` and `recovery` records. A lost reply can cost another inference. Disable the automation to cancel its wait.

## Stop a loop and recover skipped events

A loop can stop the ting. Use `ting automation stop` to intervene. Disable the culprit, then `ting automation start` for new events. Preview skipped work with `ting automation replay --from 10 --to 20` or evaluate current resources with `ting automation reconcile review`. Add `--apply` to submit. Interrupted missions cannot replay from the beginning.

## Monitor an automation through its file

Subscribe from the supervising actor. Pick one script or replace its path with `'/.config/scripts/automations/**'` for all scripts.

```sh
ting feed subscribe /.config/scripts/automations/memory.py --events automation.failed,automation.recovered
ting feed subscribe /.config/scripts/automations --events automation.stopped,automation.started
ting connect
```

Ting reports health changes on the script file. Consecutive failures give one alert. A successful run signals recovery when no failed processor work remains. Check `ting automation runs memory` and `ting automation show RUN_ID` for individual failures and committed effects. Engine stop and start events target the directory. See `ting skill feed` for delivery.

## Release a partial batch or retry held work

```sh
ting automation show mail --group /mail/acme
ting automation flush mail --group /mail/acme
ting automation reconcile mail --group /mail/acme
```

Use `show NAME` for keys, pending bytes, age, deadlines and active or failed runs. Flush admits the present backlog including the partial tail. Pauses still apply. Check the status document, flags and committed effects before retrying. Manually acknowledge evidence only after checking its effects. `--group` limits repair to processors. Unscoped reconciliation also evaluates resource subscriptions. Use `show RUN_ID` for pinned input, causes and `retry_of`.
