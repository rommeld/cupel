---
name: code-review
description: Review code changes using Google's code-health standard. Use when asked to review a pull request, merge request, commit, patch, or working-tree diff, or to decide whether a change is ready to merge.
---

# Google code review

Recommend approval when the change clearly improves the codebase overall. Minor polish can remain open. Request changes when the patch would leave the system worse or when the feature conflicts with the project's agreed scope.

## Read the change in context

1. Establish the intended behavior from the request and the project's documented contracts. Read the changed lines in scope, then follow affected callers and tests far enough to understand the consequences.
2. Trace a representative use case and the failure paths the change touches. Check whether the design fits the surrounding code and whether its complexity serves a current requirement.
3. For a plausible regression, identify the assertion that would catch it. Give existing coverage credit. If a meaningful gap remains, ask for a focused check where the failure is observable.

## Decide what needs to change

- Ground each required change in a reachable failure, a violated project rule, or a concrete maintenance cost. Use measurements to settle empirical disagreements when available. If a missing fact could change the verdict, ask for it directly.
- Apply the project's written style rules. Where they are silent, follow a healthy local convention. When several designs meet the same constraints equally well, accept the author's choice.
- Keep the usual standard under routine deadline pressure. In a genuine emergency, verify that the patch resolves the immediate harm and call for a fuller review afterward.

## Write the review

Lead with the most consequential finding. Identify its location, the condition that triggers it, the effect, and the outcome a fix should preserve. Give the author room to choose the implementation. Mark optional polish with `Nit:` and educational observations with `FYI:`.

> **Required** · `sync.py:48` — A timeout now returns an empty list. The caller treats that as a successful refresh and clears the saved entries. Preserve the last successful result when a refresh fails.

Finish with **Approve** or **Request changes** and a short reason. If a material question prevents either recommendation, state exactly what needs clarification. If disagreement persists, suggest a direct discussion, involve a maintainer if needed, and record the decision with the change.

Adapted from Google Engineering Practices under [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/). [The Standard of Code Review](https://google.github.io/eng-practices/review/reviewer/standard.html) · [What to Look For](https://google.github.io/eng-practices/review/reviewer/looking-for.html) · [Review Comments](https://google.github.io/eng-practices/review/reviewer/comments.html) · [Emergencies](https://google.github.io/eng-practices/review/emergencies.html)