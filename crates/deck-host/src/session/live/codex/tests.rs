use super::*;
use deck_protocol::live::{Action, Draft, Event, Request, VERSION};

fn fixture() -> (Worker, Driver, Receiver<Value>) {
    let (_, input) = mpsc::sync_channel(1);
    let (write, output) = mpsc::sync_channel(8);
    let worker = Worker {
        unsubmitted: None,
        input,
        write,
        sink: Arc::default(),
        thread: "t".into(),
        selected: Selection {
            model: "sample".into(),
            effort: None,
        },
        pending: BTreeMap::new(),
        completed: None,
        history: vec![],
        status: super::super::status::Tracker::default(),
        commands: BTreeMap::new(),
    };
    let driver = Driver::new(
        Launch {
            provider: Provider::Codex,
            conversation: "t".into(),
            generation: "g".into(),
        },
        Draft::default(),
        true,
    );
    (worker, driver, output)
}

#[test]
fn a_resumed_thread_starts_from_the_last_recorded_context_use() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("rollout.jsonl");
    let count = |last: u64| {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":999_999},
            "last_token_usage":{"total_tokens":last},"model_context_window":258_400}}})
    };
    // The newest count wins; a partial final line is still being written.
    let text = format!(
        "{}\n{}\n{}\n{{\"type\":\"event_msg\",\"payl",
        count(10_000),
        json!({"type":"response_item","payload":{"type":"message"}}),
        count(64_600)
    );
    std::fs::write(&path, text).unwrap();
    assert_eq!(recorded_context(&path).unwrap(), Some((64_600, 258_400)));
    std::fs::write(&path, "{\"type\":\"session_meta\"}\n").unwrap();
    assert_eq!(recorded_context(&path).unwrap(), None);
    assert!(recorded_context(&folder.path().join("missing.jsonl")).is_err());
}

#[test]
fn subagent_threads_and_context_use_reach_the_status() {
    let (mut worker, mut driver, _output) = fixture();
    let child = "019a0000-0000-7000-8000-000000000001";
    let latest = |driver: &mut Driver| {
        read(driver)
            .entries
            .into_iter()
            .rev()
            .find_map(|entry| match entry.event {
                Event::Status(status) => Some(*status),
                _ => None,
            })
            .unwrap()
    };
    let activity = |kind| {
        json!({"threadId":"t","turnId":"turn","item":{"type":"subAgentActivity","id":"i",
            "agentPath":"/root/cutover_review","agentThreadId":child,"kind":kind}})
    };
    worker
        .notification(&mut driver, "item/completed", None, &activity("started"))
        .unwrap();
    let subagent = latest(&mut driver).subagents[0].clone();
    assert_eq!(subagent.title, "cutover review");
    assert!(subagent.running && subagent.started.is_some());
    // A collaboration call's last known state also ends the sub-agent.
    worker
        .notification(
            &mut driver,
            "item/completed",
            None,
            &json!({"threadId":"t","turnId":"turn","item":{"type":"collabAgentToolCall",
                "id":"c","tool":"wait","status":"completed","senderThreadId":"t",
                "receiverThreadIds":[child],"agentsStates":{child:{"status":"completed"}}}}),
        )
        .unwrap();
    assert!(!latest(&mut driver).subagents[0].running);
    worker
        .notification(
            &mut driver,
            "thread/tokenUsage/updated",
            None,
            &json!({"threadId":"t","turnId":"turn","tokenUsage":{
                "total":{"totalTokens":900_000},"last":{"totalTokens":64_000},
                "modelContextWindow":256_000}}),
        )
        .unwrap();
    assert_eq!(latest(&mut driver).context.unwrap().percent(), 25);
    // Replayed history lists earlier sub-agents without inventing times,
    // and one the previous process never saw finish is no longer running.
    let (mut resumed, fresh, _output) = fixture();
    resumed.history = vec![json!({"items":[activity("started")["item"]]})];
    let fresh = Mutex::new(fresh);
    // The fixture's input has no sender, so the loop ends after the replay.
    assert!(resumed.run(&fresh).is_err());
    let replayed = latest(&mut fresh.lock().unwrap()).subagents[0].clone();
    assert_eq!(
        (replayed.title.as_str(), replayed.started, replayed.running),
        ("cutover review", None, false)
    );
}

/// The order in which Codex 0.180 sends these.
#[test]
fn a_subagent_works_only_while_its_own_thread_does() {
    let (mut worker, mut driver, _output) = fixture();
    let child = "019a0000-0000-7000-8000-000000000001";
    let mut running = |worker: &mut Worker, method: &str, params: &Value| {
        worker
            .notification(&mut driver, method, None, params)
            .unwrap();
        read(&mut driver)
            .entries
            .into_iter()
            .rev()
            .find_map(|entry| match entry.event {
                Event::Status(status) => Some(status.subagents),
                _ => None,
            })
            .unwrap_or_default()
            .iter()
            .map(|work| (work.title.clone(), work.running))
            .collect::<Vec<_>>()
    };
    let activity = |kind| {
        json!({"threadId":"t","turnId":"turn","item":{"type":"subAgentActivity","id":"i",
            "agentPath":"/root/review","agentThreadId":child,"kind":kind}})
    };
    let status = |kind| json!({"threadId":child,"status":{"type":kind}});
    let works = |running| vec![("review".to_owned(), running)];
    let (item, thread) = ("item/completed", "thread/status/changed");
    // Not known yet, so it has no name to show.
    assert_eq!(running(&mut worker, thread, &status("idle")), []);
    assert_eq!(
        running(&mut worker, item, &activity("started")),
        works(true)
    );
    assert_eq!(running(&mut worker, thread, &status("active")), works(true));
    // A safety filter stopped it. No activity item follows.
    assert_eq!(
        running(&mut worker, thread, &status("systemError")),
        works(false)
    );
    // A message alone gives it no turn. A new task does.
    let message = activity("interacted");
    assert_eq!(running(&mut worker, item, &message), works(false));
    assert_eq!(running(&mut worker, thread, &status("active")), works(true));
    assert_eq!(running(&mut worker, item, &message), works(true));
    assert_eq!(running(&mut worker, thread, &status("idle")), works(false));
}

#[test]
fn inherited_checkout_context_reaches_the_claimed_thread_without_starting_a_turn() {
    let (mut worker, _, output) = fixture();
    let (send, input) = mpsc::sync_channel(2);
    worker.input = input;
    worker.thread = "child".into();
    let instructions = "Use /src/pitchtrack instead of /src/main.";
    let cancelled = AtomicBool::new(false);
    send.send(Input::Record(json!({"id":4,"result":{}})))
        .unwrap();
    worker.supply_checkout(&cancelled, instructions).unwrap();
    let request = output.try_recv().unwrap();
    assert_eq!(request["method"], "thread/inject_items");
    assert_eq!(
        request["params"],
        json!({
            "threadId":"child",
            "items":[{"type":"message","role":"developer",
                "content":[{"type":"input_text","text":instructions}]}]
        })
    );
    assert!(output.try_recv().is_err());
    send.send(Input::Record(
        json!({"id":4,"error":{"message":"unsupported"}}),
    ))
    .unwrap();
    let error = worker
        .supply_checkout(&cancelled, instructions)
        .unwrap_err();
    assert!(format!("{error:#}").contains("unsupported"));
}

#[test]
fn large_resumes_and_forks_request_recent_messages_in_display_order() {
    let root = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let file = std::fs::File::create(root.path().join(format!("rollout-{id}.jsonl"))).unwrap();
    let mut start = json!({});
    limit_replay(&mut start, None);
    assert_eq!(start, json!({}));
    let mut params = json!({"threadId":id});
    limit_replay(&mut params, Some(root.path()));
    assert!(params.get("excludeTurns").is_none());
    file.set_len(9 * 1024 * 1024).unwrap();
    limit_replay(&mut params, Some(root.path()));
    assert_eq!(params["excludeTurns"], true);

    let (mut worker, _, output) = fixture();
    let (send, input) = mpsc::sync_channel(1);
    worker.input = input;
    send.send(Input::Record(json!({"id":3,"result":{
        "data":[{"id":"latest"},{"id":"earlier"}],"nextCursor":"older"
    }})))
    .unwrap();
    assert!(worker.recent_history(&AtomicBool::new(false)).unwrap());
    let request = output.try_recv().unwrap();
    assert_eq!(request["method"], "thread/turns/list");
    assert_eq!(
        request["params"],
        json!({
            "threadId":"t","limit":20,"itemsView":"summary","sortDirection":"desc"
        })
    );
    assert_eq!(
        worker.history,
        [json!({"id":"earlier"}), json!({"id":"latest"})]
    );
}

#[test]
fn replay_is_limited_if_either_copy_of_a_rollout_is_large() {
    let root = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let files = ["one", "two"].map(|name| {
        std::fs::File::create(root.path().join(format!("rollout-{name}-{id}.jsonl"))).unwrap()
    });
    for large in &files {
        large.set_len(9 * 1024 * 1024).unwrap();
        let mut params = json!({"threadId":id});
        limit_replay(&mut params, Some(root.path()));
        assert_eq!(params["excludeTurns"], true);
        large.set_len(0).unwrap();
    }
}

#[test]
fn malformed_history_page_fails_the_launch_cleanly() {
    let (mut worker, _, _output) = fixture();
    let (send, input) = mpsc::sync_channel(1);
    worker.input = input;
    send.send(Input::Record(json!({"id":3,"result":[]})))
        .unwrap();
    let error = worker.recent_history(&AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.to_string(), "invalid Codex history page");
}

#[test]
fn thread_names_follow_the_owner_and_ignore_children() {
    let (mut worker, mut driver, _output) = fixture();
    for (thread, name) in [("t", "Audio\n timing"), ("child", "Nested task")] {
        worker
            .notification(
                &mut driver,
                "thread/name/updated",
                None,
                &json!({"threadId":thread,"threadName":name}),
            )
            .unwrap();
    }
    assert_eq!(
        worker.sink.lock().unwrap().thread_name.as_deref(),
        Some("Audio timing")
    );
}

fn read(driver: &mut Driver) -> deck_protocol::live::Page {
    driver
        .transact(
            Request {
                version: VERSION,
                action: Action::Read { after: None },
            },
            |_| panic!(),
            |_, _| panic!(),
        )
        .unwrap()
}

#[test]
fn typed_activity_distinguishes_commands_reasoning_and_waiting() {
    use deck_protocol::live::{Phase, Viewer};
    let (mut worker, mut driver, _) = fixture();
    driver
        .update_agent(|s| s.turn = Some("turn".into()))
        .unwrap();
    let mut viewer = Viewer::default();
    for (kind, expected) in [
        ("reasoning", Phase::Thinking),
        ("commandExecution", Phase::Command),
        ("imageView", Phase::Reading),
        ("fileChange", Phase::Editing),
        ("webSearch", Phase::Searching),
        ("sleep", Phase::Waiting),
        ("collabAgentToolCall", Phase::WaitingForAgent),
        ("agentMessage", Phase::Writing),
    ] {
        let item = json!({"id":kind,"type":kind,"tool":"wait","command":"echo hello","path":"/project/window capture.png"});
        for (method, phase) in [
            ("item/started", expected),
            ("item/completed", Phase::WaitingForResponse),
        ] {
            worker
                .notification(
                    &mut driver,
                    method,
                    None,
                    &json!({"threadId":"t","turnId":"turn","item":item}),
                )
                .unwrap();
            assert!(viewer.apply(read(&mut driver)));
            assert_eq!(viewer.phase(), phase);
            if kind == "imageView" {
                let rows = deck_protocol::live::messages(viewer.entries());
                let viewed = rows.last().unwrap();
                assert_eq!(viewed.role, "Tool");
                assert_eq!(
                    viewed.text,
                    r#"view_image {"path":"/project/window capture.png"}"#
                );
            }
        }
    }
    worker
        .notification(
            &mut driver,
            "item/started",
            None,
            &json!({"threadId":"t","turnId":"old","item":{"type":"commandExecution","id":"stale"}}),
        )
        .unwrap();
    assert!(viewer.apply(read(&mut driver)));
    assert_eq!(viewer.phase(), Phase::WaitingForResponse);
}

#[test]
fn a_disconnected_codex_is_unavailable_in_the_directory() {
    let (worker, _, _) = fixture();
    worker.disconnected();
    assert_eq!(
        worker.sink.lock().unwrap().native,
        Some(("t".into(), "failed".into()))
    );
}

#[test]
fn inline_review_retains_the_id_of_the_outer_turn() {
    let (mut worker, mut driver, _) = fixture();
    let review = json!({"threadId":"t","turn":{"id":"review"}});
    worker
        .notification(&mut driver, "turn/started", None, &review)
        .unwrap();
    let entered = json!({"threadId":"t","turnId":"review","item":{"id":"enter","type":"enteredReviewMode","review":"uncommitted changes"}});
    worker
        .notification(&mut driver, "item/completed", None, &entered)
        .unwrap();
    worker
        .notification(
            &mut driver,
            "turn/started",
            None,
            &json!({"threadId":"t","turn":{"id":"inner"}}),
        )
        .unwrap();
    assert_eq!(
        read(&mut driver)
            .state
            .unwrap()
            .agent
            .unwrap()
            .turn
            .as_deref(),
        Some("review")
    );
    worker
        .notification(&mut driver, "turn/completed", None, &review)
        .unwrap();
    assert_eq!(driver.activity(), "idle");
}

#[test]
fn late_start_reply_never_reopens_a_completed_turn() {
    let (mut worker, mut driver, _) = fixture();
    let turn = json!({"threadId":"t","turn":{"id":"first","status":"completed"}});
    driver
        .update_agent(|state| state.submitting = true)
        .unwrap();
    for method in ["turn/started", "turn/completed"] {
        worker
            .notification(&mut driver, method, None, &turn)
            .unwrap();
    }
    events::response(
        &mut driver,
        &json!({"result":turn}),
        &AgentAction::Inbox([4; 32], None),
        3,
        worker.completed.as_deref(),
    )
    .unwrap();
    assert_eq!(driver.activity(), "idle");
}

#[test]
fn stale_completion_preserves_the_current_approval() {
    let (mut worker, mut driver, _) = fixture();
    worker
        .notification(
            &mut driver,
            "turn/started",
            None,
            &json!({"threadId":"t","turn":{"id":"current"}}),
        )
        .unwrap();
    worker
        .notification(
            &mut driver,
            "item/commandExecution/requestApproval",
            Some(&json!(42)),
            &json!({"threadId":"t","turnId":"current","command":"cargo test"}),
        )
        .unwrap();
    worker
        .notification(
            &mut driver,
            "turn/completed",
            None,
            &json!({"threadId":"t","turn":{"id":"previous"}}),
        )
        .unwrap();
    assert_eq!(driver.activity(), "approval");
    assert_eq!(worker.pending.len(), 1);
}

#[test]
fn typed_approvals_never_cross_threads_and_questions_arrive_as_one_request() {
    let (mut worker, mut driver, output) = fixture();
    let id = json!(42);
    let method = "item/commandExecution/requestApproval";
    for (method, params) in [
        (method, json!({"threadId":"other"})),
        ("new/request", json!({"threadId":"t"})),
    ] {
        worker
            .notification(&mut driver, method, Some(&id), &params)
            .unwrap();
        assert!(output.try_recv().unwrap()["error"].is_object());
    }
    worker
        .notification(
            &mut driver,
            method,
            Some(&id),
            &json!({"threadId":"t","command":"cargo test"}),
        )
        .unwrap();
    let ticket = read(&mut driver).state.unwrap().pending[0].ticket;
    worker.answer(ticket, Decision::CodexDecline).unwrap();
    assert_eq!(
        output.try_recv().unwrap(),
        json!({"id":42,"result":{"decision":"decline"}})
    );
    let params = json!({"threadId":"t","questions":[
        {"id":"first","header":"Pick","question":"Which?","options":[{"label":"this","description":"the first"}]},
        {"id":"second","question":"Why?"}
    ]});
    worker
        .notification(
            &mut driver,
            "item/tool/requestUserInput",
            Some(&json!("ask")),
            &params,
        )
        .unwrap();
    // The approval above was answered on the worker alone, so the driver
    // still lists it first.
    let pending = read(&mut driver).state.unwrap().pending;
    let [_, request] = &pending[..] else {
        panic!("one request for both questions: {pending:?}")
    };
    let deck_protocol::live::Question::Questions(asks) = &request.question else {
        panic!("a questions request: {request:?}")
    };
    assert_eq!(
        (asks[0].header.as_str(), asks[0].options[0].label.as_str()),
        ("Pick", "this")
    );
    worker
        .answer(
            request.ticket,
            Decision::Answers(vec![vec!["this".into()], vec!["because".into()]]),
        )
        .unwrap();
    assert_eq!(
        output.try_recv().unwrap()["result"]["answers"],
        json!({"first":{"answers":["this"]},"second":{"answers":["because"]}})
    );
    // Cancel fails the request instead of answering it empty.
    worker
        .notification(
            &mut driver,
            "item/tool/requestUserInput",
            Some(&json!("cancelled")),
            &params,
        )
        .unwrap();
    let ticket = worker.pending.keys().copied().max().unwrap();
    worker.answer(ticket, Decision::CodexDecline).unwrap();
    let reply = output.try_recv().unwrap();
    assert_eq!(reply["id"], "cancelled");
    assert!(reply["error"].is_object() && reply.get("result").is_none());
    let questions = (0..=deck_protocol::live::MAX_QUESTIONS)
        .map(|index| json!({"id":index.to_string(),"question":"Why?"}))
        .collect::<Vec<_>>();
    worker
        .notification(
            &mut driver,
            "item/tool/requestUserInput",
            Some(&json!("many")),
            &json!({"threadId":"t","questions":questions}),
        )
        .unwrap();
    assert!(output.try_recv().unwrap()["error"].is_object());
}

#[test]
fn unsupported_item_names_do_not_disconnect_the_agent_or_expose_their_payload() {
    let (mut worker, mut driver, output) = fixture();
    let unrecognized = "extension name with spaces";
    worker
        .notification(
            &mut driver,
            "item/completed",
            None,
            &json!({"threadId":"t","item":{"id":"a","type":unrecognized}}),
        )
        .unwrap();
    worker
        .notification(
            &mut driver,
            unrecognized,
            Some(&json!(43)),
            &json!({"threadId":"t"}),
        )
        .unwrap();
    assert!(output.try_recv().unwrap()["error"].is_object());
    let messages = deck_protocol::live::messages(&read(&mut driver).entries);
    assert_eq!(messages.len(), 2);
    assert!(
        messages
            .iter()
            .all(|message| message.role == "Deck" && !message.text.contains(unrecognized))
    );
}

#[test]
fn only_an_accepted_turn_acknowledges_the_inbox_page() {
    let (worker, mut driver, _) = fixture();
    let choice = Selection {
        model: "alternate".into(),
        effort: Some("high".into()),
    };
    let command = AgentAction::Inbox([9; 32], Some(choice.clone()));
    let request = worker.request(3, &command, None, &[]);
    assert_eq!(request["params"]["model"], choice.model);
    assert_eq!(request["params"]["effort"], "high");
    assert_eq!(
        request["params"]["input"][0]["text"],
        deck_protocol::control::inbox_prompt(&[9; 32])
    );
    events::response(
        &mut driver,
        &json!({"error":{"message":"busy"}}),
        &command,
        3,
        None,
    )
    .unwrap();
    let rejected = read(&mut driver).state.unwrap().agent.unwrap();
    assert_eq!(rejected.inbox_ack, None);
    assert_ne!(rejected.selected, choice);
    events::response(
        &mut driver,
        &json!({"result":{"turn":{"id":"new"}}}),
        &command,
        4,
        None,
    )
    .unwrap();
    let accepted = read(&mut driver).state.unwrap().agent.unwrap();
    assert_eq!(accepted.inbox_ack, Some([9; 32]));
    assert_eq!(accepted.selected, choice);
}

#[test]
fn commands_target_the_current_turn_and_typed_items_replay() {
    let (mut worker, mut driver, _) = fixture();
    for (action, method) in [
        (AgentAction::Steer("adjust".into()), "turn/steer"),
        (AgentAction::Stop, "turn/interrupt"),
        (
            AgentAction::Send {
                text: "design".into(),
                selection: Some(Selection {
                    model: "alternate".into(),
                    effort: Some("high".into()),
                }),
            },
            "turn/start",
        ),
    ] {
        let request = worker.request(3, &action, Some("turn"), &[]);
        assert_eq!(request["method"], method);
        match action {
            AgentAction::Steer(_) => assert_eq!(request["params"]["expectedTurnId"], "turn"),
            AgentAction::Stop => assert_eq!(request["params"]["turnId"], "turn"),
            AgentAction::Send { .. } => {
                assert!(request["params"].get("collaborationMode").is_none());
                let settings = &request["params"];
                assert_eq!(settings["model"], "alternate");
                assert_eq!(settings["effort"], "high");
            }
            AgentAction::Inbox(..) | AgentAction::Queue(_) => unreachable!(),
        }
    }
    worker.notification(&mut driver,"turn/plan/updated",None,&json!({"threadId":"t","turnId":"turn","plan":[{"step":"compile","status":"inProgress"}]})).unwrap();
    for item in [
        json!({"type":"commandExecution","id":"a","command":"build","status":"completed","aggregatedOutput":"ok"}),
        json!({"type":"collabAgentToolCall","id":"b","tool":"spawnAgent","prompt":"test"}),
        json!({"type":"exitedReviewMode","id":"c","review":"done"}),
    ] {
        worker
            .notification(
                &mut driver,
                "item/completed",
                None,
                &json!({"threadId":"t","item":item}),
            )
            .unwrap();
    }
    let page = read(&mut driver);
    assert!(matches!(&page.entries[0].event,Event::CodexPlan{plan,..} if plan.contains("compile")));
    for (entry, expected) in
        page.entries[1..]
            .iter()
            .zip([ItemKind::Command, ItemKind::Subagent, ItemKind::Review])
    {
        assert!(matches!(entry.event,Event::Item{kind,..} if kind==expected));
    }
}

#[test]
fn discovery_timeout_leaves_the_session_usable_and_preserves_control_deadlines() {
    let (_, driver, _) = fixture();
    let mut driver = Mutex::new(driver);
    let now = Instant::now();
    let mut discovery = Some(now + Duration::from_secs(30));
    let control = Some(now + Duration::from_secs(10));
    assert!(input_timeout(&driver, &mut discovery, control).unwrap() <= Duration::from_secs(10));
    assert!(input_timeout(&driver, &mut discovery, None).unwrap() <= Duration::from_secs(30));
    discovery = Some(now);
    input_timeout(&driver, &mut discovery, control).unwrap();
    assert!(discovery.is_none());
    let state = read(driver.get_mut().unwrap())
        .state
        .unwrap()
        .agent
        .unwrap();
    assert!(state.model_error.is_some() && state.failure.is_none());
    assert!(input_timeout(&driver, &mut discovery, Some(now)).is_err());
}

#[test]
fn model_list_resolves_an_unset_effort_without_changing_configured_effort() {
    for (configured, expected) in [(None, "high"), (Some("low"), "low")] {
        let (mut worker, mut driver, _) = fixture();
        worker.selected.effort = configured.map(str::to_owned);
        worker.model_list(&mut driver, &json!({"result":{"data":[
            {"model":"sample","supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"high"}],"defaultReasoningEffort":"high"}
        ]}})).unwrap();
        let state = read(&mut driver).state.unwrap().agent.unwrap();
        assert_eq!(state.selected.effort.as_deref(), Some(expected));
        assert_eq!(state.revision, 0);
        let send = AgentAction::Send {
            text: "go".into(),
            selection: None,
        };
        let request = worker.request(3, &send, None, &[]);
        assert_eq!(request["params"]["effort"], expected);
    }
}

#[test]
fn picker_uses_only_advertised_models_and_efforts() {
    let choices = models(&json!({"data":[
        {"model":"private","hidden":true},
        {"model":"fast","displayName":"Fast","supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"high"}],"defaultReasoningEffort":"high"},
        {"model":"fast"}, {"model":null}
    ]}));
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].default_effort.as_deref(), Some("high"));
    assert_eq!(choices[0].efforts, ["low", "high"]);
}

#[test]
fn a_command_outliving_its_turn_runs_in_the_background_until_it_exits() {
    let (mut worker, mut driver, _) = fixture();
    let mut send = |method: &str, params: Value| {
        worker
            .notification(&mut driver, method, None, &params)
            .unwrap();
        driver
            .transact(
                deck_protocol::live::Request {
                    version: deck_protocol::live::STATUS_VERSION,
                    action: deck_protocol::live::Action::Read { after: None },
                },
                |_| panic!(),
                |_, _| panic!(),
            )
            .unwrap()
            .entries
            .into_iter()
            .rev()
            .find_map(|entry| match entry.event {
                Event::Status(status) => Some(status.commands),
                _ => None,
            })
            .unwrap_or_default()
    };
    let item = |id: &str, status: &str| {
        json!({"threadId":"t","turnId":"turn",
            "item":{"type":"commandExecution","id":id,"status":status,"command":format!("run {id}")}})
    };
    send("turn/started", json!({"threadId":"t","turn":{"id":"turn"}}));
    send("item/started", item("quick", "inProgress"));
    send("item/started", item("server", "inProgress"));
    assert_eq!(send("item/completed", item("quick", "completed")), []);
    let left = send(
        "turn/completed",
        json!({"threadId":"t","turn":{"id":"turn","status":"completed"}}),
    );
    assert_eq!(left.len(), 1);
    assert!(left[0].running);
    assert_eq!(left[0].title, "run server");
    assert!(!send("item/completed", item("server", "completed"))[0].running);
}
