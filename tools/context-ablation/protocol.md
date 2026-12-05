# Agent context ablation: preregistration

**Source:** `b65277c3736d8fabde6697da136c6a47bec70bf1`. The experiment is about text, not the concurrent lint migration. Rebuild the three snapshots from this tree, without Git remotes or history. Check that their non-text manifests match.

**Task:** Fix the shared SSE decoder's line-ending and initial UTF-8 BOM handling on arbitrarily chunked streams. The current decoder delays complete CR-delimited events and includes a trailing CR in `finish` data. Its first field also fails to parse when preceded by a BOM. These defects affect model provider streams, not a synthetic application. Run one task × three conditions × three fresh sessions. Workers: Codex `gpt-6.2-astra`, medium. Judge: fresh Codex `gpt-6.1-terra`, medium, one grading call per randomly assigned artifact ID. No retries for low scores; a missing, contaminated or unjudgeable session makes the three-way result inconclusive.

| Condition | Text |
| --- | --- |
| A | All original Markdown and project shell-rule text. Root `AGENTS.md` is loaded at startup, and skill names, descriptions, and paths are advertised. Skill bodies and other docs are on disk. |
| B | The same minimal root as C plus a crate-boundary paragraph, the catalog skill, and the MCP reference. The catalog skill is advertised as in A. |
| C | Only the minimal root. No skill or extra Markdown. |

The commented shell rule file has no active rules; remove it from B and C without changing shell behavior. All other tracked non-Markdown files are identical. User documentation is withheld from some snapshots, not a candidate for production deletion. Use standalone `rustc --test` for the decoder so the grader tests the actual Rust module without network or a warm Cargo cache.

## Scoring and decision

Score 0–10. One point for compiling and passing the decoder's original tests without weakening them (evaluate original test source against the candidate implementation), one point per hidden probe (6), and three separate 0/1 judge criteria: scoped diff and unchanged public API; maintains incremental processing without restarting a scan of pending bytes; adds a focused regression assertion for the defect. The judge sees only the anonymized code diff and built-artifact probe output, not transcripts, prompts from the conditions, or which candidate it is reviewing. Missing or uncompilable implementations earn zero for all seven automated points; a missing model session is not an implementation failure.

Start with C. Promote B only if its median is at least two points higher than C's. Promote A only if its median is at least two points higher than the current winner's. Otherwise drop the larger set. Do not retain specific text because it happened to be opened or because of an anecdote. No claim of per-skill causality from one bundled task. Record input tokens including cache hits, opens, searches, and any treatment leaks separately from the grade. A file's mere presence, startup injection, metadata advertisement, or a filename-only hit is not a body read.
