use super::*;
use deck_protocol::live::{self, Action, Draft, Page, VERSION};

fn fixture() -> (Worker, Driver, Receiver<Value>) {
    let (_, input) = mpsc::sync_channel(4);
    let (write, output) = mpsc::sync_channel(4);
    let session = "session".to_owned();
    let launch = Launch {
        provider: Provider::Claude,
        conversation: session.clone(),
        generation: "g".into(),
    };
    let worker = Worker {
        session,
        input,
        write,
        sink: Arc::default(),
        needs_title: false,
        unsubmitted: None,
        pending: BTreeMap::new(),
        returned: Vec::new(),
        queue: VecDeque::new(),
        inflight: None,
        interrupted: false,
        blocks: BTreeMap::new(),
        status: Tracker::default(),
        delegations: BTreeMap::new(),
        workflows: BTreeMap::new(),
        foreground: BTreeMap::new(),
        wakeup: None,
    };
    (worker, Driver::new(launch, Draft::default(), true), output)
}

fn status(driver: &mut Driver) -> live::Status {
    page(driver)
        .entries
        .into_iter()
        .rev()
        .find_map(|entry| match entry.event {
            Event::Status(status) => Some(*status),
            _ => None,
        })
        .unwrap()
}

#[test]
fn subagents_shells_and_context_reach_the_status() {
    let (mut worker, mut driver, _output) = fixture();
    let assistant = |content| json!({"type":"assistant","message":{"id":"m","content":content}});
    let result = |id| json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"content":"done"}]}});
    // A foreground delegation ends with its tool result.
    worker
        .event(
            &mut driver,
            &assistant(json!([{"type":"tool_use","id":"toolu_fg","name":"Agent",
                "input":{"description":"Review parser","prompt":"…"}}])),
        )
        .unwrap();
    assert!(status(&mut driver).subagents[0].running);
    worker.event(&mut driver, &result("toolu_fg")).unwrap();
    assert!(!status(&mut driver).subagents[0].running);
    // A background one only launches with its result; its task ends it,
    // even when the completion omits the type.
    worker
        .event(
            &mut driver,
            &assistant(json!([{"type":"tool_use","id":"toolu_bg","name":"Agent",
                "input":{"description":"Audit","run_in_background":true}}])),
        )
        .unwrap();
    worker
        .event(
            &mut driver,
            &json!({"type":"system","subtype":"task_started","task_id":"a1b2",
                "tool_use_id":"toolu_bg","task_type":"local_agent","description":"Audit"}),
        )
        .unwrap();
    worker.event(&mut driver, &result("toolu_bg")).unwrap();
    let background = status(&mut driver).subagents[1].clone();
    assert_eq!((background.id.as_str(), background.running), ("a1b2", true));
    worker
        .event(
            &mut driver,
            &json!({"type":"system","subtype":"task_notification","task_id":"a1b2",
                "status":"completed"}),
        )
        .unwrap();
    assert!(!status(&mut driver).subagents[1].running);
    // Claude Code 2.1.354 also chooses the background without being asked.
    worker
        .event(
            &mut driver,
            &assistant(json!([{"type":"tool_use","id":"toolu_auto","name":"Agent",
                "input":{"description":"Deep review"}}])),
        )
        .unwrap();
    let mut launched = result("toolu_auto");
    launched["tool_use_result"] = json!({"isAsync":true,"status":"async_launched"});
    worker.event(&mut driver, &launched).unwrap();
    assert!(status(&mut driver).subagents[2].running);
    worker
        .event(
            &mut driver,
            &json!({"type":"system","subtype":"task_started","task_id":"shell",
                "task_type":"local_bash","description":"npm run dev"}),
        )
        .unwrap();
    let commands = status(&mut driver).commands;
    assert_eq!(
        (commands[0].title.as_str(), commands[0].running),
        ("npm run dev", true)
    );
    worker
        .response(
            &mut driver,
            &json!({"request_id":"deck-context","subtype":"success",
                "response":{"totalTokens":50_000,"maxTokens":200_000}}),
        )
        .unwrap();
    assert_eq!(status(&mut driver).context.unwrap().percent(), 25);
}

fn page(driver: &mut Driver) -> Page {
    driver
        .transact(
            live::Request {
                version: VERSION,
                action: Action::Read { after: None },
            },
            |_| panic!(),
            |_, _| panic!(),
        )
        .unwrap()
}

fn decide(worker: &mut Worker, driver: &mut Driver, decision: Decision) {
    let page = page(driver);
    let ticket = page.state.unwrap().pending[0].ticket;
    // The worker gets the decision as the driver dispatches it, which can
    // differ from what the viewer sent.
    let mut dispatched = None;
    driver
        .transact(
            live::Request {
                version: VERSION,
                action: Action::Answer {
                    launch: page.launch,
                    ticket,
                    decision,
                },
            },
            |_| panic!(),
            |_, decision| {
                dispatched = Some(decision);
                Ok(())
            },
        )
        .unwrap();
    worker.answer(ticket, dispatched.unwrap()).unwrap();
}

#[test]
fn resumed_claude_chooses_the_first_real_prompt_for_a_missing_title() {
    let (mut worker, _, output) = fixture();
    worker.needs_title = true;
    for text in [
        deck_protocol::control::INBOX_NOTICE,
        &deck_protocol::control::inbox_prompt(&[5; 32]),
        "/model",
        "Check audio",
        "Follow-up",
    ] {
        worker.request_title(text);
    }
    assert_eq!(
        output.try_recv().unwrap()["request"]["description"],
        "Check audio"
    );
    assert!(output.try_recv().is_err());
}

#[test]
fn a_title_request_cannot_steal_an_acknowledgement_or_name_an_inbox_wake() {
    let (mut worker, mut driver, output) = fixture();
    worker.needs_title = true;
    for (text, ack) in [
        ("Inbox", Some([1; 32])),
        ("/model", None),
        ("Audio", None),
        ("Again", None),
    ] {
        worker.message(&mut driver, text, ack, vec![]).unwrap();
        let message = output.try_recv().unwrap();
        if text == "Audio" {
            let request = output.try_recv().unwrap();
            assert_eq!(request["request"]["description"], text);
            worker
                .response(
                    &mut driver,
                    &json!({"request_id":request["request_id"],"subtype":"error"}),
                )
                .unwrap();
        }
        assert!(output.try_recv().is_err());
        assert_eq!(worker.inflight.take().unwrap().0, message["uuid"]);
    }
}

#[test]
fn a_workflows_agents_are_listed_until_they_or_the_workflow_end() {
    let (mut worker, mut driver, _) = fixture();
    let agent = |id: &str, state: &str| {
        json!({"type":"workflow_agent","label":format!("lane {id}"),"agentId":id,
            "state":state,"startedAt":5000,"lastProgressAt":9000})
    };
    let mut progress = |agents: Value| {
        worker
            .event(
                &mut driver,
                &json!({"type":"system","subtype":"task_progress","task_id":"flow",
                    "description":"One: lane a","workflow_progress":agents}),
            )
            .unwrap();
        status(&mut driver).subagents
    };
    let queued = json!({"type":"workflow_agent","label":"lane c","state":"start"});
    let phase = json!({"type":"workflow_phase","index":1,"title":"One"});
    let listed = progress(json!([
        phase,
        agent("a", "start"),
        agent("b", "start"),
        queued
    ]));
    let shown = |work: &[live::Work]| -> Vec<(String, bool)> {
        work.iter()
            .map(|work| (work.title.clone(), work.running))
            .collect()
    };
    assert_eq!(
        shown(&listed),
        [("lane a".into(), true), ("lane b".into(), true)]
    );
    assert_eq!(listed[0].started, Some(5));
    let listed = progress(json!([agent("a", "done"), agent("b", "start")]));
    assert_eq!((listed[0].running, listed[0].finished), (false, Some(9)));
    assert!(listed[1].running);
    worker
        .event(
            &mut driver,
            &json!({"type":"system","subtype":"task_notification","task_id":"flow",
                "status":"stopped"}),
        )
        .unwrap();
    assert!(
        status(&mut driver)
            .subagents
            .iter()
            .all(|work| !work.running)
    );
}

#[test]
fn a_command_counts_as_background_only_once_nothing_waits_for_it() {
    let (mut worker, mut driver, _) = fixture();
    for task in ["quick", "slow"] {
        worker
            .event(
                &mut driver,
                &json!({"type":"system","subtype":"task_started","task_id":task,
                    "task_type":"local_bash","description":task,"is_backgrounded":false}),
            )
            .unwrap();
    }
    for event in [
        json!({"type":"system","subtype":"task_notification","task_id":"quick","status":"completed"}),
        json!({"type":"system","subtype":"task_updated","task_id":"slow",
            "patch":{"is_backgrounded":true}}),
    ] {
        worker.event(&mut driver, &event).unwrap();
    }
    let rows = live::messages(&page(&mut driver).entries);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "slow");
    let commands = status(&mut driver).commands;
    assert_eq!(commands.len(), 1);
    assert_eq!(
        (commands[0].id.as_str(), commands[0].running),
        ("slow", true)
    );
}

#[test]
fn background_commands_and_untyped_tasks_are_not_agents() {
    let (mut worker, mut driver, _) = fixture();
    for (task, kind) in [
        ("shell", "local_bash"),
        ("child", "local_agent"),
        ("other", "mcp_task"),
    ] {
        worker
            .event(
                &mut driver,
                &json!({"type":"system","subtype":"task_started","task_id":task,
            "task_type":kind,"description":"Started"}),
            )
            .unwrap();
        worker
            .event(
                &mut driver,
                &json!({"type":"system","subtype":"task_notification",
            "task_id":task,"status":"completed","summary":"output"}),
            )
            .unwrap();
    }
    let rows = live::messages(&page(&mut driver).entries);
    assert_eq!(
        rows.iter().map(|r| r.role.as_str()).collect::<Vec<_>>(),
        ["Background command", "Background agent", "Background task"]
    );
    assert!(rows.iter().all(|r| r.text.contains("output")));
}

#[test]
fn foreground_activity_ignores_child_events_and_waits_for_the_last_result() {
    let (mut worker, mut driver, _) = fixture();
    driver.update_agent(|s| s.turn = Some("t".into())).unwrap();
    for frame in [
        json!({"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"thinking"}}}),
        json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"private"}}}),
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","id":"a"},{"type":"tool_use","name":"Read","id":"b"}]}}),
        json!({"type":"stream_event","parent_tool_use_id":"child","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"child"}}}),
        json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"b"},{"type":"tool_result","tool_use_id":"a"}]}}),
        json!({"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text"}}}),
    ] {
        worker.event(&mut driver, &frame).unwrap();
    }
    let events = page(&mut driver).entries;
    assert!(!format!("{events:?}").contains("private"));
    let phases = events
        .iter()
        .filter_map(|e| {
            if let Event::Phase(p) = e.event {
                Some(p)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        phases,
        [
            Phase::WaitingForResponse,
            Phase::Thinking,
            Phase::Command,
            Phase::Reading,
            Phase::Command,
            Phase::WaitingForResponse,
            Phase::Writing
        ]
    );
}

#[test]
fn a_disconnected_claude_is_unavailable_in_the_directory() {
    let (worker, _, _) = fixture();
    worker.disconnected();
    assert_eq!(
        worker.sink.lock().unwrap().native,
        Some(("session".into(), "failed".into()))
    );
}

#[test]
fn inbox_resets_prior_effort_and_never_sends_before_both_acknowledgements() {
    let (mut worker, mut driver, output) = fixture();
    driver
        .update_agent(|state| {
            state.submitting = true;
            state.selected = Selection {
                model: "opus".into(),
                effort: Some("low".into()),
            };
        })
        .unwrap();
    let choice = Selection {
        model: "sonnet".into(),
        effort: None,
    };
    worker
        .command(
            &mut driver,
            AgentAction::Inbox([1; 32], Some(choice.clone())),
            None,
            vec![],
        )
        .unwrap();
    let model = output.try_recv().unwrap();
    assert_eq!(model["request"]["model"], "sonnet");
    worker
        .response(
            &mut driver,
            &json!({"request_id":model["request_id"],"subtype":"success"}),
        )
        .unwrap();
    let effort = output.try_recv().unwrap();
    assert_eq!(effort["request"]["subtype"], "apply_flag_settings");
    assert_eq!(
        effort["request"]["settings"].get("effortLevel"),
        Some(&Value::Null)
    );
    assert!(output.try_recv().is_err());
    worker
        .response(
            &mut driver,
            &json!({"request_id":effort["request_id"],"subtype":"error","error":"denied"}),
        )
        .unwrap();
    assert!(output.try_recv().is_err());
    let state = page(&mut driver).state.unwrap().agent.unwrap();
    assert_eq!(state.selected.model, choice.model);
    assert_eq!(state.selected.effort.as_deref(), Some("low"));
    assert_eq!(state.inbox_ack, None);
    assert!(!state.submitting);
    driver
        .update_agent(|state| state.submitting = true)
        .unwrap();
    worker
        .command(
            &mut driver,
            AgentAction::Inbox([1; 32], Some(choice.clone())),
            None,
            vec![],
        )
        .unwrap();
    for subtype in ["set_model", "apply_flag_settings"] {
        let control = output.try_recv().unwrap();
        assert_eq!(control["request"]["subtype"], subtype);
        worker
            .response(
                &mut driver,
                &json!({"request_id":control["request_id"],"subtype":"success"}),
            )
            .unwrap();
    }
    let message = output.try_recv().unwrap();
    assert_eq!(
        message["message"]["content"][0]["text"],
        deck_protocol::control::inbox_prompt(&[1; 32])
    );
    let state = page(&mut driver).state.unwrap().agent.unwrap();
    assert_eq!(state.selected, choice);
    assert_eq!(state.inbox_ack, None);
    assert!(state.submitting);
    worker
        .lifecycle(&mut driver, message["uuid"].as_str().unwrap(), "queued")
        .unwrap();
    assert_eq!(
        page(&mut driver).state.unwrap().agent.unwrap().inbox_ack,
        Some([1; 32])
    );
}

#[test]
fn result_preserves_queued_turn_and_late_stop_cannot_interrupt_it() {
    let (mut worker, mut driver, output) = fixture();
    worker
        .command(&mut driver, AgentAction::Inbox([7; 32], None), None, vec![])
        .unwrap();
    let first = output.try_recv().unwrap()["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        page(&mut driver).state.unwrap().agent.unwrap().inbox_ack,
        None
    );
    worker.lifecycle(&mut driver, &first, "queued").unwrap();
    worker.lifecycle(&mut driver, &first, "started").unwrap();
    worker
        .command(
            &mut driver,
            AgentAction::Queue("second".into()),
            Some(&first),
            vec![],
        )
        .unwrap();
    let second = output.try_recv().unwrap()["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    worker.lifecycle(&mut driver, &second, "queued").unwrap();
    worker
        .event(
            &mut driver,
            &json!({"type":"result","user_message_uuids":[first]}),
        )
        .unwrap();
    // Every result asks for context usage and the applied model,
    // independently of the turns.
    assert_eq!(
        output.try_recv().unwrap()["request"]["subtype"],
        "get_context_usage"
    );
    assert_eq!(
        output.try_recv().unwrap()["request"]["subtype"],
        "get_settings"
    );
    assert_eq!(driver.activity(), "working");
    worker.lifecycle(&mut driver, &first, "completed").unwrap();
    worker
        .command(&mut driver, AgentAction::Stop, Some(&first), vec![])
        .unwrap();
    worker
        .command(
            &mut driver,
            AgentAction::Queue("late".into()),
            Some(&first),
            vec![],
        )
        .unwrap();
    assert!(output.try_recv().is_err());
    let page = page(&mut driver);
    assert!(
        live::messages(&page.entries)
            .iter()
            .any(|m| m.text.ends_with("late"))
    );
    let agent = page.state.unwrap().agent.unwrap();
    assert_eq!(agent.turn, Some(second.clone()));
    assert_eq!(agent.inbox_ack, Some([7; 32]));
    worker.lifecycle(&mut driver, &second, "completed").unwrap();
    assert_eq!(driver.activity(), "idle");
}

#[test]
fn questions_arrive_together_and_retire_tickets_on_cancel() {
    let (mut worker, mut driver, output) = fixture();
    let ask = json!({"type":"control_request","request_id":"ask","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[
        {"question":"Language?","header":"Lang","options":[{"label":"Rust","description":"fast"},{"label":"C++"}]},
        {"question":"Platform?","multiSelect":true,"options":[{"label":"Mac"},{"label":"Linux"}]}
    ]}}});
    worker.event(&mut driver, &ask).unwrap();
    let pending = page(&mut driver).state.unwrap().pending;
    let [request] = &pending[..] else {
        panic!("one request for both questions: {pending:?}")
    };
    let Question::Questions(asks) = &request.question else {
        panic!("a questions request: {request:?}")
    };
    assert_eq!(
        (
            asks[0].header.as_str(),
            asks[0].options[0].description.as_str()
        ),
        ("Lang", "fast")
    );
    assert!(!asks[0].multiple && asks[1].multiple);
    decide(
        &mut worker,
        &mut driver,
        Decision::Answers(vec![
            vec!["Rust".into()],
            vec!["Mac".into(), "Linux".into()],
        ]),
    );
    let response = output.try_recv().unwrap();
    assert_eq!(
        response["response"]["response"]["updatedInput"]["answers"],
        json!({"Language?":"Rust","Platform?":"Mac, Linux"})
    );
    // A viewer that predates the form answers once, for every question.
    worker.event(&mut driver, &ask).unwrap();
    decide(
        &mut worker,
        &mut driver,
        Decision::ClaudeReply("either".into()),
    );
    let response = output.try_recv().unwrap();
    assert_eq!(
        response["response"]["response"]["updatedInput"]["answers"],
        json!({"Language?":"either","Platform?":"either"})
    );
    // Cancel declines the whole set.
    worker.event(&mut driver, &ask).unwrap();
    decide(&mut worker, &mut driver, Decision::ClaudeDeny);
    let response = output.try_recv().unwrap();
    assert_eq!(response["response"]["response"]["behavior"], "deny");
    worker.event(&mut driver, &ask).unwrap();
    let ticket = page(&mut driver).state.unwrap().pending[0].ticket;
    worker
        .event(
            &mut driver,
            &json!({"type":"control_cancel_request","request_id":"ask"}),
        )
        .unwrap();
    worker
        .answer(ticket, Decision::Answers(vec![vec!["late".into()]; 2]))
        .unwrap();
    assert_eq!(driver.activity(), "idle");
    assert!(output.try_recv().is_err());
}

/// The requests' shape and reasons are Claude Code 2.1.357's.
#[test]
fn unclear_commands_go_back_to_the_agent_and_known_targets_to_the_user() {
    const UNCLEAR: &str = "Dangerous rm operation on 't/*': Claude Code can't follow the directory changes in this command, so it can't tell what that would remove";
    let request = |id: &str, agent: &str, kind: &str, reason: &str| {
        json!({"type":"control_request","request_id":id,"request":{"subtype":"can_use_tool","tool_name":"Bash","agent_id":agent,
            "input":{"command":"cd sub; rm -f t/*"},"decision_reason":reason,"decision_reason_type":kind}})
    };
    let (mut worker, mut driver, output) = fixture();
    let sent_back = |worker: &mut Worker, driver: &mut Driver, agent| {
        worker
            .event(driver, &request("r", agent, "safetyCheck", UNCLEAR))
            .unwrap();
        let Ok(reply) = output.try_recv() else {
            assert_eq!(driver.activity(), "approval");
            decide(worker, driver, Decision::ClaudeDeny);
            output.try_recv().unwrap();
            return false;
        };
        assert_ne!(driver.activity(), "approval");
        assert_eq!(reply["response"]["request_id"], "r");
        let response = &reply["response"]["response"];
        assert_eq!(response["behavior"], "deny");
        assert!(response["message"].as_str().unwrap().contains(UNCLEAR));
        true
    };
    // A stuck agent reaches the user, then starts over. Others keep their own
    // count.
    for expected in [true, true, false, true, true] {
        assert_eq!(sent_back(&mut worker, &mut driver, ""), expected);
    }
    assert!(sent_back(&mut worker, &mut driver, "reviewer"));
    // Old ones no longer count.
    let later = Instant::now() + REWRITE_WINDOW;
    assert!(worker.may_rewrite("", later));

    for (kind, reason) in [
        (
            "safetyCheck",
            "Dangerous rm operation on critical path: /c/",
        ),
        (
            "safetyCheck",
            "Dangerous rm operation on working directory or its ancestor: C:\\work",
        ),
        ("rule", UNCLEAR),
        ("safetyCheck", ""),
    ] {
        let (mut worker, mut driver, output) = fixture();
        worker
            .event(&mut driver, &request("r", "", kind, reason))
            .unwrap();
        assert_eq!(driver.activity(), "approval", "{kind}: {reason}");
        assert!(output.try_recv().is_err());
    }
}

#[test]
fn tool_decisions_match_request_and_require_visible_input() {
    let (mut worker, mut driver, output) = fixture();
    let mut request = json!({"type":"control_request","request_id":"tool","request":{"subtype":"can_use_tool","tool_name":"Read","input":{"file_path":"README.md"}}});
    for (decision, behavior) in [
        (Decision::ClaudeAllowOnce, "allow"),
        (Decision::ClaudeDeny, "deny"),
    ] {
        worker.event(&mut driver, &request).unwrap();
        assert_eq!(driver.activity(), "approval");
        decide(&mut worker, &mut driver, decision);
        let reply = output.try_recv().unwrap();
        assert_eq!(reply["response"]["request_id"], "tool");
        assert_eq!(reply["response"]["response"]["behavior"], behavior);
    }
    // Claude's reason for asking comes first, unless both would not fit.
    request["request"]["decision_reason"] = json!("Cannot rule out a removal.");
    for (path, explained) in [("README.md".to_owned(), true), ("a".repeat(8170), false)] {
        request["request"]["input"]["file_path"] = json!(path);
        worker.event(&mut driver, &request).unwrap();
        let pending = page(&mut driver).state.unwrap().pending;
        let Question::ClaudeTool { description, .. } = &pending[0].question else {
            panic!("a tool request: {pending:?}")
        };
        let input = request["request"]["input"].to_string();
        let expected = if explained {
            format!("Cannot rule out a removal.\n\n{input}")
        } else {
            input
        };
        assert_eq!(*description, expected);
        decide(&mut worker, &mut driver, Decision::ClaudeDeny);
        output.try_recv().unwrap();
    }
    request["request"]["input"]["file_path"] = json!("a".repeat(8192));
    worker.event(&mut driver, &request).unwrap();
    assert_eq!(output.try_recv().unwrap()["response"]["subtype"], "error");
    assert_eq!(driver.activity(), "idle");
}

#[test]
fn a_model_keeps_its_name_whichever_way_claude_lists_it() {
    let list = |fable: &str| {
        choices(&json!({"models":[
            {"value":"default","resolvedModel":"claude-opus-5-6"},
            {"value":"opus","resolvedModel":"claude-opus-5-6","supportedEffortLevels":["high"]},
            {"value":fable,"resolvedModel":"claude-fable-5-2","supportedEffortLevels":["high"]},
            {"value":"claude-fable-5-1","resolvedModel":"claude-fable-5-1"},
            {"value":"plan","resolvedModel":"claude-opus-5-6"},
            {"value":"unresolved"},
        ]}))
    };
    // Claude lists a model by its full name in a session that runs it.
    for models in [list("fable"), list("claude-fable-5-2")] {
        let names: Vec<_> = models.iter().map(|model| model.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "claude-opus-5-6",
                "claude-fable-5-2",
                "claude-fable-5-1",
                "plan",
                "unresolved"
            ]
        );
        // Older versions of Deck saved the short name.
        for saved in ["fable", "claude-fable-5-2"] {
            let saved = Selection {
                model: saved.into(),
                effort: Some("high".into()),
            };
            assert!(saved.available(Provider::Claude, &models));
            assert_eq!(saved.offered(&models), Some(&models[1]));
        }
        for unknown in ["", "fab", "claude-fable"] {
            let unknown = Selection {
                model: unknown.into(),
                effort: None,
            };
            assert_eq!(unknown.offered(&models), None);
        }
    }
    let selection = |effort: Value| {
        applied(&json!({"applied":{"model":"claude-fable-5-2","effort":effort}})).unwrap()
    };
    assert_eq!(selection(json!("high")).model, "claude-fable-5-2");
    assert_eq!(selection(json!("high")).effort.as_deref(), Some("high"));
    assert_eq!(selection(json!(null)).effort, None);
    assert_eq!(applied(&json!({})), None);
}

#[test]
fn a_scheduled_wakeup_counts_as_running_until_it_fires() {
    let (mut worker, mut driver, _output) = fixture();
    let schedule = json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"w",
        "name":"ScheduleWakeup","input":{"delaySeconds":1200,"reason":"check CI"}}]}});
    let result = json!({"type":"result"});
    worker.event(&mut driver, &schedule).unwrap();
    worker.event(&mut driver, &result).unwrap();
    let command = status(&mut driver).commands.remove(0);
    assert!(command.running);
    assert_eq!(command.title, "Scheduled wakeup. check CI");
    // Another turn before it is due changes nothing.
    worker.event(&mut driver, &result).unwrap();
    assert!(status(&mut driver).commands[0].running);
    worker.wakeup = Some(milliseconds());
    worker.event(&mut driver, &result).unwrap();
    assert!(!status(&mut driver).commands[0].running);
    let stop = json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"s",
        "name":"ScheduleWakeup","input":{"stop":true}}]}});
    worker.event(&mut driver, &schedule).unwrap();
    worker.event(&mut driver, &stop).unwrap();
    assert!(!status(&mut driver).commands[0].running);
}

// The records follow what Claude Code 2.1.354 sent for a 5 s delay: it
// clamped that to a minute and set the wakeup 110 s ahead.
#[test]
fn a_wakeup_lasts_until_claude_says_it_fired_not_until_the_requested_delay() {
    let (mut worker, mut driver, _output) = fixture();
    let result = json!({"type":"result"});
    let schedule = json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"w",
        "name":"ScheduleWakeup","input":{"delaySeconds":0,"reason":"check CI"}}]}});
    worker.event(&mut driver, &schedule).unwrap();
    worker.event(&mut driver, &result).unwrap();
    assert!(status(&mut driver).commands[0].running);
    let due = milliseconds() + 110_000;
    let accepted = json!({"type":"user","tool_use_result":{"scheduledFor":due},
        "message":{"content":[{"type":"tool_result","tool_use_id":"w","content":"Scheduled"}]}});
    worker.event(&mut driver, &accepted).unwrap();
    assert_eq!(worker.wakeup, Some(due));
    let fired = |time: u64| {
        json!({"type":"command_lifecycle","command_uuid":"fire","state":"started",
            "wakeup_source":"loop_wakeup","scheduled_for":time})
    };
    // One this wakeup replaced was already waiting to run.
    worker.event(&mut driver, &fired(due - 1)).unwrap();
    assert!(status(&mut driver).commands[0].running);
    worker.event(&mut driver, &fired(due)).unwrap();
    assert!(!status(&mut driver).commands[0].running);
}

#[test]
fn a_turn_claude_starts_itself_counts_as_running() {
    let (mut worker, mut driver, _output) = fixture();
    let init = json!({"type":"system","subtype":"init"});
    let result = json!({"type":"result"});
    // A turn for a message Deck sent is already shown as a turn.
    worker.queue.push_back("message".into());
    worker.event(&mut driver, &init).unwrap();
    worker.event(&mut driver, &result).unwrap();
    worker.queue.clear();
    let shell = json!({"type":"system","subtype":"task_started","task_id":"shell",
        "task_type":"local_bash","description":"build"});
    let done = json!({"type":"system","subtype":"task_notification","task_id":"shell",
        "status":"completed"});
    worker.event(&mut driver, &shell).unwrap();
    worker.event(&mut driver, &done).unwrap();
    let running = |driver: &mut Driver| {
        let commands = status(driver).commands;
        commands
            .into_iter()
            .filter(|work| work.running)
            .map(|work| work.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(running(&mut driver), [] as [String; 0]);
    // The finished command makes Claude continue, with no message of ours.
    worker.event(&mut driver, &init).unwrap();
    assert_eq!(running(&mut driver), [OWN_TURN]);
    worker.event(&mut driver, &result).unwrap();
    assert_eq!(running(&mut driver), [] as [String; 0]);
}

#[test]
fn a_monitor_counts_as_running() {
    let (mut worker, mut driver, _) = fixture();
    worker
        .event(
            &mut driver,
            &json!({"type":"system","subtype":"task_started","task_id":"watch",
                "task_type":"monitor","description":"Watch CI"}),
        )
        .unwrap();
    assert!(status(&mut driver).commands[0].running);
}
