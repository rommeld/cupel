//! Offline replay across chunk boundaries and a durable session resume.

#![cfg(unix)]

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use cupel_agent::{Agent, AgentEvent, AgentMessage, AgentOptions};
    use cupel_coding_agent::bootstrap::{self, Frontend};
    use cupel_coding_agent::session::{self, SessionRecorder};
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
            reply.usage.cost.total = 0.001;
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
        script: &Arc<Script>,
        history: Vec<AgentMessage>,
    ) -> (Agent, SessionRecorder) {
        let mut registry = Registry::new();
        registry.register(Arc::<Script>::clone(script));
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
        options.tools = ingredients.tools;
        options.hooks = Arc::new(ingredients.hooks);
        options.messages = history;
        (Agent::new(options), recorder)
    }

    async fn run(agent: &mut Agent, recorder: &mut SessionRecorder, prompt: &str) {
        recorder.before_prompt(prompt).await;
        let mut events = agent.prompt_text(prompt).unwrap();
        while let Some(event) = events.next().await {
            if let AgentEvent::MessageEnd { message } = event {
                recorder.record(&message);
            }
        }
        agent.wait_for_idle().await;
    }

    #[tokio::test]
    async fn repeated_previews_and_folded_turns_are_reversible_after_resume() {
        let project = Project::new();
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
        run(&mut agent, &mut recorder, ASSIGNMENT).await;
        let saved = recorder.transcript().unwrap().to_path_buf();
        let (_, history) = session::load_transcript(&saved).unwrap();
        drop(agent);
        drop(recorder);
        let (mut agent, mut recorder) = build(&project, &script, history.clone()).await;
        run(&mut agent, &mut recorder, "Continue the open assignment.").await;
        let (_, appended) = session::load_transcript(&saved).unwrap();
        assert_eq!(&appended[..history.len()], history.as_slice());

        let replay = script.0.lock().unwrap();
        let requests = &replay.requests;
        assert_eq!(requests.len(), 22);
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
        let raw_16 = estimate(&baseline(requests[15].messages.len() + 2));
        let fold_16 = estimate(folded);
        assert!(
            dedup_8 < raw_8 && fold_16 + (raw_8 - dedup_8) < raw_16,
            "deduplication and folding must both reduce input on the recorded trace"
        );
        eprintln!(
            "fixture estimated input tokens: dedup {raw_8} -> {dedup_8}; combined at second boundary {raw_16} -> {fold_16}"
        );
    }
}
