# Test, trace and recover automation runs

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

Test an enabled event handler by ledger sequence or message/event ID. A dry run shows staged effects on current data, warns on mismatches and stops before inference. Structure checks happen on apply. `--apply` commits and can start real model work. It requires a running engine and refuses a duplicate for this revision.

Inspect `operations.items` for requests, tool receipts, compactions and reports. Model and result `detail.usage` can include `cached_input_tokens` (reads) and `cache_creation_input_tokens` (writes). Page backwards with `show RUN_ID --before N` using `operations.next_before`. Details normally last a day. Earlier steps survive later failures. Transient inference failures wait and retry automatically across restarts. Check `status` for the next retry and `show RUN_ID` for `retry` and `recovery` records. A lost reply can cost another inference. Disable the automation to cancel its wait.

A loop can stop the ting. Use `ting automation stop` to intervene. Disable the culprit, then `ting automation start` for new events. Preview skipped work with `ting automation replay --from 10 --to 20` or evaluate current resources with `ting automation reconcile review`. Add `--apply` to submit. Interrupted missions cannot replay from the beginning.
