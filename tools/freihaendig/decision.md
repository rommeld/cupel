# Release decision: prefer Bash to stateful Freihaendig

Keep stock Cupel as the default. Prefer its Bash tool for shell-native work rather than adding state to the `code` profile. Keep the existing stateless `--freihaendig` profile opt-in for experiments. Do not ship Bash-only mode as a user profile. This is a release decision, not a measured Bash-only win over stateless `code`.

## What the comparison showed

[DEN-180's first matched screen](https://linear.app/cupel-coding/issue/DEN-180/freihaendig-run-the-bash-only-comparison-and-choose-a-baseline#comment-9f71d891) covered one tested edit on `codex/gpt-6.2-sol` with the resource meter off. Stock, descriptive with direct tools, and Bash-only all verified the edit in four requests. They used 9,382, 8,850, and 3,629 reported tokens, respectively. Bash-only recovered from one tool error. The screen did not include `code`. One block cannot establish uncertainty, performance on longer tasks, or billed cost per verified solution.

[PR #414](https://github.com/rommeld/cupel/pull/414) recorded passing local Monty, mock-provider, MCP grant, and scorer checks. It did not verify the live Phase 2 comparison, MCP through the protected worker, or cancellation after a write. [DEN-185](https://linear.app/cupel-coding/issue/DEN-185) is marked Done, but has no published recommendation to proceed.

## What stays out of the release

| Work | Decision | Evidence needed to reconsider |
| --- | --- | --- |
| [DEN-186: Script-controlled history](https://linear.app/cupel-coding/issue/DEN-186) | Do not implement. Keep existing Refold. | Show better evidence recovery on long tasks than Refold alone. Include prompt size, cache rebuilds, checkpoints, and recovery after resume. |
| [DEN-187: Stored program values](https://linear.app/cupel-coding/issue/DEN-187) | Do not implement. Keep scripts stateless. | Show that reuse beats recomputation on repeated filtering without using stale source data or leaking data across sessions or checkouts. |
| [DEN-188: Task budgets](https://linear.app/cupel-coding/issue/DEN-188) | Do not implement these Freihaendig flags. | Verify host deadline enforcement under retries, checkpoints, and running jobs. Distinguish provider-enforced spending ceilings from estimates. |

Stock remains preferable when you need direct tools or remote MCP writes. To try the existing stateless profile, start Cupel or `cupel-acp` with `--freihaendig`. The profile requires the pinned Monty worker beside the executable and retains no script variables between calls. Scripted MCP reads require a grant and a current catalog revision. Skill actions remain subject to the existing skill policy. The profile adds no task-wide time or spending cap. To return to stock, exit and start a fresh session without `--freihaendig`. The Bash-only comparison flag is for fresh sessions in the protected benchmark installation.

## When to reopen the decision

Use the [Phase 2 scorer](bench.py) to compare stateless `code` with both stock and Bash-only. Keep the meter off and match tasks, permissions, model effort, and budgets. The rule requires complete paired results against both controls. The lower 95% confidence bound must reach 10% for savings and −5 percentage points for the difference in verified success rate. Report by model and task length. Report billed spend only when available, and separate model requests from host operations.

If Phase 2 passes, compare one addition at a time with stateless `code` before testing combinations. Report verified success, cost per verified solution, elapsed time, and failures with uncertainty. Check prompt size, permission denials, cancellation, stale reads, recovery after partial writes, and session isolation in the plain CLI, TUI, and ACP. No such comparisons or cross-frontend checks were run for this decision.
