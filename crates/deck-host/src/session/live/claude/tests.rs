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
        unsubmitted: None,
        pending: BTreeMap::new(),
        queue: VecDeque::new(),
        inflight: None,
        interrupted: false,
        blocks: BTreeMap::new(),
    };
    (worker, Driver::new(launch, Draft::default(), true), output)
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
    driver
        .transact(
            live::Request {
                version: VERSION,
                action: Action::Answer {
                    launch: page.launch,
                    ticket,
                    decision: decision.clone(),
                },
            },
            |_| panic!(),
            |_, _| Ok(()),
        )
        .unwrap();
    worker.answer(driver, ticket, decision).unwrap();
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
        deck_protocol::control::INBOX_NOTICE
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
fn questions_collect_each_answer_and_retire_tickets_on_cancel() {
    let (mut worker, mut driver, output) = fixture();
    let ask = json!({"type":"control_request","request_id":"ask","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"Language?"},{"question":"Platform?"}]}}});
    worker.event(&mut driver, &ask).unwrap();
    decide(
        &mut worker,
        &mut driver,
        Decision::ClaudeReply("Rust".into()),
    );
    assert!(output.try_recv().is_err());
    decide(
        &mut worker,
        &mut driver,
        Decision::ClaudeReply("Mac".into()),
    );
    let response = output.try_recv().unwrap();
    assert_eq!(
        response["response"]["response"]["updatedInput"]["answers"],
        json!({"Language?":"Rust","Platform?":"Mac"})
    );
    worker.event(&mut driver, &ask).unwrap();
    let ticket = page(&mut driver).state.unwrap().pending[0].ticket;
    worker
        .event(
            &mut driver,
            &json!({"type":"control_cancel_request","request_id":"ask"}),
        )
        .unwrap();
    worker
        .answer(&mut driver, ticket, Decision::ClaudeReply("late".into()))
        .unwrap();
    assert_eq!(driver.activity(), "idle");
    assert!(output.try_recv().is_err());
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
    request["request"]["input"]["file_path"] = json!("a".repeat(8192));
    worker.event(&mut driver, &request).unwrap();
    assert_eq!(output.try_recv().unwrap()["response"]["subtype"], "error");
    assert_eq!(driver.activity(), "idle");
}
