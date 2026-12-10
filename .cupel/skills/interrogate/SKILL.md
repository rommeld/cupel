---
name: interrogate
description: "Use for \"interrogate\", \"adversarial review\", \"challenge this\", \"stress test this code\", \"find blind spots\", \"tear this apart\", or \"iterate\". Report only problems you can demonstrate by running a check."
---

# Interrogate

Try to break the change or design. Report only verified findings. Do not apply fixes.

## Frame

The scope is what the user names. Otherwise it is the branch diff from its merge base with the base branch, through the working tree. State the intent with the **in-your-own-words** skill, from the user's message, the commits, and the PR description. Ask the user when the intent is unclear.

## Test the change

Prove each finding with a run against the real code, such as a failing test, a repro script, or command output that shows the wrong behavior. For a design or plan, run a prototype or test an assumption against the current tree. Keep repros in a separate worktree. Leave out anything you did not run.

## Verify

Verify each finding. Keep a finding when the output shows the failure and the failure breaks the intent. Drop the rest. Merge findings that share a root cause.

## Output

- **Intent**: the restatement.
- **Findings**: for each verified finding, give a title, the exact command, the actual and expected output, and how the failure breaks the intent. Say "no verified findings" when none survive.
- **Dropped**: give the count of dropped findings and why they were dropped.
