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
request would exceed its estimated budget. Cupel can drop optional turn labels
to make a request fit without losing preview references. If the projection is
still too large, Cupel can make one bounded checkpoint call. The checkpoint
receives excerpts of newly covered turns and the previous summary once, if one
exists. Cupel resumes from the accepted summary and covered turn IDs stored
in local transcript records. An incomplete response does not advance coverage,
but its reported usage still counts. Cupel stops with a limit error if the
request still does not fit. A provider overflow can trigger one retry with a
smaller request.

## Replay and rollout

Run the offline fixture with `cargo test --locked -p cupel-coding-agent --test refold -- --nocapture`.
It records a mixed read, search, patch, and shell session before reopening the
transcript. At the first boundary, deduplication reduced the estimated input
from 6,545 tokens to 5,441. The second boundary produced these estimates:

| Projection | Raw input | Projected input | Checkpoint input |
| --- | ---: | ---: | ---: |
| ReFold, deduplication only | 6,774 | 5,670 | 0 |
| ReFold, deduplication and folding | 6,774 | 4,602 | 0 |
| Legacy pruning, 4,096-token window | 6,596 | 3,097 | 0 |
| Legacy pruning and checkpoint, 1,536-token window | 6,596 | 2,224 | 647 |

Both legacy estimates omit the ReFold instructions and `restore_history`
schema. The smaller legacy window forces a checkpoint with a mock summary.
That projection still exceeds its window and cannot be dispatched. These are
input estimates, not billed savings or equivalent task runs.

Before rollout, run paired tasks on the same model route and settings. Record
elapsed time, solve rate, tokens, cache reads and writes, billed cost per solved
task, and individual task regressions. Include checkpoint calls in the totals.
Any protected-state or exact-restore failure blocks rollout. Live paired-task
results have not been collected.
