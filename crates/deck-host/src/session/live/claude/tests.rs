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
fn result_preserves_queued_turn_and_late_stop_cannot_interrupt_it() {
    let (mut worker, mut driver, output) = fixture();
    worker
        .command(&mut driver, AgentAction::Inbox([7; 32]), None, vec![])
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
