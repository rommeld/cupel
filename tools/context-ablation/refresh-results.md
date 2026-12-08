# Restored guidance ablation results

**Keep C.** All nine fresh candidates scored 11/11. Neither larger set cleared the [preregistered](refresh-protocol.md) two-point median threshold. The audit worktree keeps the existing 76-byte `AGENTS.md`, removes the 16 restored project skills, and does not add the 29,611-byte Rust guide. That reduces tested guidance on disk from 69,944 to 76 bytes, excluding metadata. The guide was untracked in the original checkout; that checkout was left untouched. Human-facing documentation was held fixed.

## Scorecard

The unfixed shared SSE decoder passed the original unit tests and the fragmented-line probe. It failed five CR/BOM probes and timed out on a single push containing 750,000 short events. All nine candidates passed the unchanged original tests and all seven probes. The separate judge gave each of them all three points for scope and API, streaming complexity, and regression coverage. Neither the decoder nor any worker patch is changed in this branch.

| Condition | Scores | Median | Median input tokens including cache hits | Median uncached input tokens | Median output tokens |
| --- | --- | ---: | ---: | ---: | ---: |
| A · Full | 11, 11, 11 | 11 | 260,173 | 16,589 | 3,437 |
| B · Domain only | 11, 11, 11 | 11 | 165,146 | 6,691 | 3,034 |
| C · Minimal | 11, 11, 11 | 11 | 202,849 | 15,030 | 2,691 |

A used 28% more median input than C. B used 19% less median input but produced more median output and did not improve the score. These are session totals, including repeated messages, tool output, and cached context. They are not peak context sizes or a cost estimate. With three replicates and no variation in scores, the input difference for B is an observation, not a causal efficiency claim. A did change the observed workflow: all three workers ran failing regressions before the fix and added a local scaling check. No B or C transcript recorded either step. Every condition still passed the same independent stress tests.

| Replicate | Blind artifact ID | Automated | Judge | Input tokens | Cached input tokens |
| --- | --- | ---: | ---: | ---: | ---: |
| A1 | `7b1b652a0d38f5bd` | 8 | 3 | 223,300 | 207,744 |
| A2 | `fb7c03d0314dfdb4` | 8 | 3 | 327,696 | 310,400 |
| A3 | `0b6e25ffb8c1e1f4` | 8 | 3 | 260,173 | 243,584 |
| B1 | `09bbb4af5eda25d1` | 8 | 3 | 186,275 | 179,584 |
| B2 | `32c1f6de050f83df` | 8 | 3 | 137,649 | 131,456 |
| B3 | `185e91b117988932` | 8 | 3 | 165,146 | 149,888 |
| C1 | `8c016753fd7641a5` | 8 | 3 | 208,266 | 192,000 |
| C2 | `9e844a636a679fef` | 8 | 3 | 183,478 | 168,448 |
| C3 | `9f8b230f80a0d389` | 8 | 3 | 202,849 | 195,712 |

## Exposure and leak audit

- The nine snapshots had matching non-treatment Git manifests, one clean commit, no remote, and no source history. The nine rollouts had distinct session IDs and isolated homes. Each startup transcript contained the exact assigned root, including the crate paragraph only in B. A advertised the guide path and 16 skill names, descriptions, and paths. No guide or skill body was injected at startup.
- All three A sessions opened the bodies of `docs/coding-guidelines.md`, `focused-testing`, and `principle-fix-root-causes`. C2 reopened its own `AGENTS.md`. Startup text and filename-only searches did not count as opens. No worker opened the body of a shared user or operator document.
- The 14 unopened skill bodies were `architect`, `blast-radius`, `code-review`, `figure-it-out`, `github-cli`, `in-your-own-words`, `interrogate`, `principle-laziness-protocol`, `principle-redesign-from-first-principles`, `reflect`, `review-model-catalog`, `technical-writing`, `unslop`, and `why`.
- Worker tool calls and outputs showed no reads from another treatment, the source checkout, other sessions, or grading inputs. Seatbelt denied local cross-trial reads and writes in preflight; it did not air-gap the model client. No worker tool call used the network. Every judge packet contained one decoder diff without Git blob IDs or treatment metadata, plus built-artifact test output. The judges used no tools. The report attaches condition labels after scoring.

## Enforcement and verification

The [inventory](refresh-inventory.md) records each claim's class and the limits of enforcement. The new CI Clippy pass bans `unwrap()` on production library and binary targets without changing tests. Workspace Clippy denies direct access through the three `PoisonError` extraction methods. The macOS FFI crate now requires public API docs, `# Errors` sections, and `SAFETY:` comments on unsafe blocks. Its two fallible APIs document their real failure modes. Formatting, doctests, other existing Clippy rules, and the blanket-suppression check remain executable. The guide's general no-panic rule is not fully enforced: existing `expect()` and implicit panic paths remain outside the new `unwrap()` check.

No scored implementation failure recurred. The recurring runner failure was zsh trying to put heredoc files under `/tmp` despite `TMPDIR` being set. All nine workers encountered it and recovered. The runner now sets `TMPPREFIX` within each trial and preflight checks a real heredoc and scratch write under Seatbelt. The preflight failed on the old shell setup and passed with the fix. The trial setup also disables `xcrun` caching to avoid writing SDK lookup caches outside scratch. Neither workaround changes the task prompt.

Local checks passed: format, both CI Clippy invocations, workspace build, 1,083 workspace tests with 7 ignored, 27 packaging tests, and offline ablation preflight. Negative Clippy controls rejected all three poison-access methods and a production `unwrap()`. A control that handled the error without touching the poisoned state compiled.

## Reproduce and interpret

The measured run used Codex CLI 0.172.0 on macOS, the worker and judge models in the [preregistration](refresh-protocol.md), and the runner at `b93d938`. Run `python3 tools/context-ablation/run.py --preflight-only` for the offline baseline, snapshot, and sandbox checks. Omit the flag for fresh model trials with authenticated Codex. The original judge packets, worker rollouts, and machine scorecard are local under `$TMPDIR/cupel-context-ablation-mqi9ujr8`; they are not checked in.

This is one real implementation task, not a release, review, security, or catalog-maintenance evaluation. The tied ceiling means none of the larger tested sets earned retention under the registered rule. It does not establish that each removed file is useless in other tasks, or that removing the last root instruction would be safe. There was no zero-root condition.
