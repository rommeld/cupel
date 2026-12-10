---
name: figure-it-out
description: "Design an auditable playbook when no narrower one fits: a large migration, an ambitious multi-part change, or work a human reviews after stepping away. Scales rigor to the task, runs a hypothesis loop, and logs decisions. Use for 'figure it out'."
---

# Figure it out

When the task matches no playbook, design one. The deliverable before any code is the workflow itself: a sequence of phases that scales rigor to the task, runs the scientific method, and leaves a decision trail a human can audit after stepping away.

## Start

Start a checklist with the phases below.

## Phase A: Frame

Ground first, then commit. Don't start the run until you can state:

- An observable pass or fail condition that defines when the work is done.
- Scope, quantified: rough units and effort, plus the blockers grounding surfaced.
- The rigor level, biased high. One-way doors and high blast radius get more. Reversible low-stakes steps get less. Rigor is gates and artifacts, not "try harder".

Present the framing and tradeoffs before committing to a long run. Proceed with reversible work, but plan a checkpoint for a multi-hour run.

## Phase B: Design the workflow

Split the work into units that can land independently. Start with the riskiest unknown. Set up verification before implementing features.

- Build the verification harness before the work, with the baseline captured from the pre-change state, so the check reads as "old value vs new value".
- Use the **architect** skill for design decisions that are hard to reverse. Skip it for mechanical work or a settled design.
- Write the designed phase list down. That list is what the human reviews.

Add the steps to the checklist under Phase C. Follow the Phase C loop for each step, and update the Phase D log as you go.

## Phase C: Run the loop

Each unit is an experiment. State the hypothesis, make the smallest change, and check its effect on the real artifact. Keep the change if it advances the goal. Otherwise, revert it. Verify each unit before starting the next.

- Verify by inspecting the artifact, never a self-report. When something passes too easily, suspect the observation method before the system.
- If a check is wrong, fix it in its own change rather than bypassing it.
- A verdict is VERIFIED, NOT VERIFIED, or INCONCLUSIVE. Inconclusive is not a pass. Don't hide a negative.

## Phase D: Keep the audit trail

Record each unit's hypothesis, the check you ran, its result, and whether you kept or reverted the change. Commit the log when reviewers need it to understand the decisions in the PR.

## Phase E: Verify and hand back

Verify the Phase A pass condition on the real product. Turn recurring corrections into automated checks.

**Reply:** the playbook you designed, the rigor level and why, the decision-trail path, what's verified against the predicate, and what's still open.
