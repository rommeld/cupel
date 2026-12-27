# Freihaendig release review

Keep stock Cupel as the default while Phase 2 runs. Use its Bash tool for shell work and keep `freihaendig` opt-in for experiments. The `freihaendig` profile exposes one stateless tool named `code`. Bash-only mode is a benchmark control, not a user profile. The release decision on the Phase 3 additions is pending.

## Phase 1: retain stock as the control

[DEN-180's first matched screen](https://linear.app/cupel-coding/issue/DEN-180/freihaendig-run-the-bash-only-comparison-and-choose-a-baseline#comment-9f71d891) compared stock, descriptive with direct tools, and Bash-only. It did not include `freihaendig`. The recovered Phase 1 artifacts contain 78 of 240 planned trials. The scorer verified 77 results and rejected none for provenance. The incomplete matrix did not select a winner. Phase 2 retains stock with the resource meter off as the predeclared control.

## Phase 2: first matched block

The first three trials in the 120-trial run used `codex/gpt-6.2-sol` on one tested edit in a protected Linux x86-64 VM. The meter was off in all three trials. Each result passed the file verifier and provenance checks. The Codex subscription reports tokens, not billed spend.

| Profile | Reported tokens | Model requests | Elapsed |
| --- | ---: | ---: | ---: |
| Stock | 10,019 | 4 | 126.8 s |
| Bash-only | 4,470 | 5 | 134.1 s |
| `freihaendig` | 2,856 | 4 | 127.1 s |

Bash-only recovered from one tool error. The `freihaendig` trial performed three host operations: one read, one patch, and one Bash command. It used 36% fewer tokens than Bash-only in this block. One block does not establish a win or satisfy [DEN-185](https://linear.app/cupel-coding/issue/DEN-185).

The run pins [revision `f4dff93`](https://github.com/rommeld/cupel/commit/f4dff934be608c13bf40bbebeeb63d6a7cedd7a6) and environment manifest SHA-256 `c52abc2321260bd7f126a90d5bc29b4de727e9db440cf9fce98cd2d80296e540`. This block did not test protected MCP or cancellation after a write. See [PR #414](https://github.com/rommeld/cupel/pull/414) for the earlier local checks.

## What stays out while Phase 2 runs

| Work | Interim decision | Evidence needed to proceed |
| --- | --- | --- |
| [DEN-186: Script-controlled history](https://linear.app/cupel-coding/issue/DEN-186) | Keep existing Refold. | Show better evidence recovery on long tasks than Refold alone. Include prompt size, cache rebuilds, checkpoints, and recovery after resume. |
| [DEN-187: Stored program values](https://linear.app/cupel-coding/issue/DEN-187) | Keep scripts stateless. | Show that reuse beats recomputation on repeated filtering without using stale source data or leaking data across sessions or checkouts. |
| [DEN-188: Task budgets](https://linear.app/cupel-coding/issue/DEN-188) | Keep the Freihaendig budget flags out. | Verify host deadline enforcement under retries, checkpoints, and running jobs. Distinguish provider-enforced spending ceilings from estimates. |

Stock remains preferable when you need direct tools or remote MCP writes. To try the existing stateless profile, start Cupel or `cupel-acp` with `--freihaendig`. The profile requires the pinned Monty worker beside the executable and retains no script variables between calls. Scripted MCP reads require a grant and a current catalog revision. Skill actions remain subject to the existing skill policy. The profile adds no task-wide time or spending cap. To return to stock, exit and start a fresh session without `--freihaendig`. The Bash-only comparison flag is for fresh sessions in the protected benchmark installation.

## What clears the gate

Use the [Phase 2 scorer](bench.py) to compare `freihaendig` with both stock and Bash-only. Keep the meter off and match tasks, permissions, model effort, and budgets. The rule requires complete paired results against both controls. The lower 95% confidence bound must reach 10% for savings and −5 percentage points for the difference in verified success rate. Report by model and task length. Report billed spend only when available, and separate model requests from host operations.

If Phase 2 passes, compare one addition at a time with stateless `freihaendig` before testing combinations. Report verified success, cost per verified solution, elapsed time, and failures with uncertainty. Check prompt size, permission denials, cancellation, stale reads, recovery after partial writes, and session isolation in the plain CLI, TUI, and ACP. No such comparisons or cross-frontend checks were run for this decision.
