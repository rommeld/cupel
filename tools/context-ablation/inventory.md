# Baseline text inventory

Source: `b65277c3736d8fabde6697da136c6a47bec70bf1`. Sizes are Git blob bytes, not token counts. Line ranges refer to that tree. Within a range, the classifications cover the claims and examples, not headings or Markdown punctuation.

- **R**: restates an implementation, type, workflow, existing guard, or source record. Remove the agent-facing copy.
- **E**: mechanically checkable. Keep existing checks where they cover the claim; add a check where the gap and signal justify it. Identify partial or unimplemented checks rather than claiming enforcement.
- **J**: requires judgment or external context. A candidate for the ablation, not a reason to keep the prose on its own.

End-user and operator procedures are listed as references, not agent policies. A user cannot replace setup and recovery instructions by running a test. Historical claims remain in changelogs and recorded experiments. There were no tracked Cursor rules, `CLAUDE.md` files, agent prompt templates, or separate architecture/spec files besides the guidance and reference listed below. `git ls-tree -rl <source>` reports the original blob sizes.

## Instructions and rules

| File | Bytes | Claim groups and dispositions |
| --- | ---: | --- |
| `AGENTS.md` | 2,136 | 3 **R** workspace purpose and layout; 7–14 **J** scope, success criteria, and loading guidance; 18–22 **J** workflow, staged-diff ownership, commit cohesion, and CI follow-up (merge shape already **E** in promotion CI); 26–29 **J** useful test boundaries and redundancy; 33–36 **E** CI runs format, Clippy, workspace tests, and build. |
| `.cupel/bash-deny` | 245 | 1–2 **R** parser syntax and built-in defaults; 4–5 **R** commented example, never active. No runtime rule to migrate. |
| `.cupel/settings.json` | 441 | Executable settings, not prose: loop repeat ceiling and default/implement/think model choices. Unchanged. |
| `docs/coding-guidelines.md` | 29,612 | Rust policy; detailed classification below. |

Promotion workflow, workspace lint settings, `clippy.toml`, `rust-toolchain.toml`, and `.github/requirements/` are already executable sources, not additional unstructured rules. The experiment keeps those files fixed.

## Skills

All paths below are under `.cupel/skills/`. Frontmatter names, descriptions, and activation examples are **J** routing hints or duplicates of the body. The loader already validates the metadata schema in `skills.rs` and bootstrap tests; do not make a second schema.

| File | Bytes | Claim groups and dispositions |
| --- | ---: | --- |
| `architect/SKILL.md` | 625 | 8–10 **J** design alternatives, ownership, caller complexity, and when to seek a second design. |
| `blast-radius/SKILL.md` | 3,788 | 8–20 **J** identify safety-critical assumptions beyond callers; 22–28 **J** rank evidence and select a real-code probe; 32–37 **J** trace dependencies, data, and runtime, rank risks, and seek independent review; a concrete failing behavior is **E** once known; 41–49 **J** report cleared and open risks, cite and redact. |
| `code-review/SKILL.md` | 3,012 | 8–14 **J** approval threshold, context, failure paths and adequacy of coverage; 18–20 **J** severity, conventions, deadlines and emergencies; 24–28 **J** review format and escalation; 30 **R** attribution to original external sources, not a policy. |
| `figure-it-out/SKILL.md` | 4,035 | 8–22 **J** task framing, rigor and checkpoints; 26–33 **J** staging, risk, independence and delegation; 28, 37–41 **E** capture a baseline, check the artifact, and preserve the verdict once the success predicate has been chosen; 45–51 **J** decision trail, handoff and where to encode corrections. |
| `focused-testing/SKILL.md` | 3,135 | 8–22 **J** test value, redundancy, stub boundaries and observable behavior; 26–27 **E** red/green replay once a regression is captured; 31–35 **E** check parallel suites and deterministic fixtures, **J** identify state leaks and order-sensitive APIs; 39–41 **J** preserve intent, assertions, the production path, and correct expectations. |
| `github-cli/SKILL.md` | 7,694 | 8–14 **R** GitHub CLI commands, **J** authorization and privacy; 18–47 **E** clean tree, upstream existence, ancestry, fast-forward; 51–63 **R** Worktrunk commands/types of operations, **E** Git worktree exclusivity and clean removal, **J** task/branch ownership and hook consent; 67–74 **E** staged diff, duplicate PR lookup, current head/base, **J** review and publishing decision; 78–82 **E** merge shape, CI gate, current SHA/status, **J** CI follow-up and exceptions. Git, Worktrunk, protected branch settings, and promotion CI own the executable parts. |
| `in-your-own-words/SKILL.md` | 283 | 6 **J** reflect the problem and intended outcome. |
| `interrogate/SKILL.md` | 1,872 | 8–12 **J** review-only scope, intent and clarification; 16–22 **E** replay a known reproduction, **J** adversarial search, reachability and deduplication; 26–28 **J** evidence and attribution in the report. |
| `no-comments/SKILL.md` | 2,401 | 10–12 **E** new ordinary Rust comments and blanket suppressions, **J** legal/toolchain/API exceptions and clear names; 16–21 **E** committed comparison and lexing (including fixtures), **J** review scope, meaningful constraints and acceptable targeted suppression; 23 **J** remove redundant comments, choose relevant verification and explain exceptions. Docstrings in other languages and whether a comment is useful are not linted. |
| `principle-fix-root-causes/SKILL.md` | 1,029 | 8–13 **J** locate first wrong decision, distinguish legitimate from invalid states, find related faults and decide where to instrument; **E** preserve a known repro as a regression check. |
| `principle-laziness-protocol/SKILL.md` | 520 | 8–9 **J** one decision owner and smallest sufficient change. |
| `principle-redesign-from-first-principles/SKILL.md` | 727 | 8–15 **J** assess how a requirement changes design, propagate the change, sequence delivery; **E** compiler and existing tests catch claim drift where typed. |
| `reflect/SKILL.md` | 1,365 | 8–14 **J** transcript triage, durable learning and scope; 16 **J** edit approval, destination, no publishing. Paths do not enforce user intent. |
| `review-model-catalog/SKILL.md` | 4,922 | 8 **J** ask vs apply; 12 **R** generator paths and provider map; 13–16 **E** full feed validation, exact identifiers, normalized fields and generated variants, **J** evidence of newness and subscription availability; 19–24 **J** curation, provider-source conflicts, deprecations, replacements and intentional overrides; 28–40 **E** generation from curation, uniqueness, core/default and provider tests, **J** distinguish requested metadata changes and out-of-scope churn; 46 **J** recommend and cite. Offline generator/core tests already gate deterministic generation; comparison against a changing live inventory is not a CI check. |
| `technical-writing/SKILL.md` | 4,379 | 8–29 **J** clarity, rhythm, document type, useful examples and rationale; 33–61 **E** measurable heading levels, word counts and spelling style in isolation, **J** when to break those heuristics, syntax clarity, links, actor and terminology; 66–69 **E** validate literal paths/counts or generate them, **J** review briefing, voice, and scope. No new prose-style heuristic. |
| `unslop/SKILL.md` | 2,351 | 8–39 **E** literal typography, phrase bans and heading checks can be measured, **J** meaning, tone, emphasis, vagueness, metaphor and readability. Banning tokens without regard to code/examples is not a reliable quality check. |
| `why/SKILL.md` | 520 | 8 **J** distinguish recorded rationale from inference and missing evidence. |

## Rust guide claim classes

| Baseline lines | Claim groups and dispositions |
| --- | --- |
| 3–21 | **J** readability, localization of changes, ecosystem alignment and library/application tradeoffs; **E** formatting already runs in CI. |
| 23–52 | **R** crate/module language primer; **J** crate cohesion, coherence, leaf ownership and re-export decisions. Compiler checks dependency cycles, not cohesion. |
| 54–133 | **E** Clippy's `wildcard_imports` covers glob imports with exceptions; import granularity and `super::` usage are syntactic, but stable rustfmt does not support the stated granularity and no new check was added; **J** prelude exceptions, function/trait qualification, locality and readability. |
| 135–148 | **E** `cargo fmt --all --check` at pinned toolchain defaults; unstable rustfmt hex and matcher options, invisible Unicode, and `rustfmt::skip` purpose are not guaranteed by this check. **J** exceptions for alignment and generated code. |
| 150–175 | **J** ownership, performance, deep copies and borrowing design; **E** selected global-state bans would be syntactic, but identifying actual shared state and justified synchronization goes beyond a type-name ban; **R** `Rc`/`Arc` clone semantics. |
| 176–231 | **E** Clippy catches some container borrows; **J** choosing a useful iterator contract, generic conversion, parameter types, and tradeoffs at call sites. |
| 233–272 | **R** Rust `Option`/`Result` behavior; **E** explicit `panic!` and fallible return/unwrap pattern classes; explicit `panic!` is now denied outside tests where workspace lints apply. Workspace-wide `unwrap_used`/`expect_used` were tried but flagged existing call sites and integration helpers; not enforced. Error-message punctuation could be linted for literals only. **J** classify errors by recovery, preserve context and cause, redact secrets, select legitimate defaults and model validation results. |
| 274–298 | **R** newtype representation and layout caveat; **E** once an enum or typestate API exists, the compiler prevents incompatible states and checks matches; **J** where to introduce a newtype, typestate, or named field. |
| 300–398 | **R** trait object compatibility and standard trait contracts; **E** Clippy checks some derives, trait conventions and default patterns; the startup/settings tests exercise configuration layering. **J** which traits to expose, dispatch and coherence tradeoffs, useful aliases, naming and constructors, stable `Copy`, and keeping options easy to construct. |
| 399–418 | **E** explicit poisoning policy requires checking concrete lock paths (no blanket check added); **J** whether to use macros, generation, or ordinary code. |
| 420–437 | **E** Clippy checks receiver conventions; **J** semantic names, abbreviations, and lifetimes. |
| 439–474 | **R** Rustdoc wiring; **E** Cargo runs doctests and Clippy checks safety doc sections where applicable; not all public API documentation is enforced. **J** whether docs explain a meaningful contract. |
| 476–534 | **E** workspace `unsafe_code = "forbid"` for inheriting crates; stable toolchain disallows feature gates; Clippy checks `len_without_is_empty`. **J** unsafe exceptions (the macOS FFI crate does not inherit workspace lints), accessor choice, `SAFETY:` adequacy, and hidden dependency APIs. |
| 538–589 | **J** public `const`, overload semantics, API extension/compatibility, relevant `must_use`, and pre-main exceptions; **E** compiler enforces existing `#[must_use]`/`#[non_exhaustive]` contracts and `ctor` dependency use could be checked structurally. No generic ban on pre-main execution was added. |
| 591–643 | **E** compiler checks inferred types and exhaustive local enum matches; Clippy catches select check-and-unwrap patterns. **J** clarity of type annotations and deliberate matching of external variants. |
| 645–697 | **J** iteration readability, benchmarking choices, and substitutions; **E** Clippy catches some inefficient string construction; loop placement and blanket concatenation rules were not added. |
| 699–719 | **E** `cargo test` discovers unit tests and workspace tests; **J** placement, meaningful assertion messages and where an assertion earns maintenance cost. |

## Human-facing and historical references

| File | Bytes | Claim groups and dispositions |
| --- | ---: | --- |
| `CHANGELOG.md` | 20,902 | **R** release history and behavior introduced or corrected, kept as a user-facing record. Heading/version sequencing is **E** in `packaging/test_prepare_release.py` and the release script. |
| `CONTRIBUTING.md` | 3,447 | 3–22 **R** pinned toolchain and local commands, **J** contributor setup; 24–31 **R** crate descriptions, **J** ownership decisions; 33–48 **J** human scope, test and documentation choices, **E** the CI checks; 50–70 **E** comment/suppression checks, **R** command and committed comparison, **J** exception handling; 72–91 **J** useful reporting, privacy and accountability, **R** license and contribution terms. Remove the agent-skill links and repeated architecture list. |
| `README.md` | 13,109 | 5–69 **R** installation, usage, modes and key bindings, **J** setup choices; 70–151 **R/E** tool contracts, permissions, observations, MCP, config/session precedence and skill loading; 152–219 **R/E** model, preset and theme schemas and routing; 220–283 **J** local host setup, troubleshooting and guardrail use, **R/E** hooks and ACP requirements. User references are retained. |
| `crates/cupel-acp/examples/README.md` | 2,659 | 3–39 **R/E** packaged binary, ACP client options, environment and credential order, **J** configure the right client/credentials; 40–59 **E** offline smoke invocation and sample output. |
| `docs/mcp-run.md` | 16,932 | 3–76 **R/E** local/hosted routing, trust, config and read-mode rules, **J** select a server and grant permissions; 77–139 **R/E** registration, management, OAuth and credential behavior, **J** user actions; 140–193 **R/E** approval, broker and protected frontend contracts, **J** policy scope, reviewing writes and ambiguous dispatch outcomes; 194–229 **R/E** worker availability, code-mode limits, skill activation and export invariants, **J** operator steps. Not an internal architecture directive. |
| `packaging/README.md` | 14,969 | 3–63 **R/E** release/files/install/rollback claims in workflow and scripts, **J** publish, install, upgrade and recovery steps; 67–101 **R/E** archive, smoke, and upgrade checks, **J** how to rerun them; 103–138 **J** signing, distribution and migration, **R** build matrix; 139–278 **R** release evidence, benchmark results, auth and installation records, **E** reproducible fixtures, **J** interpretation and provider caveats. |
| `packaging/broker/README.md` | 1,569 | **R/E** unit and socket contract, policy boundaries, and startup; **J** install, provision, and manage the service. |
| `packaging/protected/README.md` | 2,495 | **R/E** installer and platform support, process identities and workspace constraints; **J** install/recovery and access choices. |
| `themes/README.md` | 980 | **R/E** palette keys, file shape, and examples validated by theme parsing; **J** attributions and sources for palette design. |
