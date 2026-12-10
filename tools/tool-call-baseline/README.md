# Avoidable tool calls: historical baseline

An avoidable call is one the assistant did not need given the information it
already had. A failing tool result is not enough to label a call avoidable. A
test that finds a bug did useful work. This baseline measures one observable
pattern: repeated short polls of a running job.

## Historical sample

The audit included 405 local Cupel session files, including archived sessions.
It excluded the session that started the audit and records at or after its
start time.

| Measure | Count |
| --- | ---: |
| Tool-call attempts | 24,337 |
| Calls with a unique, matching result | 23,620 |
| Attempts with ambiguous IDs | 51 |
| Attempts without a matching result | 666 |
| Rapid repeat polls | 273 |
| Sessions with rapid repeat polls | 54 |

The rate was **11.558 repeat polls per 1,000 paired calls**. Of the 273
flagged calls, 170 were `wait` calls, 58 were `status` calls, and 45 were
`output` calls. A spot check of one flagged call in each of 12 seeded random
sessions found 10 checks for completion of a test, build, or CI command. The
other two did not have enough evidence to label their intent. This sample
checks the pattern, not the overall avoidable-call rate.

The counter flags a second or later `status`, `output`, or `wait` of at most
1 second on the same job. The previous call must have returned `running`.
Both calls must be alone in their assistant response, with no tool call or
user message between them. The next call must start within 5 seconds of the
last result and within 30 seconds of the first call in the chain. Thirty
seconds is the default `jobs wait` window. The counter does not flag the first
poll or normal follow-ups after a full wait. A deliberate request for repeated
progress snapshots can still match the rule.

Reproduce the historical count locally. The script prints only aggregates. It
does not upload transcripts or print session identifiers or content.

```sh
	python3 tools/tool-call-baseline/measure.py --before-ms 1796909805403 "$HOME/.cupel/sessions"
	python3 -B -m unittest discover -s tools/tool-call-baseline
```

## Change and verification

The tool description and system prompt now recommend omitting `wait_ms` when
the assistant needs completion. A short wait that returns a running job
gives the same advice. The regression test failed before the
change. It verifies that the advice does not discard the progress snapshot,
and that the final result still reports the original command's deadline.
The change does not block calls or change wait durations. The `status` and
`output` results stay unchanged.

The 100× goal is roughly **0.116 repeat polls per 1,000 paired calls** for this
pattern. A before-and-after model run is still needed. Run both builds on the
same tasks with fresh sessions, matched models, and matched settings. Include
tasks that need only completion and controls that need early output or a
readiness check. Compare flagged calls and all job-check calls per task to
catch shifts to slightly longer polls. Require the same task completion and
correct handling of the controls. Report incomplete transcripts separately.
Treat sessions as the sampling unit for uncertainty. Zero flagged calls in a
small run do not establish 100×, and this counter cannot establish the rate
for other kinds of avoidable calls.
