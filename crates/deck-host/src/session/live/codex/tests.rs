use super::*;
use deck_protocol::live::{Action, Draft, Request, VERSION};

fn fixture() -> (Worker, Driver, Receiver<Value>) {
    let (_, input) = mpsc::sync_channel(1);
    let (write, output) = mpsc::sync_channel(8);
    let worker = Worker {
        unsubmitted: None,
        input,
        write,
        sink: Arc::default(),
        thread: "t".into(),
        model: "sample".into(),
        pending: BTreeMap::new(),
        completed: None,
        history: vec![],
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
fn inline_review_retains_the_id_of_the_outer_turn() {
    let (mut worker, mut driver, _) = fixture();
    let review = json!({"threadId":"t","turn":{"id":"review"}});
    events::response(
        &mut driver,
        &json!({"result":review}),
        CodexAction::Review,
        3,
        worker.completed.as_deref(),
    )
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
            .codex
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
        .update_codex(|state| state.submitting = true)
        .unwrap();
    for method in ["turn/started", "turn/completed"] {
        worker
            .notification(&mut driver, method, None, &turn)
            .unwrap();
    }
    events::response(
        &mut driver,
        &json!({"result":turn}),
        CodexAction::Review,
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
fn typed_approvals_never_cross_threads_and_questions_coalesce_into_one_response() {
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
    let params = json!({"threadId":"t","questions":[{"id":"first","question":"Which?"},{"id":"second","question":"Why?"}]});
    worker
        .notification(
            &mut driver,
            "item/tool/requestUserInput",
            Some(&json!("ask")),
            &params,
        )
        .unwrap();
    let tickets = worker.pending.keys().copied().collect::<Vec<_>>();
    worker
        .answer(tickets[1], Decision::CodexReply("because".into()))
        .unwrap();
    assert!(output.try_recv().is_err());
    worker
        .answer(tickets[0], Decision::CodexReply("this".into()))
        .unwrap();
    assert_eq!(
        output.try_recv().unwrap()["result"]["answers"],
        json!({"first":{"answers":["this"]},"second":{"answers":["because"]}})
    );
}

#[test]
fn only_an_accepted_turn_acknowledges_the_inbox_page() {
    let (worker, mut driver, _) = fixture();
    let command = CodexAction::Inbox([9; 32]);
    let request = worker.request(3, &command, None);
    assert_eq!(
        request["params"]["input"][0]["text"],
        deck_protocol::control::INBOX_NOTICE
    );
    events::response(
        &mut driver,
        &json!({"error":{"message":"busy"}}),
        command.clone(),
        3,
        None,
    )
    .unwrap();
    assert_eq!(
        read(&mut driver).state.unwrap().codex.unwrap().inbox_ack,
        None
    );
    events::response(
        &mut driver,
        &json!({"result":{"turn":{"id":"new"}}}),
        command,
        4,
        None,
    )
    .unwrap();
    assert_eq!(
        read(&mut driver).state.unwrap().codex.unwrap().inbox_ack,
        Some([9; 32])
    );
}

#[test]
fn commands_target_the_current_turn_and_typed_items_replay() {
    let (mut worker, mut driver, _) = fixture();
    for (action, method) in [
        (CodexAction::Review, "review/start"),
        (CodexAction::Steer("adjust".into()), "turn/steer"),
        (CodexAction::Stop, "turn/interrupt"),
        (CodexAction::Skills, "skills/list"),
        (
            CodexAction::Send {
                text: "design".into(),
                plan: true,
            },
            "turn/start",
        ),
    ] {
        let request = worker.request(3, &action, Some("turn"));
        assert_eq!(request["method"], method);
        match action {
            CodexAction::Steer(_) => assert_eq!(request["params"]["expectedTurnId"], "turn"),
            CodexAction::Stop => assert_eq!(request["params"]["turnId"], "turn"),
            CodexAction::Send { .. } => {
                assert_eq!(request["params"]["collaborationMode"]["mode"], "plan");
            }
            CodexAction::Review => {
                assert_eq!(request["params"]["target"]["type"], "uncommittedChanges");
            }
            CodexAction::Skills => assert_eq!(request["params"], json!({})),
            CodexAction::Inbox(_) => unreachable!(),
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
            .zip([ItemKind::Tool, ItemKind::Subagent, ItemKind::Review])
    {
        assert!(matches!(entry.event,Event::CodexItem{kind,..} if kind==expected));
    }
}
