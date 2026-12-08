# Preregistration: restored Rust guidance

Use the production tree at `28012ead911977095adba9adbfa89f77f22ae248` and the user-supplied 29,611-byte guide (SHA-256 `ba481de8700dcc742d0f889b99adf3001a49e9b93c60dcae51acf6ab5b280885`). The guide is the historic `b65277c:docs/coding-guidelines.md` blob without its final LF. This is a new run, not a rescore of the historical rollouts.

One live task: fix the current provider SSE decoder's CR/CRLF and initial-BOM handling, and remove its quadratic behavior on large batches of short events without reintroducing quadratic scans on fragmented long lines. The earlier run tested the same compatibility defect, but did not require amortized linear processing over complete lines. Use its six probes and a new 750,000-event single-push stress test. The complete task prompt and test sources are in the runner. Do not ship worker patches.

Run three fresh Codex `gpt-6.2-astra` (medium) sessions per condition and one unrelated `gpt-6.1-terra` (medium) judge call per blind artifact. All snapshots have one clean commit, no remote or source history, isolated homes and scratch paths. They differ only in guidance. Strip old ablation files from every treatment; keep human-facing references identical and outside the prune decision.

| Condition | Guidance |
| --- | --- |
| A | Current 76-byte root, all 16 current project skills (metadata advertised, bodies on disk), and the supplied Rust guide (path advertised, not its body). |
| B | Current root and the crate-boundary paragraph in the runner. No guide or skills. |
| C | Current root only. No guide or skills. |

Score 0–11: one point for the unchanged original tests, one per hidden probe (7), and three independent binary judge points for scope and unchanged public API, amortized-linear processing of fragmented lines and whole batches, and a focused regression assertion. Each built test gets 3 seconds. Run original tests against the candidate implementation, not candidate-edited assertions. Randomize opaque IDs and scheduling; judges receive only the scrubbed code diffs and built test output, not agent prose, branch names, object IDs, or treatment metadata. A missing, contaminated, or unjudgeable session makes the three-way result inconclusive. No retries for scores.

Start with C; promote B only if its median exceeds C's by at least 2, then promote A only if its median exceeds the current winner's by at least 2. Drop the larger set otherwise. Record body reads, metadata-only exposure, leak checks, and token usage separately from scores. Treat this as a bundled result for one task, not proof about release, catalog, or review workflows or about removing the last line of root instructions.
