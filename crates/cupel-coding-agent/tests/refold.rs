//! Offline replay across chunk boundaries and a durable session resume.

#![cfg(unix)]

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use cupel_agent::compaction::{self, SUMMARIZATION_SYSTEM_PROMPT};
    use cupel_agent::{
        Agent, AgentContext, AgentEvent, AgentMessage, AgentOptions, CompactionConfig,
    };
    use cupel_coding_agent::bootstrap::{self, Frontend};
    use cupel_coding_agent::session::{self, SessionRecorder};
    use cupel_coding_agent::usage::{self, UsageByModel};
    use cupel_core::event_stream::{AssistantMessageStream, assistant_message_channel};
    use cupel_core::options_util;
    use cupel_core::provider::{Provider, Registry};
    use cupel_core::types::{
        AssistantContent, AssistantMessage, Context, Message, Model, StopReason, StreamOptions,
        TextContent, ToolCall, ToolResultContent, ToolResultMessage, Usage,
    };
    use futures_util::StreamExt as _;
    use serde_json::{Value, json};

    const ASSIGNMENT: &str = "Investigate the failing test. Do not edit notes.txt.";

    struct Project(PathBuf);

    impl Project {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("cupel-refold-{:016x}", getrandom::u64().unwrap()));
            std::fs::create_dir_all(path.join("worktree")).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct Replay {
        requests: Vec<Context>,
        archived: String,
        observation: String,
        patch_revision: String,
    }

    #[derive(Default)]
    struct Script(Mutex<Replay>);

    impl Provider for Script {
        fn api(&self) -> &str {
            "refold-replay"
        }

        fn stream(
            &self,
            model: &Model,
            context: Context,
            _: StreamOptions,
        ) -> AssistantMessageStream {
            let mut replay = self.0.lock().unwrap();
            let step = replay.requests.len();
            let edit = "*** Begin Patch\n*** Update File: file.txt\n@@\n-tail-before\n+tail-after\n*** End Patch";
            let mut content = Vec::new();
            let action = match step {
                0 | 1 | 6 => Some(("read", json!({"path":"file.txt", "limit":12}))),
                2 | 3 => Some(("grep", json!({"pattern":"needle", "path":"file.txt"}))),
                4 => Some(("grep", json!({"pattern":"unique", "path":"notes.txt"}))),
                5 => Some(("apply_patch", json!({"input":edit}))),
                7 => Some((
                    "bash",
                    json!({"command":"printf latest-failing-test; exit 1"}),
                )),
                8 => {
                    let ids = [0, 2, 4]
                        .map(|i| label(text(result(&context, i)), "[Recorded turn ").to_owned());
                    replay.archived.clone_from(&ids[0]);
                    replay.observation =
                        label(text(result(&context, 0)), "[Recorded preview ").into();
                    replay.patch_revision =
                        result(&context, 0).details.as_ref().unwrap()["observation"]
                            .as_str()
                            .unwrap()
                            .into();
                    content.push(AssistantContent::Text(TextContent::plain(format!(
                        "[[refold {} | Read the target and checked related search results.]]",
                        ids.join(" ")
                    ))));
                    Some(("grep", json!({"pattern":"no-match-8"})))
                }
                9 => {
                    content.push(call(
                        "parallel-9".into(),
                        "grep",
                        json!({"pattern":"no-match-parallel"}),
                    ));
                    Some(("grep", json!({"pattern":"no-match-9"})))
                }
                10..=15 => Some(("grep", json!({"pattern":format!("no-match-{step}")}))),
                16 => Some(("restore_history", json!({"id":replay.archived}))),
                17 | 19 => Some(("restore_history", json!({"id":replay.observation}))),
                20 => Some((
                    "apply_patch",
                    json!({
                        "input":"*** Begin Patch\n*** Update File: file.txt\n@@\n-tail-after\n+should-not-write\n*** End Patch",
                        "expectedObservations":[replay.patch_revision]
                    }),
                )),
                18 | 21 => None,
                _ => panic!("unexpected model request {step}"),
            };
            let stop_reason = if let Some((name, args)) = action {
                content.push(call(format!("step-{step}"), name, args));
                StopReason::ToolUse
            } else {
                content.push(AssistantContent::Text(TextContent::plain("Done.")));
                StopReason::Stop
            };
            let mut reply = AssistantMessage {
                content,
                stop_reason,
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                replay_items: None,
                usage: Usage::default(),
                error_message: None,
                error_kind: None,
                timestamp: step as u64,
            };
            reply.usage.input = options_util::estimate_context_tokens_unanchored(&context);
            reply.usage.output = 23;
            reply.usage.cache_read = 17;
            reply.usage.cache_write = 3;
            replay.requests.push(context);
            let (stream, sink) = assistant_message_channel();
            let _ = sink.done(reply.stop_reason, reply);
            stream
        }
    }

    fn call(id: String, name: &str, arguments: Value) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall {
            id,
            name: name.into(),
            arguments,
            thought_signature: None,
        })
    }

    fn text(result: &ToolResultMessage) -> &str {
        match &result.content[0] {
            ToolResultContent::Text(text) => &text.text,
            ToolResultContent::Image(_) => panic!("expected a text result"),
        }
    }

    fn label<'a>(text: &'a str, marker: &str) -> &'a str {
        text.split_once(marker)
            .unwrap()
            .1
            .split_once(']')
            .unwrap()
            .0
    }

    fn result(context: &Context, step: usize) -> &ToolResultMessage {
        let id = format!("step-{step}");
        context
            .messages
            .iter()
            .find_map(|message| match message {
                Message::ToolResult(result) if result.tool_call_id == id => Some(result),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no result for step {step}"))
    }

    async fn build(
        project: &Project,
        script: &Arc<impl Provider + 'static>,
        history: Vec<AgentMessage>,
    ) -> (Agent, SessionRecorder) {
        build_agent(project, script, history, false).await
    }

    async fn build_agent(
        project: &Project,
        script: &Arc<impl Provider + 'static>,
        history: Vec<AgentMessage>,
        use_bootstrap_prompt: bool,
    ) -> (Agent, SessionRecorder) {
        let mut registry = Registry::new();
        registry.register(Clone::clone(script) as Arc<dyn Provider>);
        let cwd = project.0.join("worktree");
        let home = project.0.join("home");
        let mut ingredients =
            bootstrap::load(&cwd, Some(home.clone()), &registry, Frontend::Plain).await;
        let mut model = cupel_core::catalog::builtin_models().remove(0);
        model.api = script.api().into();
        model.context_window = 100_000;
        let recorder = SessionRecorder::new(Some(home), &cwd, "refold-trace", &model.id);
        ingredients.bind_session(&recorder, &cwd);
        let mut options = AgentOptions::new(model, Arc::new(registry));
        if use_bootstrap_prompt {
            options.system_prompt = ingredients.system_prompt();
        }
        options.tools = ingredients.tools;
        options.hooks = Arc::new(ingredients.hooks);
        options.messages = history;
        (Agent::new(options), recorder)
    }

    fn experiments(project: &Project, descriptive: bool, meter: bool) {
        let home = project.0.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("settings.json"),
            json!({
                "experiments": {"descriptivePrompt": descriptive, "resourceMeter": meter}
            })
            .to_string(),
        )
        .unwrap();
    }

    async fn run(agent: &mut Agent, recorder: &mut SessionRecorder, prompt: &str) -> UsageByModel {
        recorder.before_prompt(prompt).await;
        let mut events = agent.prompt_text(prompt).unwrap();
        let mut usage = UsageByModel::default();
        while let Some(event) = events.next().await {
            if let AgentEvent::MessageEnd { message } = event {
                recorder.record(&message);
                if let AgentMessage::Llm(Message::Assistant(reply)) = &message {
                    usage.record(reply);
                } else {
                    usage.record_checkpoint(&message);
                }
            }
        }
        agent.wait_for_idle().await;
        usage
    }

    #[derive(Default)]
    struct Checkpoints {
        summaries: Mutex<Vec<Context>>,
        turns: Mutex<Vec<Context>>,
    }

    impl Provider for Checkpoints {
        fn api(&self) -> &str {
            "refold-checkpoints"
        }

        fn stream(
            &self,
            model: &Model,
            context: Context,
            options: StreamOptions,
        ) -> AssistantMessageStream {
            let (summary, stop_reason, output) =
                if context.system_prompt.as_deref() == Some(SUMMARIZATION_SYSTEM_PROMPT) {
                    let mut summaries = self.summaries.lock().unwrap();
                    summaries.push(context);
                    match summaries.len() {
                        1 => ("First checkpoint prose", StopReason::Stop, 12),
                        2 => ("Second checkpoint prose", StopReason::Stop, 13),
                        _ => (
                            "Incomplete prose",
                            StopReason::Length,
                            options.max_tokens.unwrap(),
                        ),
                    }
                } else {
                    let sent = serde_json::to_string(&context.messages).unwrap();
                    assert!(sent.contains(ASSIGNMENT));
                    assert!(
                        !sent.contains("cupel.compaction-usage")
                            && !sent.contains("cupel.refold-checkpoint")
                    );
                    self.turns.lock().unwrap().push(context);
                    ("Done.", StopReason::Stop, 4)
                };
            let mut usage = Usage {
                input: 400,
                output,
                cache_read: 17,
                cache_write: 3,
                ..Usage::default()
            };
            usage.cost.total = 0.125;
            let reply = AssistantMessage {
                content: vec![AssistantContent::Text(TextContent::plain(summary))],
                stop_reason,
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                replay_items: None,
                usage,
                error_message: None,
                error_kind: None,
                timestamp: 0,
            };
            let (stream, sink) = assistant_message_channel();
            let _ = sink.done(stop_reason, reply);
            stream
        }
    }

    fn seed_reads(
        agent: &Agent,
        recorder: &mut SessionRecorder,
        cwd: &str,
        path: &str,
        tool: &str,
    ) -> ToolResultContent {
        let model = agent.state().model;
        let reply = AssistantMessage {
            content: Vec::new(),
            stop_reason: StopReason::Stop,
            api: model.api,
            provider: model.provider,
            model: model.id,
            response_model: None,
            response_id: None,
            replay_items: None,
            usage: Usage::default(),
            error_message: None,
            error_kind: None,
            timestamp: 0,
        };
        let historical = ToolResultContent::Text(TextContent::plain(format!(
            "[Historical read]\n\n{}",
            path.repeat(2000)
        )));
        for (revision, content) in [
            ("old", historical.clone()),
            (
                "new",
                ToolResultContent::Text(TextContent::plain("[Current read]\n\nsmall")),
            ),
        ] {
            let id = format!("{path}-{revision}");
            let read =
                json!({"checkout":cwd,"path":path,"revision":revision,"observation":revision});
            let (args, details) = if tool == "explore" {
                (
                    json!({"code":format!("read({{'path':'{path}'}})")}),
                    json!({"checkout":cwd,"reads":[read],"searches":[]}),
                )
            } else {
                (json!({"path":path}), read)
            };
            let assistant = AgentMessage::Llm(Message::Assistant(AssistantMessage {
                content: vec![call(id.clone(), tool, args)],
                stop_reason: StopReason::ToolUse,
                ..reply.clone()
            }));
            let result = AgentMessage::Llm(Message::ToolResult(ToolResultMessage {
                tool_call_id: id,
                tool_name: tool.into(),
                content: vec![content],
                details: Some(details),
                is_error: false,
                timestamp: 0,
            }));
            for record in [assistant, result, AgentMessage::user_text("Keep working.")] {
                recorder.record(&record);
                agent.push_message(record);
            }
        }
        // Close another turn so the old read is outside the protected tail.
        let closing = AgentMessage::Llm(Message::Assistant(reply));
        recorder.record(&closing);
        agent.push_message(closing);
        historical
    }

    #[tokio::test]
    async fn checkpoints_resume_with_exact_coverage_and_usage() {
        let project = Project::new();
        experiments(&project, false, true);
        let cwd = project.0.join("worktree");
        let provider = Arc::new(Checkpoints::default());
        let (mut agent, mut recorder) = build(&project, &provider, Vec::new()).await;
        let mut model = agent.state().model;
        model.context_window = 4096;
        agent.set_model(model.clone());
        // A successful turn before the first large read leaves a realistic
        // transcript and gives the recorder its opening assignment.
        let mut live = run(&mut agent, &mut recorder, ASSIGNMENT).await;
        let old = seed_reads(
            &agent,
            &mut recorder,
            cwd.to_str().unwrap(),
            "covered-first",
            "explore",
        );
        let saved = recorder.transcript().unwrap().to_path_buf();
        let (_, before_checkpoint) = session::load_transcript(&saved).unwrap();
        live.merge(&run(&mut agent, &mut recorder, "Checkpoint the first batch.").await);
        let (_, history) = session::load_transcript(&saved).unwrap();
        assert!(history.starts_with(&before_checkpoint));
        drop(agent);
        drop(recorder);

        let (mut agent, mut recorder) = build(&project, &provider, history).await;
        agent.set_model(model.clone());
        live.merge(&run(&mut agent, &mut recorder, "Resume.").await);
        assert_eq!(
            provider.summaries.lock().unwrap().len(),
            1,
            "resume must not repeat checkpoint work"
        );
        seed_reads(
            &agent,
            &mut recorder,
            cwd.to_str().unwrap(),
            "new-second",
            "read",
        );
        live.merge(&run(&mut agent, &mut recorder, "Continue.").await);
        let (_, history) = session::load_transcript(&saved).unwrap();
        drop(agent);
        drop(recorder);

        let (mut agent, mut recorder) = build(&project, &provider, history).await;
        agent.set_model(model);
        seed_reads(
            &agent,
            &mut recorder,
            cwd.to_str().unwrap(),
            "new-third",
            "read",
        );
        live.merge(&run(&mut agent, &mut recorder, "Continue.").await);
        let summaries = std::mem::take(&mut *provider.summaries.lock().unwrap());
        let [first, second, rejected] = summaries.as_slice() else {
            panic!("expected three checkpoint requests")
        };
        let first = serde_json::to_string(&first.messages).unwrap();
        let id = label(&first, "[Recorded turn ");
        let second = serde_json::to_string(&second.messages).unwrap();
        assert_eq!(second.matches("First checkpoint prose").count(), 1);
        assert!(second.contains("new-second") && !second.contains("covered-first"));
        let rejected = serde_json::to_string(&rejected.messages).unwrap();
        assert_eq!(rejected.matches("Second checkpoint prose").count(), 1);
        assert!(
            rejected.contains("new-third")
                && !rejected.contains("new-second")
                && !rejected.contains("covered-first")
        );
        let restore = agent
            .tools()
            .iter()
            .find(|tool| tool.name() == "restore_history")
            .unwrap();
        let restored = restore
            .execute(
                "exact",
                json!({"id":id}),
                tokio_util::sync::CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(restored.content.last(), Some(&old));
        assert_eq!(live.totals().cache_read, 7 * 17);
        assert_eq!(live.totals().cache_write, 7 * 3);
        assert_eq!(live.totals().output, 4 * 4 + 12 + 13 + 819);
        let requests = provider.turns.lock().unwrap();
        let sent = |index: usize| serde_json::to_string(&requests[index].messages).unwrap();
        assert!(!sent(0).contains("Cupel resources"));
        assert!(sent(1).contains("cumulative in 800 cached 34 write 6 out 16"));
        assert!(sent(2).contains("cumulative in 1200 cached 51 write 9 out 20"));
        assert!(sent(3).contains("cumulative in 2000 cached 85 write 15 out 37"));
        let reopened = usage::load_history(Some(&project.0.join("home")), None);
        assert!(reopened.warnings.is_empty());
        assert_eq!(
            reopened.usage, live,
            "disk and live token, cache and billed-cost totals match"
        );
    }

    #[tokio::test]
    async fn descriptive_prompt_preserves_the_rest_of_the_request() {
        let project = Project::new();
        let cwd = project.0.join("worktree");
        std::fs::write(cwd.join("AGENTS.md"), "No edits outside this fixture.\n").unwrap();
        let provider = Arc::new(Checkpoints::default());
        let (mut agent, mut recorder) = build_agent(&project, &provider, Vec::new(), true).await;
        run(&mut agent, &mut recorder, ASSIGNMENT).await;
        drop(agent);
        let saved = recorder.transcript().unwrap().to_path_buf();
        drop(recorder);
        std::fs::remove_file(saved).unwrap();
        experiments(&project, true, false);
        let (mut agent, mut recorder) = build_agent(&project, &provider, Vec::new(), true).await;
        run(&mut agent, &mut recorder, ASSIGNMENT).await;
        let requests = provider.turns.lock().unwrap();
        let [stock, descriptive] = requests.as_slice() else {
            panic!("expected one request per variant")
        };
        let stock_prompt = stock.system_prompt.as_deref().unwrap();
        let descriptive_prompt = descriptive.system_prompt.as_deref().unwrap();
        assert!(stock_prompt.contains("Parallelize only independent work"));
        assert!(!descriptive_prompt.contains("Parallelize only independent work"));
        for safeguard in [
            "For review or advice, inspect and explain without editing.",
            "Search hits and partial reads are not complete evidence.",
            "For edits based on inspected source, pass expectedObservations.",
            "reread and retarget rather than weakening the patch.",
        ] {
            assert!(stock_prompt.contains(safeguard));
            assert!(
                descriptive_prompt.contains(safeguard),
                "missing {safeguard}"
            );
        }
        assert_eq!(
            stock_prompt.split_once("<project_context>").unwrap().1,
            descriptive_prompt
                .split_once("<project_context>")
                .unwrap()
                .1
        );
        assert_eq!(stock.tools, descriptive.tools);
        let normalize = |request: &Context| {
            let mut messages = request.messages.clone();
            for message in &mut messages {
                if let Message::User(user) = message {
                    user.timestamp = 0;
                }
            }
            messages
        };
        assert_eq!(normalize(stock), normalize(descriptive));
    }

    #[tokio::test]
    async fn repeated_previews_and_folded_turns_are_reversible_after_resume() {
        let project = Project::new();
        experiments(&project, false, true);
        let path = project.0.join("worktree/file.txt");
        let row = format!("needle {}\n", "a".repeat(200));
        std::fs::write(&path, format!("{}tail-before\n", row.repeat(12))).unwrap();
        std::fs::write(
            project.0.join("worktree/notes.txt"),
            format!("unique {}\n", "b".repeat(300)).repeat(12),
        )
        .unwrap();
        let script = Arc::new(Script::default());
        let (mut agent, mut recorder) = build(&project, &script, Vec::new()).await;
        let mut model = agent.state().model;
        model.provider = "unpriced-fixture".into();
        model.cost = cupel_core::types::ModelCost {
            input: 0.0,
            output: 0.0,
            cached_read: 0.0,
            cached_write: 0.0,
            tiers: None,
        };
        agent.set_model(model.clone());
        run(&mut agent, &mut recorder, ASSIGNMENT).await;
        let saved = recorder.transcript().unwrap().to_path_buf();
        let (_, history) = session::load_transcript(&saved).unwrap();
        drop(agent);
        drop(recorder);
        let (mut agent, mut recorder) = build(&project, &script, history.clone()).await;
        agent.set_model(model);
        run(&mut agent, &mut recorder, "Continue the open assignment.").await;
        let (_, appended) = session::load_transcript(&saved).unwrap();
        assert_eq!(&appended[..history.len()], history.as_slice());

        let mut requests = std::mem::take(&mut script.0.lock().unwrap().requests);
        assert_eq!(requests.len(), 22);
        let following_batch = &requests[10];
        let sent = serde_json::to_string(&following_batch.messages).unwrap();
        assert_eq!(sent.matches("Cupel resources").count(), 1);
        assert!(sent.contains("cached 170 write 30 out 230"));
        assert!(sent.contains("| unpriced |"));
        let Some(Message::ToolResult(last)) = following_batch.messages.last() else {
            panic!("expected the tool batch at the tail")
        };
        assert_eq!(last.content.len(), 2);
        assert!(
            !serde_json::to_string(&appended)
                .unwrap()
                .contains("Cupel resources")
        );
        for request in &mut requests[1..] {
            if let Some(Message::ToolResult(last)) = request.messages.last_mut() {
                assert!(
                    matches!(last.content.pop(), Some(ToolResultContent::Text(t)) if t.text.starts_with("[Cupel resources]"))
                );
            } else if let Some(Message::User(user)) = request.messages.last_mut()
                && let cupel_core::types::UserContentBody::Blocks(blocks) = &mut user.content
            {
                let [
                    cupel_core::types::UserContent::Text(text),
                    cupel_core::types::UserContent::Text(meter),
                ] = blocks.as_mut_slice()
                else {
                    panic!("expected user text and meter")
                };
                assert!(meter.text.starts_with("[Cupel resources]"));
                user.content =
                    cupel_core::types::UserContentBody::Text(std::mem::take(&mut text.text));
            }
        }
        let raw_trace = Context {
            messages: history
                .into_iter()
                .filter_map(|record| match record {
                    AgentMessage::Llm(message) => Some(message),
                    _ => None,
                })
                .collect(),
            ..requests[8].clone()
        };
        assert_ne!(
            result(&raw_trace, 0).details.as_ref().unwrap()["revision"],
            result(&raw_trace, 6).details.as_ref().unwrap()["revision"]
        );
        assert!(
            text(result(&requests[8], 1)).contains("[Exact preview repeated from O"),
            "an unchanged read must reuse its preview"
        );
        assert!(
            text(result(&requests[8], 3)).contains("[Exact preview repeated from O"),
            "an unchanged search must reuse its preview"
        );
        assert_eq!(
            result(&requests[8], 6),
            result(&raw_trace, 6),
            "recent read is verbatim"
        );
        for request in &requests[9..16] {
            assert_eq!(
                request.messages[..requests[8].messages.len()],
                requests[8].messages,
                "normal turns must only append"
            );
        }
        let folded = &requests[16];
        let folded_json = serde_json::to_string(&folded.messages).unwrap();
        for step in [0, 2, 4] {
            assert!(
                !folded_json.contains(&format!("step-{step}\"")),
                "fold the whole batch"
            );
        }
        for step in [1, 3, 6] {
            let result = result(folded, step);
            assert!(
                text(result).contains("needle"),
                "step {step} needs the full preview"
            );
            assert!(
                !text(result).contains("Exact preview repeated"),
                "step {step} has no valid original"
            );
        }
        for step in [5, 7, 14, 15] {
            assert_eq!(result(folded, step), result(&raw_trace, step));
        }
        assert!(
            folded_json.contains(ASSIGNMENT),
            "the assignment and user constraint must survive the fold"
        );
        for (request, step) in [
            (&requests[18], 16),
            (&requests[18], 17),
            (&requests[20], 19),
        ] {
            let restored = result(request, step);
            assert!(!restored.is_error);
            assert!(restored.details.is_none());
            assert_eq!(
                restored.content.last(),
                result(&raw_trace, 0).content.last(),
                "restore recorded bytes with no workspace read"
            );
        }
        let stale = result(&requests[21], 20);
        assert!(
            stale.is_error && text(stale).contains("unavailable or expired"),
            "a restored result must not renew an edit revision"
        );
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .ends_with("tail-after\n")
        );
        assert_eq!(appended.iter().filter(|message| matches!(message, AgentMessage::Llm(Message::ToolResult(result)) if result.tool_name == "read")).count(), 3);

        let estimate =
            |request: &Context| options_util::estimate_context_tokens_unanchored(request);
        let baseline = |len| Context {
            messages: raw_trace.messages[..len].to_vec(),
            ..raw_trace.clone()
        };
        let raw_8 = estimate(&baseline(requests[8].messages.len()));
        let dedup_8 = estimate(&requests[8]);
        let second_boundary = baseline(requests[15].messages.len() + 2);
        let raw_16 = estimate(&second_boundary);
        let dedup_16 = dedup_only(&project, second_boundary.messages.clone()).await;
        let fold_16 = estimate(folded);
        assert!(
            dedup_8 < raw_8 && fold_16 < dedup_16 && dedup_16 < raw_16,
            "deduplication and folding must both reduce input on the recorded trace"
        );
        eprintln!(
            "fixture estimated input tokens: dedup {raw_8} -> {dedup_8}; second boundary raw {raw_16}, dedup {dedup_16}, combined {fold_16}"
        );
        legacy_comparison(&agent, second_boundary).await;
    }

    async fn dedup_only(project: &Project, mut messages: Vec<Message>) -> u64 {
        for message in &mut messages {
            if let Message::Assistant(assistant) = message {
                for block in &mut assistant.content {
                    if let AssistantContent::Text(text) = block {
                        text.text = text.text.replace("[[refold ", "[[nofold ");
                    }
                }
            }
        }
        let provider = Arc::new(Checkpoints::default());
        let history = messages.into_iter().map(AgentMessage::Llm).collect();
        let (mut agent, _) = build(project, &provider, history).await;
        let mut events = agent.prompt(Vec::new()).unwrap();
        while events.next().await.is_some() {}
        agent.wait_for_idle().await;
        let requests = provider.turns.lock().unwrap();
        assert_eq!(requests.len(), 1);
        options_util::estimate_context_tokens_unanchored(&requests[0])
    }

    async fn legacy_comparison(agent: &Agent, mut request: Context) {
        let state = agent.state();
        request.system_prompt = Some(state.system_prompt.clone());
        request
            .tools
            .as_mut()
            .unwrap()
            .retain(|tool| tool.name != "restore_history");
        let raw = options_util::estimate_context_tokens_unanchored(&request);
        let provider = Arc::new(Checkpoints::default());
        let mut registry = Registry::new();
        registry.register(Arc::<Checkpoints>::clone(&provider));
        let registry = Arc::new(registry);
        for (window, expect_summary) in [(4096, false), (1536, true)] {
            let mut model = state.model.clone();
            model.api = provider.api().into();
            model.context_window = window;
            let mut context = AgentContext {
                system_prompt: state.system_prompt.clone(),
                messages: request
                    .messages
                    .iter()
                    .cloned()
                    .map(AgentMessage::Llm)
                    .collect(),
                tools: agent
                    .tools()
                    .iter()
                    .filter(|tool| tool.name() != "restore_history")
                    .cloned()
                    .collect(),
            };
            let outcome = compaction::compact(
                &mut context,
                &registry,
                &model,
                None,
                &CompactionConfig::default(),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(outcome.pruned_tool_results > 0);
            assert_eq!(outcome.summary.is_some(), expect_summary);
            let projected = Context {
                messages: context
                    .messages
                    .into_iter()
                    .filter_map(|record| match record {
                        AgentMessage::Llm(message) => Some(message),
                        _ => None,
                    })
                    .collect(),
                ..request.clone()
            };
            let next = options_util::estimate_context_tokens_unanchored(&projected);
            let summary = provider
                .summaries
                .lock()
                .unwrap()
                .last()
                .map_or(0, options_util::estimate_context_tokens_unanchored);
            eprintln!(
                "fixture legacy window {window}: raw {raw}; next input {next}; checkpoint input {summary}"
            );
        }
    }
}
