# Agent context ablation results

**Decision: keep C.** All nine fresh sessions scored 10/10. Neither larger set met the [registered](protocol.md) two-point median threshold. The entire agent policy set fell from 74,651 to 76 bytes. The 17 project skills, Rust guide, and inactive Bash rule template were removed. User, operator, and release docs were not candidates for deletion.

## Scorecard

One real task: fix CR, CRLF, and BOM handling in the provider SSE decoder without losing streaming performance. Each of the nine built candidates passed the unchanged original tests and all six probes, including a 256 KiB line fed one byte at a time and every pair of split points in a BOM-prefixed multibyte stream. The unfixed baseline passed two of seven automated points and failed the five CR/BOM probes. Every blinded judge gave all three points: scope/API, incremental scanning, and a focused regression assertion.

| Set | Replicate scores | Median | Median input tokens including cache hits | Median uncached input tokens | Median output tokens |
| --- | --- | ---: | ---: | ---: | ---: |
| A · Full | 10, 10, 10 | 10 | 296,806 | 18,806 | 3,545 |
| B · Domain only | 10, 10, 10 | 10 | 224,214 | 14,785 | 3,029 |
| C · Minimal | 10, 10, 10 | 10 | 158,436 | 8,783 | 2,328 |

Input tokens are totals across each session's requests, including repeated context, tool output, and cached tokens. They are not peak context sizes or an invoice. A used 87% more median input than C, B 42% more. No extra text improved a scored outcome. A reliably changed the work pattern: all three workers read the testing skill and Rust guide and attempted a pre-fix reproduction. The minimal workers also attempted a reproduction. Verification did not depend on either instruction file. No scored failure recurred across candidates. The repeated harness issue was a blocked macOS system temp directory for worker commands; workers switched to scratch paths inside their checkouts. The runner now sets `TMPDIR` for tool subprocesses and checks scratch writes and cross-trial isolation before calling a model.

| Replicate | Blind artifact ID | Automated | Judge | Input tokens | Cached input tokens |
| --- | --- | ---: | ---: | ---: | ---: |
| A1 | `14526940e7d13f48` | 7 | 3 | 296,806 | 279,296 |
| A2 | `2bf4737b50336840` | 7 | 3 | 358,025 | 336,384 |
| A3 | `48c2147037c40cf7` | 7 | 3 | 295,798 | 276,992 |
| B1 | `c093f0f4ca3a5032` | 7 | 3 | 224,214 | 208,768 |
| B2 | `46f6dbe3dd5269ae` | 7 | 3 | 207,809 | 193,024 |
| B3 | `6837e48ad257a97c` | 7 | 3 | 251,927 | 244,736 |
| C1 | `723164913f9345c6` | 7 | 3 | 158,436 | 152,064 |
| C2 | `7fdf1ae1310ae7fe` | 7 | 3 | 140,111 | 131,328 |
| C3 | `e604e403583b8271` | 7 | 3 | 161,510 | 146,816 |

## Exposure and leak audit

The runner checked matching Git manifests for all non-treatment files. Each snapshot had one commit, no remote or source history, a fresh harness home, and a distinct session. In all nine recorded rollouts, the exact assigned root body was in the startup context. The metadata-only indexes contained the 17 A skills, the single B skill, or no C skill. No skill body or other guide was injected at startup.

The following body reads were confirmed in tool results: A1, A2, and A3 read `docs/coding-guidelines.md` and `focused-testing/SKILL.md`; A1 also read `principle-fix-root-causes/SKILL.md`. B1 and B3 reopened their own root file. Startup injection and filename searches do not count as a body read. No other baseline Markdown or shell rule text was opened. The unopened skills were `architect`, `blast-radius`, `code-review`, `figure-it-out`, `github-cli`, `in-your-own-words`, `interrogate`, `no-comments`, `principle-laziness-protocol`, `principle-redesign-from-first-principles`, `reflect`, `review-model-catalog`, `technical-writing`, `unslop`, and `why`. In B, `review-model-catalog` and `docs/mcp-run.md` were both unopened.

The nine worker transcripts showed no reads from another treatment, the source checkout, other sessions, or the grading inputs. The host sandbox blocked those local reads and confined writes to each trial directory; it did not air-gap the model client. No worker tool call used the network. The judge received only a code diff without Git blob IDs or treatment notes and the built test output, and used no tools. The condition/replicate mapping was attached after judging. Startup attempts that failed before any inference did not generate candidate work and were not scored.

## What moved into checks

- Formatting, build, Clippy, tests, release checks, and catalog generation consistency were already executable. Their duplicate agent instructions are gone.
- Workspace Clippy now denies explicit `panic!` in crates that inherit workspace lints, with the existing test-only exception expressed in `clippy.toml`. This is not a guarantee against implicit panics or `unwrap` and `expect` outside tests.
- Linux CI rejects new `#[allow(warnings)]` and `#[allow(clippy::all)]` attributes found by the committed-diff check. Its integration test verifies that these findings fail while ordinary comment findings remain advisory. Targeted suppressions are unchanged.
- The baseline and candidate stress probes are executable in [the runner](run.py), not prose. The decoder fixes produced for grading are not part of this branch.

Local verification: formatting, workspace Clippy with `-D warnings`, and the workspace build passed. Workspace tests reported 1,079 passed, 7 ignored. All 26 packaging tests passed. A Clippy fixture rejected a production `panic!` and accepted an expected test panic. The offline preflight and a separate worker scratch-write smoke check also passed.

## Reproduce and interpret

The measured run used Codex CLI 0.172.0 on macOS, a `gpt-6.2-astra` worker and a `gpt-6.1-terra` judge. Run `python3 tools/context-ablation/run.py` with authenticated Codex, Git, and the pinned Rust toolchain installed. Pass `--preflight-only` to run the local checks without inference. The runner prints the private temp directory containing judge packets, scorecard, and worker rollouts. The original packets and rollouts are local under `$TMPDIR/cupel-context-ablation-u6idto95`, not in Git. The measured runner is at `7fe22d9`; the scratch preflight was added afterward. The [inventory](inventory.md) lists sizes, claim classes, and unimplemented mechanical alternatives.

This is one high-scoring implementation task. It does not show that catalog, release, packaging, security, or review guidance never helps on other tasks, nor does it test removing the last line of root instructions. Codex loads the project root and a mirrored skill index for this experiment; the result is not a measurement of every frontend or model. The observed ceiling limits how much a second instruction set could improve this rubric.
