use super::*;

fn launch() -> Launch {
    Launch {
        provider: Provider::Codex,
        conversation: "thread".into(),
        generation: "launch".into(),
    }
}

fn driver() -> Driver {
    Driver::new(launch(), Draft::default(), true)
}

fn request(action: Action) -> Request {
    Request {
        version: VERSION,
        action,
    }
}

fn read(driver: &mut Driver, after: Option<&Cursor>) -> Page {
    driver
        .transact(
            request(Action::Read {
                after: after.cloned(),
            }),
            |_| panic!(),
            |_, _| panic!(),
        )
        .unwrap()
}

fn text(value: &str) -> Event {
    Event::Text {
        item: "a".into(),
        delta: value.into(),
    }
}

#[test]
fn published_fragments_are_immutable_across_viewers_and_tool_transitions() {
    let mut driver = driver();
    let mut viewer = Viewer::default();
    driver.publish(text("ab")).unwrap();
    driver.publish(text("音")).unwrap();
    assert!(viewer.apply(read(&mut driver, None)));
    assert_eq!(viewer.entries()[0].event, text("ab音"));
    let cursor = viewer.cursor().unwrap().clone();
    driver.publish(text("d")).unwrap();
    let ticket = driver
        .ask(Question::CodexCommand {
            command: "test".into(),
        })
        .unwrap();
    driver.publish(text("e")).unwrap();
    let delta = read(&mut driver, Some(&cursor));
    assert_eq!(delta.entries.len(), 3);
    assert!(viewer.apply(delta.clone()));
    assert!(!viewer.apply(delta));
    assert_eq!(viewer.state().unwrap().pending[0].ticket, ticket);
    assert_eq!(viewer.entries(), read(&mut driver, None).entries);
    let unchanged = read(&mut driver, viewer.cursor());
    assert!(unchanged.entries.is_empty() && unchanged.state.is_none() && !unchanged.reset);
    driver.cancel(ticket);
    assert!(viewer.apply(read(&mut driver, viewer.cursor())));
    assert_eq!(viewer.state().unwrap().pending, []);
    assert!(
        driver
            .transact(
                request(Action::Answer {
                    launch: launch(),
                    ticket,
                    decision: Decision::CodexAccept
                }),
                |_| panic!(),
                |_, _| panic!()
            )
            .is_err()
    );
}

#[test]
fn gaps_and_new_launches_reset_with_pending_actions_even_after_eviction() {
    let mut driver = driver();
    let ticket = driver
        .ask(Question::CodexCommand {
            command: "test".into(),
        })
        .unwrap();
    let initial = Cursor {
        launch: launch(),
        sequence: ticket,
    };
    for i in 0..1000 {
        driver
            .publish(Event::CodexPlan {
                turn: "a".into(),
                plan: i.to_string(),
            })
            .unwrap();
    }
    let mut page = read(&mut driver, Some(&initial));
    assert!(page.reset && page.truncated && page.older);
    assert_eq!(page.entries.len(), PAGE);
    assert_eq!(page.state.as_ref().unwrap().pending[0].ticket, ticket);
    let mut count = 0;
    while page.older {
        let first = page.entries[0].sequence;
        let before = Cursor {
            sequence: first,
            launch: launch(),
        };
        page = driver
            .transact(
                request(Action::Older { before }),
                |_| panic!(),
                |_, _| panic!(),
            )
            .unwrap();
        assert_eq!(page.entries.last().unwrap().sequence + 1, first);
        assert!(page.state.is_none());
        count += 1;
        assert!(count < 32);
    }
    assert!(count > 0 && page.truncated);
    let mut stale = Cursor {
        sequence: 1001,
        launch: launch(),
    };
    stale.launch.generation = "old".into();
    assert!(read(&mut driver, Some(&stale)).reset);
}

#[test]
fn a_lost_answer_cannot_be_dispatched_twice() {
    let mut driver = driver();
    assert!(
        driver
            .ask(Question::ClaudeTool {
                name: "Write".into(),
                description: String::new()
            })
            .is_err()
    );
    let ticket = driver
        .ask(Question::CodexCommand {
            command: "test".into(),
        })
        .unwrap();
    let answer = |decision| {
        request(Action::Answer {
            launch: launch(),
            ticket,
            decision,
        })
    };
    assert!(
        driver
            .transact(
                answer(Decision::ClaudeAllowOnce),
                |_| panic!(),
                |_, _| panic!()
            )
            .is_err()
    );
    assert!(
        driver
            .transact(
                answer(Decision::CodexDecline),
                |_| panic!(),
                |_, _| bail!("lost")
            )
            .is_err()
    );
    assert!(
        driver
            .transact(answer(Decision::CodexAccept), |_| panic!(), |_, _| panic!())
            .is_err()
    );
    let page = read(&mut driver, None);
    assert_eq!(page.state.unwrap().pending, []);
    assert_eq!(
        page.entries.last().unwrap().event,
        Event::Resolved {
            ticket,
            outcome: Outcome::Unconfirmed
        }
    );
}

#[test]
fn draft_save_failures_and_stale_edits_do_not_change_the_revision() {
    let mut driver = driver();
    let edit = |launch, text| {
        request(Action::Save {
            launch,
            draft: Draft { revision: 0, text },
        })
    };
    let mut wrong = launch();
    wrong.conversation = "other".into();
    assert!(
        driver
            .transact(edit(wrong, "x".into()), |_| panic!(), |_, _| panic!())
            .is_err()
    );
    assert!(
        driver
            .transact(
                edit(launch(), "a".repeat(MAX_DRAFT + 1)),
                |_| panic!(),
                |_, _| panic!()
            )
            .is_err()
    );
    assert!(
        driver
            .transact(
                edit(launch(), "a".into()),
                |_| bail!("disk full"),
                |_, _| panic!()
            )
            .is_err()
    );
    assert_eq!(
        read(&mut driver, None).state.unwrap().draft,
        Draft::default()
    );
    let saved = driver
        .transact(edit(launch(), "b".into()), |_| Ok(()), |_, _| panic!())
        .unwrap();
    assert!(
        driver
            .transact(edit(launch(), "c".into()), |_| panic!(), |_, _| panic!())
            .is_err()
    );
    assert_eq!(read(&mut driver, None), saved);
}
