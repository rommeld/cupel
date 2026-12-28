# Changelog

Notable user-facing changes by release.

## [Unreleased]

## [v0.63.1] - 2026-12-28

- Monty scripts can return tuples, including nested and empty tuples, as JSON arrays. Unsupported results now report why they cannot be converted instead of claiming they exceeded a JSON limit.
- The terminal UI shows theme-aware summaries for reads, searches, edits, commands, and failures without boxing each action. Press `F6` to browse recent activity without losing your draft, or `Esc` to return to it.
- Terminal action summaries show the recorded failure for the correct command, preserve errors when expanding older jobs, and indicate where to find a background job's ID.

- Fix command diagnostics in terminal action summaries
- Remove frames from terminal action summaries
- Serialize Monty tuple results as arrays and distinguish unsupported values from JSON limits
- Show theme-aware action cards and add optional F6 activity navigation in the TUI
- Bump jsonschema from 0.65.0 to 0.67.0
- Bump anyhow from 1.0.104 to 1.0.105
- Bump aws-smithy-runtime-api from 1.23.0 to 1.23.1
- Bump tracing from 0.1.44 to 0.1.45
- Bump serde from 1.0.229 to 1.0.230
- Bump taiki-e/install-action from 2.91.3 to 2.91.8

## [v0.63.0] - 2026-12-27

- The OpenRouter catalog adds `moonshotai/kimi-k3.2-flash` and updates prices and token limits.
- The Fireworks catalog updates model context windows.
- Cupel removed `ricursiveai/ripple-65b-preview` because its OpenRouter endpoint does not advertise tool calling. If you saved that model ID, switch to a model that supports tools, such as `moonshotai/kimi-k3.2-flash`.

- Run `/mcp add` for guided HTTPS setup or `/mcp add-local` for a trusted command. Choose Read only, Read & write, or Custom and where to enable the server. Cupel lists tools after connecting. Use `/mcp permissions <id>` to change access later, or `cupel mcp list` to check project defaults offline. `/plugin` still works.

- Keep code previews compact and surface command status before output
- Guide MCP connection, discover tools and enforce permission presets
- Simplify MCP setup with a searchable server manager and offline CLI listing
- Clarify Cupel setup and document how to run the Monty tests
- Gate terminal output, tool schemas, cache billing and previously skipped regression suites
- Remove seven public methods with no in-tree callers
- Restrict 98 unreachable pub declarations to their crate or parent module
- Support approved hosted MCP calls in Freihaendig
- Give scripted MCP reads a separate deadline and safer result guidance
- Limit dict hints to host calls and hide native approval in code discovery
- Clarify Freihaendig host calls and report actionable Monty type errors
- Update the Rust toolchain to 1.101.0
- Install Cupel and its pinned Monty worker together from source
- Verify Monty before inference and document the pinned source install
- Default cupel to Freihaendig and make direct tools explicit
- Name the benchmark profile freihaendig
- Record the first live Freihaendig Phase 2 comparison
- Record the decision to prefer Bash over stateful Freihaendig
- Stage the pinned Monty worker beside the test binary in CI
- Preserve command outcomes and Freihaendig session settings
- Isolate scripted MCP requests and preserve tool audit evidence
- Add the opt-in Freihaendig code profile
- Support Codex subscription benchmark trials and token scoring
- Keep tool rejections in benchmark scores and verify run provenance
- Protect trajectory privacy and validate benchmark trials
- Add the Freihaendig benchmark variants and offline scorer
- Recover unsent input when Codex or Bedrock rejects a request locally
- Recover input rejected by provider setup and continue queued follow-ups
- Keep queued input recoverable until provider dispatch
- Let users steer the next request without interrupting the reply
- Add Kimi K3.2 Flash and refresh OpenRouter and Fireworks metadata

## [v0.62.2] - 2026-12-25

- The catalog adds Hy4.1 Flash on OpenRouter, Qwen4 Max on Fireworks, Claude Sonnet 5.6 in the US and India on Bedrock, and Claude Opus 5.6 in the US on Bedrock.
- The catalog source now records Google's 65,536-token synchronous output limit for Gemini 4 Carbon. Cupel keeps its existing long-decode support.
- OpenRouter no longer serves `thinkingmachines/inkling-small`. Switch saved selections to `thinkingmachines/inkling-2-small`.

- Refresh the OpenRouter, Google, Bedrock, and Fireworks catalog
- Check rendered terminal cells in the startup probe
- Remove the native Linear bridge from Cupel
- Add a private Linear agent bridge and isolated ACP workers
- Wait for plugin results in the event filter approval test
- Preserve prompt hooks and keep MCP reload responsive
- Let the TUI accept input during startup discovery

## [v0.62.1] - 2026-12-22

- The TUI shows retry timing without printing provider connection errors for failed attempts. If the run ends because the connection failed, the TUI shows one message. Full details remain available through `RUST_LOG`.
- GPT-6.3 Astra and GPT-6.2 Sol on Codex now plan for 872,000 tokens. GPT-6.3 Astra on the direct OpenAI API now plans for 922,000 input tokens. Direct OpenAI long-context pricing still applies to the whole request above 272,000 input tokens.
- The built-in catalog adds Claude Sonnet 5.6 and Opus 5.6 on Bedrock, DeepSeek V4.1 Flash 1214 on Fireworks, and Nex-IC on OpenRouter.
- The OpenRouter DeepSeek V4.1 Flash 1214 entry uses the published base prices and a 393,216-token output limit. Peak rates still vary by time.

- Document the context window and retry changes
- Keep provider transport errors out of the TUI transcript
- Raise Astra and Sol context windows
- Refresh the Bedrock, Fireworks, and OpenRouter catalog
- changelog: refresh unreleased (#403)

## [v0.62.0] - 2026-12-21

- Use `/model` to select Claude Sonnet 5.6 or Opus 5.6 on Anthropic and OpenRouter. Opus 5.6 on Anthropic requires 30-day data retention unless your organization has an eligible zero-retention arrangement.
- The OpenRouter catalog adds SubQ Savant 1.5 and free INTELLECT-4. It also updates the Gemini Flash Latest output limit for Gemini Helium and refreshes price estimates.
- OpenRouter no longer serves `meta/muse-spark-1.3-contributor`. Switch saved selections to the paid `meta/muse-spark-1.3` route.
- The built-in catalog adds Gemini Helium on Google and OpenRouter, and paid INTELLECT-4 on OpenRouter.

- Add Claude 5.6 and refresh the OpenRouter catalog (#402)
- Test the default HTTP MCP discovery limit
- Fix discovery for large Linear MCP catalogs
- Add Gemini Helium and INTELLECT-4 to the catalog
- Run dependency checks for cargo-deny policy changes
- Avoid redundant CI verification and add staged Rust checks
- Bump aws-sdk-bedrockruntime from 1.158.0 to 1.160.0
- Bump jiff from 1.0.3 to 1.1.1
- Bump process-wrap from 11.0.0 to 11.1.0
- Bump hyper from 1.10.1 to 1.13.1
- Bump getrandom from 0.4.3 to 0.4.4
- Bump taiki-e/install-action from 2.90.19 to 2.91.3
- Keep the MCP OAuth listener open until the callback

## [v0.61.0] - 2026-12-19

- Use `--trajectory <path>` to export a headless run as Harbor-compatible ATIF v1.7 JSON. The export includes tool calls and results, even if the run ends with a handled error or `SIGTERM`.
- The terminal UI checks for input and redraws between batches of agent output. You can scroll or press **Escape** while output is queued.
- The OpenRouter catalog adds Mistral 5 Flash and Mistral 5 Nano. OpenRouter no longer serves `meta/muse-ember-1.1:free` or `inclusionai/ling-3.0-flash-vl`. Switch saved Muse Ember 1.1 selections to the paid `meta/muse-ember-1.1` route. There is no like-for-like replacement for the Ling video route in the built-in catalog.

- Document the changes for v0.61.0
- Export headless runs as ATIF trajectories (DEN-67)
- Compact assistant response metadata
- Bound TUI event drains under sustained output
- Add Mistral 5 models and retire unserved OpenRouter routes

## [v0.60.0] - 2026-12-15

- Cupel can combine related file searches and reads in one `explore` call. The tool runs read-only Python in Monty and returns the selected results.
- The terminal UI adds a welcome screen and highlights Markdown and code in the transcript. Submitted messages no longer have borders, and the footer shows usage again.
- Stalled model calls now time out. Cupel stops reading a stream once the provider reports completion and skips pending tool calls when you cancel a turn.

- adjust code rendering
- update model catalog
- Document the changes for v0.60.0
- Add and benchmark read-only workspace exploration with Monty (DEN-65)
- Remove borders from TUI transcript messages
- Fill question and answer frames and highlight Markdown and code
- Time out stalled model calls and stop reading at terminal events
- Restore TUI footer usage and frame prompts and answers
- Add a welcome screen, frame the prompt, and simplify the TUI footer
- Use a shell prompt across themes and keep Cupel’s background transparent
- Remove redundant catalog and TUI tests and a preview self-comparison
- Refine Cupel's terminal theme and improve selection contrast
- Unify turn completion and tool results across cancellation
- give the TUI a modern look and feel

## [v0.59.0] - 2026-12-14

- Use `/plugin` to [subscribe to MCP events](https://cupel.si/documentation/plugins.html#mcp-event-notifications). Choose notifications or automatic turns while Cupel is open. A separate worker can receive signed webhooks and summarize events with the terminal closed.

- Link the MCP Events guide and announce subscriptions in the changelog
- Resume stdio polling after disconnects and accept events without replay cursors
- Merge branch 'main'
- Bump grep-searcher from 0.1.17 to 0.1.18
- Bump ra-ap-rustc_lexer from 0.186.0 to 0.189.0
- Bump jsonschema from 0.64.1 to 0.65.0
- Bump agent-client-protocol from 5.6.1 to 5.8.0
- Bump aws-config from 1.13.4 to 1.14.0
- Bump taiki-e/install-action from 2.90.16 to 2.90.19
- Keep unsummarized history and prioritize large saved turns during compaction
- Keep MCP review and turn fields private and box the TUI review result
- Fix webhook recovery and schedule event turns fairly with session hooks
- Add MCP push streams, approved event turns and signed webhook delivery
- Fix MCP poll retry and saved subscription review
- Fix MCP event delivery and subscription review (DEN-30, DEN-31, DEN-32)
- Add opt-in MCP event discovery and local polling
- Fix MCP event delivery and subscription review (DEN-30, DEN-31, DEN-32)
- Keep README and CONTRIBUTING as the only project guides
- Keep README and CONTRIBUTING as the only project guides
- Add opt-in MCP event discovery and local polling
- Make the README the single user guide
- Make MCP Python arguments positional-only (DEN-55)
- Address MCP code-mode review findings
- Improve MCP code-mode discovery, diagnostics, and verification
- Honor scoped MCP read approvals in Python (DEN-58)
- Reject unresolved parent traversal in patches (DEN-61)
- Fix patch matching, mutation locks, and Bash truncation
- Use create_dir_all for MCP test fixtures
- Group remembered write approvals by target (DEN-42)
- Size broker pages using the actual cursor (DEN-41)
- Paginate MCP broker catalogs within the reply limit (DEN-41)
- Fall back to legacy MCP discovery on method not found (DEN-40)
- Recheck MCP broker policy at request admission (DEN-39)
- Allow hosted MCP reads for the current session (DEN-56)
- Verify each Apple architecture separately (DEN-38)
- Retire legacy required check aliases (DEN-48)
- Consolidate CI checks and release packaging (DEN-38, DEN-43 through DEN-48)

## [v0.58.1] - 2026-12-11

- Use `/model gpt-6.3-astra-persistent` for Persistent reasoning with an OpenAI API key or `/model codex/gpt-6.3-astra-persistent` for experimental support with a Codex subscription.

- Add experimental Persistent mode for GPT-6.3 Astra on Codex
- Fix ReFold checkpoint resume and accounting (DEN-37)
- Add opt-in Persistent mode for GPT-6.3 Astra

## [v0.58.0] - 2026-12-11

- Use `/model` to select GPT-6.3 Astra as `gpt-6.3-astra` with an OpenAI API key or `codex/gpt-6.3-astra` with a Codex subscription that has access. Provider defaults are unchanged.
- Update OpenRouter price estimates for `deepseek/deepseek-v4-pro-0813` and `tencent/hy4`.

- Add GPT-6.3 Astra to OpenAI and Codex
- Implement reversible context folding (DEN-37)
- Run CI on pushes to main
- Update rustls to 0.23.48
- Document hybrid TLS negotiation on public routes
- Remove redundant Bedrock comments
- Require HTTPS for remote provider inference
- Keep release metadata on tags and run CI for every PR
- Avoid release builds for verified bot syncs
- Run Clippy before tests on each CI runner
- Restore the required PR audit check name
- Gate CI on dependency security checks
- Show API key hints for failed model calls

## [v0.57.0] - 2026-12-11

- Press `Ctrl+F` to search the visible transcript without losing your draft or reading position. Press `Ctrl+End` to jump back to the latest output.
- Press `Ctrl+G` to edit the draft in `$VISUAL` or `$EDITOR` without sending it. The arrow keys move through wrapped drafts, and `Up` starts history browsing from an empty editor. Submitted prompts display inline code without changing what the agent receives.
- Tool output and failure reasons appear beside the tool call. Use `Ctrl+T` to switch between previews, one-line headers, and full output.
- The footer shows what `Enter` will do in the current context, such as send, queue, complete, or answer. Final answer text now matches its heading color.

- Document the latest TUI changes for v0.57.0
- Sync the workspace version after release publication
- Verify withheld MCP results carry only the safe failure reason
- Use the slice emptiness check for the prompt hint
- Edit prompt drafts in the configured terminal editor
- Show the failure reason beside a failed tool call
- Search the transcript without losing the draft or reading position
- Match final answer text to its heading color
- Show what Enter does in the TUI footer
- Skip full CI for published changelog syncs
- Show tool outcomes inline and improve prompt editing

## [v0.56.5] - 2026-12-10

- The OpenRouter catalog adds `meta/muse-ember-1.1:free` and updates price estimates for 11 models. OpenRouter no longer serves `particle-ai/particle-1:free` or `tencent/hy4-preview`. If you saved either route, switch to the paid `particle-ai/particle-1` or to `tencent/hy4`, respectively.

- Sync the changelog after a successful release
- Refresh the OpenRouter model catalog
- Preserve the jobs status JSON response
- Discourage rapid repeat polling of managed jobs
- Document crate boundaries and local checks for agents
- Pin the macOS test runner to macOS 26
- Remove broken skill references
- Restore the 16 project skills
- Prune restored guidance after the blinded ablation
- Enforce Rust contracts in Clippy and CI
- Preregister the restored guidance ablation

## [v0.56.4] - 2026-12-08

- Use `/provider xai` with `XAI_API_KEY` to select Grok 4.7. Grok 4.6, 4.5, 4.3, and both single-agent Grok 4.20 snapshots are also available through `/model`.
- OpenRouter adds `qwen/qwen4-35b-a3b` and refreshes prices and token limits for existing models. The free `baidu/ernie-5.5-flash-preview:free` route no longer has a serving endpoint. If you saved it, choose another model or switch to the paid `baidu/ernie-5.5-flash-preview` route.
- Update `serde_json` to 1.0.157 to resolve RUSTSEC-2026-0649 and RUSTSEC-2026-0650.

- clean up skills
- Allow shared project MCP defaults
- Group token counts in the xAI billing test
- Add direct xAI support for Grok models
- Run workspace tests with cargo-nextest in CI
- Run packaging tests alongside Rust checks
- Run Clippy and macOS release builds in parallel
- Update serde_json to 1.0.157
- Refresh the OpenRouter model catalog
- Bump http-body-util from 0.1.3 to 0.1.5
- Bump libc from 0.2.186 to 0.2.191
- Bump jsonschema from 0.63.2 to 0.64.1
- Bump sha2 from 0.11.2 to 0.11.3
- Bump aws-sdk-bedrockruntime from 1.156.0 to 1.158.0
- Enforce Rust guideline rules in CI
- Keep the Rust toolchain on stable 1.100.0
- update cargo build tooling, move to nightly

## [v0.56.3] - 2026-12-05

- Fix argument parsing in the protected release test
- Mark the approval decision as must-use
- Allow one-time MCP approval from any page
- Remember hosted MCP write approval per tool and project
- Remove the link to the missing code mode walkthrough
- describing how to add a MCP to cupel
- version bump

## [v0.56.2] - 2026-12-05

- The TUI renders complete backtick-fenced code blocks in submitted requests and displays all other request text literally.

- Bump the Cargo workspace to 0.56.2
- Restore the original project skills except no-comments
- Separate pull request checks from release automation
- Read the compact mutation dialog in the release smoke test
- Shrink the MCP mutation approval dialog
- Prune agent guidance after the blinded ablation
- Render only complete code fences in user requests
- Enforce explicit panic and blanket-lint policies in CI
- Allow path resolution without reading other trials
- Isolate trial reads and writes with macOS Seatbelt
- Fix quoting in the ablation task prompt
- Preregister the agent context ablation

## [v0.56.1] - 2026-12-04

- Gemini 4 Carbon is now the default for `/provider google`. Gemini 4 Argon stays selectable. Google starts routing direct Argon requests to Carbon on December 15, 2026. Cupel now estimates both models at the standard rate of $4 for input, $20 for output, and $0.20 for cached input per million tokens.
- OpenRouter adds `minimax/minimax-m4` and restores `particle-ai/particle-1:free`. If you saved `recursive/flint-v1.0:free`, `stepfun/step-5-preview`, or `upstage/solar-mini4`, switch to `recursive/flint-v1.1:free`, `stepfun/step-5`, or `upstage/solar-mini-4-5`, respectively.

- Refresh the Google and OpenRouter model catalog

## [v0.56.0] - 2026-12-03

- Record the 0.54.0 release in the workspace
- Support local MCP commands and hosted tool approvals
- Run CI and releases from main pull requests

## [v0.55.1] - 2026-12-03

- Ordinary Cupel sessions can submit MCP writes to a separate broker. The broker holds the upstream credentials and runs unattended under a policy that limits tools and arguments.

- Run required checks before merging pull requests
- Add an unattended MCP policy broker

## [v0.55.0] - 2026-12-03

- Run CI and releases after merging develop into main
- Check the protected musl target and preserve the macOS archive layout
- Check the rendered mutation review instead of terminal escape sequences
- Update changelogs on develop and release merges
- Install the protected host under /usr/lib and report failed isolation checks
- Verify protected writes and workspace isolation on Linux x86_64
- Return approved MCP writes and show write availability in the TUI
- Run protected TUI workspace tools under a separate Linux account
- Fix stdout pipe inheritance in plain shutdown tests
- feat(mcp): default URL registrations to OAuth
- Limit push CI to develop
- Run CI after merges into develop
- fix(catalog): refresh OpenRouter and GPT-6.2
- Document MCP registration, credentials, and mutation limits
- Add the cupel mcp add command
- Support MCP OAuth and bearer tokens without Apple Keychain
- Remove the /spinoff command
- skills: update code review skill derived from Google's code review guide
- Benchmark MCP code mode against direct tools
- Ship and verify versioned MCP worker bundles
- Bump aws-config from 1.13.3 to 1.13.4
- Bump sha2 from 0.11.1 to 0.11.2
- Bump ignore from 0.4.34 to 0.4.35
- Bump agent-client-protocol from 5.4.0 to 5.6.1
- Bump grep-regex from 0.1.14 to 0.1.15
- Document MCP plugin management and approval limits
- Add MCP plugin management to the TUI
- Load embedded MCP skills with user approval
- Avoid rescanning partial SSE lines
- Fix the Linux MCP credential lint
- Add gated MCP credential backends
- Fix MCP discovery after merging develop
- Probe MCP workspace isolation on macOS
- Report unsupported MCP authentication
- Require real Monty worker tests in CI
- Run approved MCP reads through Monty code mode
- Discover anonymous MCP catalogs at session startup
- Stop tracking four local design notes
- Add read-only MCP registry and scoped server selection
- Plan MCP implementation milestones and acceptance checks
- Specify the loaded MCP list above skills at startup
- Design persistent MCP logins and scoped plugin selection
- Document the MCP code mode design and release criteria

## [v0.54.0] - 2026-11-28

- Restore the Unix foreground Bash handler after the merge
- Resolve patch paths and render diffs off async workers
- Check grep ranking against a pinned set of queries
- Write Bash spill logs off the async worker
- Stream inline Bash progress and keep UTF-8 tail boundaries
- Share Unix supervision for foreground Bash and managed jobs
- Rank grep files across the full search
- Recognize more definitions and test paths in grep ranking
- Capture grep context in the search pass
- Stream text reads with bounded memory
- Replace patched files atomically and preserve move modes
- Validate Bash timeouts before spawning commands
- Preserve source indentation in fuzzy patches
- Validate Bash timeouts before spawning commands
- Preserve source indentation in fuzzy patches
- Reuse source observation IDs for retained revisions
- Reject unknown arguments to coding tools

## [v0.53.1] - 2026-11-28

- The TUI caches rendered transcript lines and batches terminal events to reduce typing and scrolling lag in long sessions.
- Markdown, `/usage`, the project trust dialog, and the question pane use more consistent theme colors. The `Answer` label stays bold magenta, and answer text uses the theme's body color.
- `/hot-reload` applies theme changes from `settings.json`. Resumed sessions show the `Answer` label on completed turns.
- The OpenRouter catalog adds the Gemini Pro Latest and Gemini Flash Latest aliases. The model picker scrolls past its first eight matches.
- Model presets still select the provider, model, and thinking level. Cupel ignores legacy preset `prompt` fields and removes them the next time it saves home settings. Put instructions that apply across presets in `AGENTS.md` or `CLAUDE.md`.

## [v0.53.0] - 2026-11-26

- Model presets still select the provider, model, and thinking level. Cupel keeps legacy preset `prompt` text in settings but no longer sends it to the model. Put instructions that apply across presets in `AGENTS.md` or `CLAUDE.md`.
- Cupel no longer checks the `disable` field in `SKILL.md`. Move the file out of the skill directories to hide it. A project skill still overrides a home skill with the same name.
- On Linux and macOS, Cupel tries to stop managed Bash descendants in other process groups within the same Unix session. `jobs stop` reports incomplete cleanup, and the retained result includes `cleanupError`.
- Bash commands that finish before returning a job ID keep normal foreground behavior. A pending `jobs wait` receives the final result even if Cupel has already evicted it from job history.
- The built-in catalog adds Inkling 2 Small on Fireworks, adds Solar Mini 4.5 and LingSante 3.1 Air VL, and drops routes without serving endpoints.
- Pull request checks report Rust comments at the correct line and warn on new `allow(warnings)` and `allow(clippy::all)` attributes. These warnings do not block merges.

## [v0.52.0] - 2026-11-23

- Use `jobs wait` to get a Bash job's status and output when it finishes or the wait expires. The default wait is 30 seconds, with a maximum of 60 seconds. Canceling the wait or letting it expire leaves the job running.
- On Unix, set `yield_after_ms` to get a job ID and recent output if a Bash command is still running after that many milliseconds. If it finishes sooner, Cupel returns the usual Bash result, including any error and a path to the full log if the output was truncated. Use `jobs wait` to get the final result. The original command timeout still applies.
- Cupel adds DaisyRose 27B and Inkling 2 Mini to its OpenRouter catalog. It adds seven Fireworks `-latest` model aliases for GLM, Qwen, Kimi, and MiniMax. Provider defaults are unchanged.
- The terminal interface shows loaded skills in a bulleted list and wraps long descriptions. The Arcade Light theme uses a cream background and orange accents.
- The README covers all built-in commands and providers. It also explains how to use skills, undo patch edits, run Git worktree sessions, and set up hooks.
- The pull request checks warn about new or rewritten Rust comments without blocking merges. Documentation comments do not count.
- Update `aws-config` to 1.13.3, `aws-sdk-bedrockruntime` to 1.156.0, and `agent-client-protocol` to 5.4.0.

## [v0.51.1] - 2026-11-22

- TUI: Browse prompt history with Up and Down, while preserving arrow-key navigation in autocomplete and question menus.
- Update `url` to resolve RUSTSEC-2026-0592.

## [v0.51.0] - 2026-11-21

- Cache project instructions and their linked local Markdown guides at startup. Load each skill and its guides on first use. `/new` and `/hot-reload` rebuild the cache, while `/clear` keeps it.
- TUI: Show enabled skill names and descriptions in a single `Loaded skills` notice.
- TUI: `/hot-reload` reloads configuration and resumes the latest saved session. If that session is already open or none is saved, Cupel reloads in place. Use `/hot-reload <prompt search>` to choose another session.
- TUI: Display the skill name beside the successful read that loaded it, using the Reasoning headline style. The label stays visible when tool output is collapsed and when the session is resumed.
- Set `disable: true` in a `SKILL.md` YAML header to omit that skill from the model's catalog. Omit the field or set it to `false` to keep the skill enabled. A disabled project skill also hides a same-named home skill. New sessions and TUI hot reload refresh the catalog without removing content already in the conversation.
- TUI: Highlight Reasoning headlines in green without changing the body text. Customize the headline with `palette.reasoning_header` (a `#rrggbb` color) in your theme JSON.
- TUI: Add Arcade Light to the theme examples.

## [v0.50.1] - 2026-11-20

- Add 10 OpenRouter models, including Gemini 4 Neon and GPT-6.2 Sol and Astra (standard and Pro). Fireworks and provider defaults are unchanged.

## [v0.50.0] - 2026-11-20

- On Unix, start background Bash commands and use the `jobs` tool to check their exit status, read recent output, or stop them. Jobs are tied to the session and stop on reload or exit.
- While jobs are running, Cupel blocks conflicting undo and spinoff operations and prevents another ACP session from prompting in the same directory.

## [v0.40.0] - 2026-11-20

- Add on-demand skills from `$CUPEL_HOME/skills/<skill>/SKILL.md` and `.cupel/skills/<skill>/SKILL.md`. Project skills override home skills with the same name. The agent loads instructions only when it uses a skill.
- TUI: Press `Esc` twice within 500 ms to clear an idle, unsent prompt without changing prompt history.
- TUI and plain mode: Use `/clear` between turns to clear displayed output without resetting the session or dropping conversation history.
- TUI: Wrap Markdown table cells without truncation and show rows as labeled records when the pane is too narrow for columns.
- Add Gemini 4 Neon to Google with `xhigh` thinking and long decode within its 1M-token window.

## [v0.39.0] - 2026-11-17

- Add GPT-6.2 Sol and Astra to OpenAI and OpenAI Codex with flat full-window pricing, plus ultrafast variants for the $500 subscription. Cost estimates use standard rates where ultrafast prices are unpublished.

## [v0.38.2] - 2026-11-16

- Add Qwen4 Max on OpenRouter with image input and adjustable reasoning effort.

## [v0.38.1] - 2026-11-15

- Update `quinn-udp` to 0.5.16 to resolve RUSTSEC-2026-0538.
- Update AWS SDK dependencies to remove unmaintained `pin-utils` (RUSTSEC-2026-0441).

## [v0.38.0] - 2026-11-13

- Support checkpointed Gemini 4 long decode with per-request usage pricing. Add Gemini 4 Hydrogen to Google and OpenRouter with `xhigh` thinking and provider-specific output limits.
- Expand Bedrock, Fireworks, and OpenRouter model coverage.
- Use retained context rather than billed usage for compaction, output budgets, and the TUI meter. Exclude failed turns from context estimates and summaries.
- Do not retry automatically once streamed output can no longer be replayed safely.
- Update `rustix` to 1.1.6 to resolve the extended-attribute unsoundness advisory.

## [v0.37.0] - 2026-11-11

- Add native Gemini streaming support, Gemini models, and Google API key setup.
- Improve patch safety with stale-source checks and reject aliased patch destinations.

## [v0.36.0] - 2026-11-09

- Fix how the TUI displays completed reasoning and preserve structured OpenRouter reasoning on replay.
- TUI: Show total agent working time, let users cycle tool output visibility without hiding diffs, and add draggable scrollbars to the prompt and usage views.
- Add Claude Fable 5.2 on Anthropic and OpenRouter; retire GPT-6 Sol from OpenAI and Codex.
- Update the ACP adapter to protocol SDK 5.

## [v0.35.2] - 2026-11-07

- TUI: Scroll with the mouse wheel while drag-selecting the transcript, and use `Ctrl+O` to copy without switching modes. Improve rendering of fenced code blocks.
- Fix undo conflict detection. Formatter and external edits no longer block valid patches; Cupel warns and disables undo when restoring changes would be unsafe.
- Undo history now expires when a session closes. Transcripts are preserved.
- Remove Homebrew installation support. Use `install.sh` or the TUI's `/update` instead.

## [v0.35.1] - 2026-11-06

- TUI: Use `Ctrl+Left`/`Right` or `Alt+Left`/`Right` to move by word, move vertically across wrapped lines, or click to position the prompt cursor.
- TUI: Use `Shift+Up` and `Shift+Down` to recall prompt history without losing the current draft.

## [v0.35.0] - 2026-11-06

- Add `/changes` and per-turn `/undo` in TUI and plain mode. Undo preserves existing user edits and refuses to overwrite newer file changes. Snapshots can survive resume and hot reload.
- Ask the agent to acknowledge mistakes directly and skip routine status updates.
- TUI: Give user prompts in the transcript padding and a distinct, theme-aware background.

## [v0.34.13] - 2026-11-06

- TUI: Click or drag the transcript scrollbar with mouse capture enabled. Large token counts use `M`, `B`, and `T` suffixes.
- TUI: Use `Shift+Enter` for newlines and `Ctrl+Enter` for steering.
- Remove the built-in `/review` command.

## [v0.34.12] - 2026-11-06

- TUI: Reasoning blocks are expanded by default. Click a block's header to toggle it, or press `Ctrl+R` to toggle all blocks.

## [v0.34.11] - 2026-11-06

- Remove helper agents, teams, delegation, and their settings and controls. Single-agent parallel tool execution remains supported.
- Refresh model metadata and expand provider coverage.
- TUI: Use compact token counts and show costs to three decimal places in the usage popup.
- Add `/exit` as an alias for `/quit`.

## [v0.34.10] - 2026-11-05

- Find and resume saved sessions by opening prompt rather than internal ID with `/sessions`, `/hot-reload`, and `--resume`.

## [v0.34.9] - 2026-11-04

- Add Particle-1 and GLM 5.3 FlashX Legal for OpenRouter, remove Laguna S 2.1, and refresh pricing, token limits, and reasoning options.

## [v0.34.8] - 2026-11-04

- Start collaboration services only when needed and preserve team history and usage when returning to solo mode.

## [v0.34.7] - 2026-11-01

- TUI: Use `Ctrl+Enter` for prompt newlines and `Alt+Enter` for agent steering.

## [v0.34.6] - 2026-10-31

- Show file paths, line ranges, search arguments, commands, and patch summaries for helper tool calls.

## [v0.34.5] - 2026-10-31

- Keep final answers below live team updates, identify helpers and models in the transcript, and toggle team updates with `Ctrl+B`.

## [v0.34.4] - 2026-10-31

- Add an implementer team agent and Developer-to-Reviewer handoffs. Allow standalone Markdown review reports when requested.
- Add example TUI themes.

## [v0.34.3] - 2026-10-30

- Limit what helpers share and keep background updates out of active tool exchanges.
- Preserve complete tool schemas in Anthropic requests.

## [v0.34.0] - 2026-10-28

- Configure helper agents and command mappings in trusted projects. Use `/agent` to call a helper or opt into a session team.
- Teams support delegation with shared budgets and cancellation, persistent discussions and private histories, changed-file reports, and per-agent spend.
- Preserve streamed answers when team updates arrive.

## [v0.33.13] - 2026-10-27

- Make GPT-6.1 Sol the default for OpenAI and Codex, and expand the Fireworks and OpenRouter catalogs.

## [v0.33.12] - 2026-10-27

- Add GPT-6.1 Terra for OpenAI and Codex.

## [v0.33.11] - 2026-10-27

- Correct the OpenRouter credential hint.

## [v0.33.10] - 2026-10-27

- Report agent status to terminals via OSC 7501.
- Support Anthropic and Bedrock gateways.

## [v0.33.8] - 2026-10-25

- Fix macOS universal release builds.

## [v0.33.7] - 2026-10-25

- Bundle `cupel-acp` in release archives and install it alongside `cupel` with `install.sh`. The TUI's `/update` still updates only `cupel`.

## [v0.33.6] - 2026-10-25

- Add a persistent ACP frontend over stdio, with examples for OpenHands and Zed.

## [v0.33.5] - 2026-10-24

- Aggregate model usage from saved sessions.

## [v0.33.4] - 2026-10-23

- Add Kimi K3.1 Pro on OpenRouter.

## [v0.33.3] - 2026-10-22

- Remove older GPT-5.x and Claude Sonnet 4.x entries from the built-in catalog.

## [v0.33.2] - 2026-10-22

- Add MiniMax M3.1 Flash on OpenRouter and DeepSeek V4.1 Flash on Fireworks.
- TUI: Show the model and reasoning effort above the prompt instead of in the footer.
- Update dependencies to fix TLS certificate handling.

## [v0.33.1] - 2026-10-21

- TUI: Give open questions a dedicated decision pane.

## [v0.33.0] - 2026-10-18

- Let the agent ask design questions and collect the user's answer above the prompt.
- Preserve tool results that cannot be reproduced during context compaction.

## [v0.32.1] - 2026-10-18

- Update DeepSeek V4.1 Flash on OpenRouter to the 1017 snapshot.

## [v0.32.0] - 2026-10-18

- TUI: Notify users once per launch when a newer release is available. Use `/update` to replace a binary installed with `install.sh` and restart into the new version.

## [v0.31.1] - 2026-10-17

- TUI: Load custom themes from JSON files.

## [v0.31.0] - 2026-10-16

- TUI: Highlight Markdown with colors from the active theme.
- Plan context for `codex/gpt-6.1-sol` using Codex's default 500k-token window.

## [v0.30.0] - 2026-10-16

- TUI: Switch color themes and keep the selected theme across sessions.

## [v0.29.3] - 2026-10-14

- Report the correct version in release binaries.
- Reject invalid session IDs passed to `--resume`.
- TUI: Remove titles and side borders from the prompt and transcript.

## [v0.29.2] - 2026-10-13

- Add Muse Wonder on OpenRouter.

## [v0.29.1] - 2026-10-13

- Add Gemini 4 Argon on OpenRouter and GPT-6.1 Sol Ultrafast on OpenAI and Codex.
- Use the lowest reasoning effort when `off` is selected for a model that cannot disable reasoning.
- TUI: Show agent activity, elapsed time, reasoning token counts, and the current version. Render reasoning as Markdown.

## [v0.27.0] - 2026-10-10

- Steer the agent while a run is active.
- Make Codex token refresh more reliable: adopt rotated tokens, retain valid tokens on refresh failures, and report rejected logins.
- Isolate invalid provider and preset settings, reject an invalid default preset, and warn about invalid model compatibility settings.
- Improve retry and context-overflow handling. Estimate context from resumed history until fresh usage is available.
- Redact API keys from `StreamOptions` debug output.

## [v0.26.0] - 2026-10-08

- Add GPT-6.1 Sol on OpenRouter and expand the catalog with MiMo V2.6, Ember-1, and Fireworks Inkling. Replace Anthropic Haiku 4.5 with Haiku 5.5.

## [v0.25.0] - 2026-10-06

- Use `/spinoff` to run parallel sessions in Git worktrees. Spinoffs survive restarts, warn about conflicts, and can be merged or dropped.
- Clean up plain-mode runs when the output pipe closes.
- TUI: Distinguish the planning context limit from the assumed context limit.

## [v0.24.0] - 2026-10-03

- Explain content-filter stops and preserve partial output and usage. Treat incomplete Anthropic and Bedrock streams as retryable errors.
- Reset usage limits after pruning or compaction and use the actual model window to set Ollama compaction thresholds.

## [v0.23.0] - 2026-10-02

- Require project trust before enabling project hooks. Sanitize transcript text before rendering.
- Honor the `off` reasoning setting on Bedrock and stop retrying permanent HTTP 4xx errors indefinitely.
- Make `/new` close the current session before starting another.
- Fix `apply_patch` when a patch edits and renames a file. Defer compaction until the assistant can account for the latest tool result.

## [v0.22.0] - 2026-10-01

- Build and install the `cupel` binary from `cupel-tui`; `cargo run` still launches it.

## [v0.21.2] - 2026-09-29

- Add GPT-6.1 Sol to the OpenAI catalog.

## [v0.21.1] - 2026-09-29

- Add Claude Fable 5.1 on Anthropic and Bedrock.

## [v0.21.0] - 2026-09-29

- Add Claude Sonnet 5.5 on Anthropic and Bedrock. Stop capping `xhigh` and `max` on Bedrock.
- Discard reasoning blocks invalidated by history edits.
- Replace retired Fireworks models.

## [v0.20.0] - 2026-09-27

- Queue follow-up prompts while the agent works.

## [v0.19.0] - 2026-09-27

- Configure model presets in `settings.json`.
- Retry transport failures and report their cause.

## [v0.18.0] - 2026-09-26

- Plain mode: Read piped input as one prompt, reject TUI-only commands, and exit with an error if the model request fails unrecoverably.
- Run shell commands in Bash rather than the login shell, return when Bash exits, and clean up commands on plain-mode termination.
- Prefer Codex login, adjust the default reasoning effort for Sol, and remove unsupported Codex model entries.

## [v0.17.0] - 2026-09-24

- Enable adaptive thinking for Claude Sonnet 5 and Opus 5, and add Opus 5.5 with adaptive thinking.
- Add GPT-6 Sol and Luna on OpenAI, OpenRouter, and Codex, and refresh OpenRouter pricing and output limits.

## [v0.16.0] - 2026-09-20

- Replace `write` with `apply_patch`, which validates a patch before creating, deleting, renaming, or editing files.

## [v0.15.2] - 2026-09-16

- Add GLM 5.3, GLM 5.3 Flash, Qwen 3.8 Max, and DeepSeek V4.1 Flash on Fireworks.
- Add Kimi K3, GLM 5.3 Flash, DeepSeek V4 snapshots, Muse Spark 1.3, Inkling, and Laguna S 2.1 on OpenRouter.

## [v0.15.0] - 2026-09-14

- TUI: Render the transcript in a single column.

## [v0.14.0] - 2026-09-13

- Rank `grep` results by relevance.

## [v0.13.0] - 2026-09-12

- Show the agent's coding activity in the TUI.

## [v0.12.0] - 2026-09-06

- Add GPT-6 Astra on OpenAI, Codex, and OpenRouter. Support `max` reasoning where available and honor model-specific context limits and temperature support.

## [v0.11.0] - 2026-09-01

- Add OpenAI Codex as a provider for subscription users, with automatic credential refresh.
- Add `/login` and `/logout`, with browser sign-in and device-code support.

## [v0.10.1] - 2026-08-29

- Keep the transcript position when the user scrolls up during streaming.

## [v0.10.0] - 2026-08-29

- TUI: Give the conversation and tool activity separate panes.

## [v0.9.0] - 2026-08-27

- Add OpenRouter support and its model catalog.

## [v0.8.1] - 2026-08-24

- Account for long-context pricing tiers when estimating cost for GPT-5.6 models.

## [v0.8.0] - 2026-08-24

- Bundle a model catalog generated from models.dev without fetching it at runtime.

## [v0.7.0] - 2026-08-23

- Render assistant output as Markdown and set default reasoning effort to `medium`.
- Configure loop prevention in project or home `settings.json`.

## [v0.6.0-beta] - 2026-08-18

- Configure model providers and persistent API keys in `settings.json`, with hot reload.

## [v0.5.3-beta] - 2026-07-31

- Update prices for GPT-5.6 Terra and Luna.

## [v0.5.0-beta] - 2026-07-28

- Add Claude Sonnet 5, Claude Opus 5, and OpenAI GPT-5.6 Solar, Luna, and Terra to the built-in catalog.

## [v0.4.0-beta] - 2026-07-24

- Apply changes to `AGENTS.md` on hot reload without rebuilding the session.

## [v0.3.0-beta] - 2026-07-23

- Remove the Entire CLI integration.
- Prune context before requesting a model-generated summary.

## [v0.2.0-beta] - 2026-07-19

- Add `/review` for reviewing files and diffs.

## [v0.1.16-beta] - 2026-07-18

- Warn about missing credentials instead of failing to start the TUI.

## [v0.1.15-beta] - 2026-07-17

- Add `/hot-reload` to apply `.cupel` changes and `/session-id` to list sessions.
- Block `rm -rf` in the Bash tool with a denylist guard.

## [v0.1.13-beta] - 2026-07-12

- Support local models through `models.json` and Ollama discovery.

## [v0.1.12-beta] - 2026-07-12

- TUI: Switch providers with `/provider` and choose models and reasoning effort with autocomplete.

## [v0.1.11-beta] - 2026-07-12

- Save session transcripts and resume sessions. Add Entire CLI integration and lifecycle hooks.
- TUI: Toggle selection mode with `Ctrl+Y` for copying and pasting.

## [v0.1.8-beta] - 2026-07-11

- Keep project-specific files in a `.cupel` directory at the project root.

## [v0.1.7-beta] - 2026-07-11

- Use `~/.cupel` for the binary (`bin/`), global `AGENTS.md`, and prompt templates. Override the location with `CUPEL_HOME`.

## [v0.1.6-beta] - 2026-07-11

- Replace the original skills feature with slash commands. Files in `prompts/<name>.md` become `/name` templates with Bash-style argument substitution and TUI autocomplete.

## [v0.1.3-beta] - 2026-07-10

- Add Homebrew installation via a tap.

## [v0.1.2-beta] - 2026-07-10

- TUI: Use `@file-path` to find project files and add them to the conversation.

## [v0.1.1-beta] - 2026-07-03

- Fix a Bash tool error on Linux.

## [v0.1.0-beta] - 2026-07-03

Initial public release.

- Interactive TUI and `--plain` mode with `read`, `edit`, `write`, `bash`, and `grep` tools.
- Streaming inference and a built-in model catalog for Anthropic (including Claude Code OAuth), OpenAI, Amazon Bedrock, and Fireworks.
- Automatic retries and context compaction, project instructions from `AGENTS.md` and `CLAUDE.md`, and tracing for token usage, cost, and timings.
- Universal macOS and static Linux binaries installable with `install.sh`.
