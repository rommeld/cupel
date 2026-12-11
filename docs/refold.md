# Reversible context folding

Cupel uses ReFold in coding sessions that have a transcript. ReFold changes the
model request. It does not rewrite the transcript or change its retention.

- Cupel replaces repeated `read` and `grep` previews with references only when
  a matching record remains in the same request. The `read` reference preserves
  the later read's observation header. Search results still cannot authorize a
  patch.
- The model can suggest a one-line progress note for displayed turn IDs. Cupel
  can archive older, complete batches of successful reads and searches. It
  keeps user messages, the two latest successful turns, the latest read for
  each source, and batches with errors, shell output, or mutation receipts.
- `restore_history` recovers the recorded result or batch from the same
  transcript. It cannot run the original tool or make a historical read valid
  for `apply_patch`.

Cupel rebuilds the request prefix after eight completed turns or before a
request would exceed its estimated budget. If the projection is too large,
Cupel can make one bounded checkpoint call. The checkpoint sees excerpts of
newly covered turns and, if present, the previous checkpoint once. Cupel stops
with a limit error if the request still does not fit. A provider overflow can
trigger one retry with a smaller request.

## Replay and rollout

Run the offline fixture with `cargo test --locked -p cupel-coding-agent --test refold -- --nocapture`.
It records a mixed read, search, patch, and shell session before reopening the
transcript. It prints estimated input tokens at the deduplication and fold
boundaries. The estimate is not a provider bill.

Before a rollout, compare saved requests against legacy pruning and
checkpointing. Replay the same history with deduplication alone, then with
folding. After those checks, run paired tasks on the same model route and
settings. Record elapsed time, solve rate, tokens, cache reads and writes,
billed cost per solved task, and individual task regressions. Include
checkpoint calls in the totals. Any protected-state or exact-restore failure
blocks rollout. Live paired-task results have not been collected.
