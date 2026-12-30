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

fn item(id: &str, kind: ItemKind, text: &str) -> Event {
    Event::Item {
        id: id.into(),
        kind,
        text: text.into(),
    }
}

#[test]
fn transcript_keeps_dialogue_and_active_items_across_journal_rollover() {
    let mut owner = driver();
    let mut viewer = Viewer::default();
    let mut transcript = Transcript::default();
    for event in [
        item("ask", ItemKind::User, "Run it"),
        item("old", ItemKind::Command, "old command"),
        text("first"),
        item("tool", ItemKind::Command, "started"),
    ] {
        owner.publish(event).unwrap();
    }
    assert!(viewer.apply(read(&mut owner, None)));
    assert!(transcript.update(&viewer));
    for _ in 0..driver::RETAIN / PAGE - 1 {
        for _ in 0..PAGE {
            owner.update_agent(|_| {}).unwrap();
        }
        assert!(viewer.apply(read(&mut owner, viewer.cursor())));
        assert!(!transcript.update(&viewer));
        assert!(!transcript.changed());
    }
    owner.publish(text(" part")).unwrap();
    owner
        .publish(item("tool", ItemKind::Command, "done"))
        .unwrap();
    for _ in 0..PAGE - 2 {
        owner.update_agent(|_| {}).unwrap();
    }
    assert!(viewer.apply(read(&mut owner, viewer.cursor())));
    assert!(!transcript.update(&viewer));
    assert!(transcript.changed());
    let rows = transcript.messages();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].text, "Run it");
    assert_eq!(rows[1].id, 3);
    assert_eq!(rows[1].text, "first part");
    assert_eq!(rows[2].id, 4);
    assert_eq!(rows[2].text, "done");
    owner
        .publish(item("a", ItemKind::Assistant, "final"))
        .unwrap();
    assert!(viewer.apply(read(&mut owner, viewer.cursor())));
    assert!(!transcript.update(&viewer));
    let rows = transcript.messages();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].id, 3);
    assert_eq!(rows[1].text, "final");
}

#[test]
fn transcript_replays_only_unseen_fragments_until_a_gap_or_relaunch() {
    let mut owner = driver();
    let mut viewer = Viewer::default();
    let mut transcript = Transcript::default();
    owner.publish(text("one")).unwrap();
    assert!(viewer.apply(read(&mut owner, None)));
    assert!(transcript.update(&viewer));
    owner.publish(text(" two")).unwrap();
    assert!(viewer.apply(read(&mut owner, None)));
    assert!(!transcript.update(&viewer));
    assert!(!transcript.update(&viewer));
    assert!(!transcript.changed());
    assert_eq!(transcript.messages()[0].text, "one two");
    for _ in 0..driver::RETAIN {
        owner.update_agent(|_| {}).unwrap();
    }
    owner.publish(text("after gap")).unwrap();
    assert!(viewer.apply(read(&mut owner, viewer.cursor())));
    assert!(transcript.update(&viewer));
    assert_eq!(transcript.messages(), messages(viewer.entries()));
    let mut page = read(&mut owner, None);
    page.launch.generation = "relaunched".into();
    page.entries.last_mut().unwrap().event = text("new launch");
    assert!(viewer.apply(page));
    assert!(transcript.update(&viewer));
    assert_eq!(transcript.messages()[0].text, "new launch");
}

#[test]
fn transcript_bounds_a_continuous_stream_and_still_accepts_its_completion() {
    let mut owner = driver();
    let mut viewer = Viewer::default();
    let mut transcript = Transcript::default();
    owner.publish(text("prefix")).unwrap();
    assert!(viewer.apply(read(&mut owner, None)));
    assert!(transcript.update(&viewer));
    let fragment = text(&"x".repeat(8192));
    for _ in 0..driver::RETAIN / PAGE {
        for _ in 0..PAGE {
            owner.publish(fragment.clone()).unwrap();
        }
        assert!(viewer.apply(read(&mut owner, viewer.cursor())));
        assert!(!transcript.update(&viewer));
    }
    let row = &transcript.rows[0].message;
    assert_eq!(row.id, 1);
    assert_eq!(row.text.len(), driver::RETAIN * 8192);
    assert!(row.text.starts_with('x'));
    owner
        .publish(item("a", ItemKind::Assistant, "complete"))
        .unwrap();
    assert!(viewer.apply(read(&mut owner, viewer.cursor())));
    assert!(!transcript.update(&viewer));
    assert_eq!(transcript.rows.len(), 1);
    assert_eq!(transcript.rows[0].message.text, "complete");
}

#[test]
fn transcript_bounds_expired_dialogue_by_rows_and_bytes() {
    for (size, expected) in [(1, 64), (8192, 12)] {
        let mut owner = driver();
        let mut viewer = Viewer::default();
        let mut transcript = Transcript::default();
        let value = "a".repeat(size);
        for _ in 0..3 {
            for index in 0..PAGE {
                let id = format!("{}-{index}", viewer.entries().len());
                owner
                    .publish(item(&id, ItemKind::Assistant, &value))
                    .unwrap();
            }
            assert!(viewer.apply(read(&mut owner, viewer.cursor())));
            transcript.update(&viewer);
        }
        for _ in 0..driver::RETAIN / PAGE {
            for _ in 0..PAGE {
                owner.update_agent(|_| {}).unwrap();
            }
            assert!(viewer.apply(read(&mut owner, viewer.cursor())));
            assert!(!transcript.update(&viewer));
        }
        assert!(transcript.changed());
        let rows = transcript.messages();
        assert_eq!(rows.len(), expected);
        assert_eq!(rows.last().unwrap().id, 96);
        assert_eq!(transcript.indices.len(), expected);
    }
}

#[test]
fn pictures_negotiate_with_activity_only_owners_and_preserve_legacy_sequences() {
    let mut legacy = None;
    let mut old = driver();
    let mut versions = Vec::new();
    let mut viewer = Viewer::default();
    for _ in 0..2 {
        let action = Action::Read {
            after: viewer.cursor().cloned(),
        };
        let (page, _) = live_request(&mut legacy, action, |version, action| {
            versions.push(version);
            if version >= PICTURE_VERSION {
                bail!("conversation version {version}, expected 5 or 7");
            }
            let mut page = old.transact(request(action), |_| panic!(), |_, _| panic!())?;
            page.for_viewer(version);
            Ok((page, None))
        })
        .unwrap();
        assert!(viewer.apply(page));
    }
    assert_eq!(
        versions,
        [
            QUESTIONS_VERSION,
            STATUS_VERSION,
            PICTURE_VERSION,
            ACTIVITY_VERSION,
            ACTIVITY_VERSION
        ]
    );
    let mut current = driver();
    current
        .publish(Event::Item {
            id: "a".into(),
            kind: ItemKind::Image,
            text: "hash".into(),
        })
        .unwrap();
    let mut page = read(&mut current, None);
    page.for_viewer(PICTURE_VERSION);
    assert_eq!(messages(&page.entries)[0].role, "Image");
    let sequence = page.entries[0].sequence;
    for version in [ACTIVITY_VERSION, VERSION] {
        let mut legacy = page.clone();
        legacy.for_viewer(version);
        assert_eq!(messages(&legacy.entries)[0].text, "[Attachment]");
        assert_eq!(legacy.entries[0].sequence, sequence);
    }
}

#[test]
fn the_latest_status_outlives_eviction_and_reaches_only_new_viewers() {
    let mut owner = driver();
    let status = |used| Status {
        context: Some(ContextUse { used, window: 1000 }),
        subagents: vec![Work {
            id: "thread".into(),
            title: "review".into(),
            running: true,
            started: Some(1),
            finished: None,
        }],
        commands: Vec::new(),
    };
    owner.status(status(10)).unwrap();
    // An unchanged snapshot is not published again.
    owner.status(status(10)).unwrap();
    owner.status(status(250)).unwrap();
    for index in 0..driver::RETAIN * 2 {
        owner
            .publish(item(&index.to_string(), ItemKind::Tool, "x"))
            .unwrap();
    }
    // A fresh viewer attaches to the whole retained journal, newest first.
    let mut pages = vec![read(&mut owner, None)];
    while let Some(last) = pages.last().filter(|page| page.older)
        && let Some(first) = last.entries.first()
    {
        let before = Cursor {
            draft_revision: 0,
            launch: last.launch.clone(),
            sequence: first.sequence,
        };
        let page = owner
            .transact(
                request(Action::Older { before }),
                |_| panic!(),
                |_, _| panic!(),
            )
            .unwrap();
        if page.entries.is_empty() {
            break;
        }
        pages.push(page);
    }
    let mut viewer = Viewer::default();
    assert!(viewer.attach(pages));
    assert_eq!(viewer.status(), Some(&status(250)));
    assert_eq!(viewer.status().unwrap().context.unwrap().percent(), 25);
    owner
        .publish(item("picture", ItemKind::Image, "hash"))
        .unwrap();
    let mut page = read(&mut owner, None);
    let sequences: Vec<u64> = page.entries.iter().map(|entry| entry.sequence).collect();
    page.for_viewer(STATUS_VERSION);
    assert!(
        messages(&page.entries)
            .iter()
            .any(|row| row.role == "Image")
    );
    for version in [PICTURE_VERSION, ACTIVITY_VERSION, VERSION] {
        let mut older = page.clone();
        older.for_viewer(version);
        assert!(
            older
                .entries
                .iter()
                .all(|entry| !matches!(entry.event, Event::Status(_)))
        );
        let kept: Vec<u64> = older.entries.iter().map(|entry| entry.sequence).collect();
        assert_eq!(kept, sequences);
    }
    assert!(
        owner
            .status(Status {
                subagents: vec![Work {
                    id: String::new(),
                    title: String::new(),
                    running: true,
                    started: None,
                    finished: None,
                }],
                ..Status::default()
            })
            .is_err()
    );
}

#[test]
fn questions_reach_old_viewers_as_one_prompt_their_reply_answers() {
    let ask = |question: &str, multiple| Ask {
        header: String::new(),
        question: question.into(),
        options: vec![Choice {
            label: "Yes".into(),
            description: "do it".into(),
        }],
        multiple,
    };
    let mut owner = driver();
    for invalid in [
        Vec::new(),
        vec![ask(" ", false)],
        vec![ask("Why?", false); MAX_QUESTIONS + 1],
    ] {
        assert!(owner.ask(Question::Questions(invalid)).is_err());
    }
    let ticket = owner
        .ask(Question::Questions(vec![
            ask("Go?", false),
            ask("Where?", true),
        ]))
        .unwrap();
    let mut page = read(&mut owner, None);
    page.for_viewer(STATUS_VERSION);
    let legacy = Question::CodexInput {
        prompt: "Go?\nYes  do it\nWhere?\nYes  do it".into(),
    };
    assert_eq!(page.state.unwrap().pending[0].question, legacy);
    assert_eq!(page.entries.last().unwrap().event, Event::Requested(legacy));
    let answer = |owner: &mut Driver, decision| {
        let mut dispatched = None;
        let result = owner.transact(
            request(Action::Answer {
                launch: launch(),
                ticket,
                decision,
            }),
            |_| panic!(),
            |_, decision| {
                dispatched = Some(decision);
                Ok(())
            },
        );
        result.map(|_| dispatched)
    };
    for wrong in [
        Decision::Answers(vec![vec!["Yes".into()]]),
        Decision::Answers(vec![vec!["Yes".into(), "No".into()], vec!["Yes".into()]]),
        Decision::Answers(vec![vec![" ".into()], vec!["Yes".into()]]),
        Decision::Answers(vec![
            vec!["Yes".into()],
            vec!["a".repeat(driver::MAX_ITEM), "b".into()],
        ]),
        Decision::ClaudeReply("Yes".into()),
        // Cancel must use this provider's own decline.
        Decision::ClaudeDeny,
        Decision::CodexAccept,
    ] {
        assert!(answer(&mut owner, wrong).is_err());
    }
    let dispatched = answer(&mut owner, Decision::CodexReply("Sure".into())).unwrap();
    let both = Decision::Answers(vec![vec!["Sure".into()]; 2]);
    assert_eq!(dispatched, Some(both.clone()));
    let mut page = read(&mut owner, None);
    let resolved = Event::Resolved {
        ticket,
        outcome: Outcome::Answered(both),
    };
    assert_eq!(page.entries.last().unwrap().event, resolved);
    page.for_viewer(STATUS_VERSION);
    assert_eq!(
        page.entries.last().unwrap().event,
        Event::Resolved {
            ticket,
            outcome: Outcome::Answered(Decision::CodexReply("Sure\nSure".into())),
        }
    );
}

#[test]
fn a_long_legacy_reply_answers_every_question_of_a_full_set() {
    let mut owner = driver();
    let ask = Ask {
        header: String::new(),
        question: "Why?".into(),
        options: Vec::new(),
        multiple: false,
    };
    let mut questions = vec![ask; MAX_QUESTIONS];
    for (index, ask) in questions.iter_mut().enumerate() {
        ask.question = format!("Why {index}?");
    }
    let ticket = owner.ask(Question::Questions(questions)).unwrap();
    // Each answer is within one item; repeated for every question, the set
    // is not.
    let reply = "a".repeat(driver::MAX_ITEM / 4);
    let mut dispatched = None;
    owner
        .transact(
            request(Action::Answer {
                launch: launch(),
                ticket,
                decision: Decision::CodexReply(reply.clone()),
            }),
            |_| panic!(),
            |_, decision| {
                dispatched = Some(decision);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        dispatched,
        Some(Decision::Answers(vec![vec![reply]; MAX_QUESTIONS]))
    );
}

#[test]
fn a_legacy_owner_cannot_hide_activity_after_a_session_restart() {
    let mut legacy = None;
    let mut old = driver();
    let mut viewer = Viewer::default();
    let mut versions = Vec::new();
    for _ in 0..2 {
        let action = Action::Read {
            after: viewer.cursor().cloned(),
        };
        let (page, _) = live_request(&mut legacy, action, |version, action| {
            versions.push(version);
            if version != VERSION {
                bail!("Restart session (conversation version {version}, expected 5)");
            }
            let page = old.transact(request(action), |_| panic!(), |_, _| panic!())?;
            Ok((page, None))
        })
        .unwrap();
        assert!(viewer.apply(page));
    }
    assert_eq!(
        versions,
        [
            QUESTIONS_VERSION,
            STATUS_VERSION,
            PICTURE_VERSION,
            ACTIVITY_VERSION,
            VERSION,
            VERSION
        ]
    );
    let mut next = Driver::new(
        Launch {
            generation: "new".into(),
            ..launch()
        },
        Draft::default(),
        true,
    );
    next.update_agent(|s| s.turn = Some("active".into()))
        .unwrap();
    next.start_tool("cmd", Phase::Command);
    let action = Action::Read {
        after: viewer.cursor().cloned(),
    };
    let (page, _) = live_request(&mut legacy, action, |version, action| {
        let mut page = next.transact(Request { version, action }, |_| panic!(), |_, _| panic!())?;
        page.for_viewer(version);
        Ok((page, None))
    })
    .unwrap();
    assert!(viewer.apply(page));
    assert_eq!(viewer.phase(), Phase::Command);
}

#[test]
fn a_long_running_phase_survives_journal_eviction_and_duplicate_tool_starts() {
    let mut driver = driver();
    driver
        .update_agent(|s| s.turn = Some("active".into()))
        .unwrap();
    driver.start_tool("cmd", Phase::Command);
    driver.start_tool("read", Phase::Reading);
    driver.start_tool("cmd", Phase::Command);
    let mut viewer = Viewer::default();
    assert!(viewer.apply(read(&mut driver, None)));
    assert_eq!(viewer.phase(), Phase::Reading);
    driver.finish_tool("read");
    for _ in 0..driver::RETAIN {
        driver
            .publish(Event::Unsupported("extension".into()))
            .unwrap();
    }
    let page = read(&mut driver, viewer.cursor());
    assert!(page.reset && page.truncated);
    assert!(viewer.apply(page));
    assert_eq!(viewer.phase(), Phase::Command);
    driver.finish_tool("cmd");
    assert!(viewer.apply(read(&mut driver, viewer.cursor())));
    assert_eq!(viewer.phase(), Phase::WaitingForResponse);
}

#[test]
fn phase_updates_replay_without_resetting_the_turn_or_exposing_new_events_to_older_clients() {
    let mut driver = driver();
    driver
        .update_agent(|state| state.turn = Some("turn".into()))
        .unwrap();
    driver.start_tool("cmd", Phase::Command);
    driver
        .publish(Event::Item {
            id: "cmd".into(),
            kind: ItemKind::Command,
            text: "echo hi".into(),
        })
        .unwrap();
    let mut page = read(&mut driver, None);
    let mut viewer = Viewer::default();
    assert!(viewer.apply(page.clone()));
    assert_eq!(viewer.phase(), Phase::Command);
    assert!(page.turn_seconds.is_some());
    page.for_viewer(VERSION);
    assert!(page.entries.iter().all(|e| matches!(
        e.event,
        Event::AgentChanged
            | Event::Item {
                kind: ItemKind::Tool,
                ..
            }
    )));
    driver.finish_tool("cmd");
    let update = read(&mut driver, viewer.cursor());
    assert!(update.state.is_none());
    assert!(viewer.apply(update));
    assert_eq!(viewer.phase(), Phase::WaitingForResponse);
    driver.update_agent(|state| state.turn = None).unwrap();
    assert!(read(&mut driver, None).turn_seconds.is_none());
    driver
        .update_agent(|state| state.turn = Some("next".into()))
        .unwrap();
    driver.phase(Phase::Thinking);
    driver.finish_tool("cmd");
    assert!(viewer.apply(read(&mut driver, None)));
    assert_eq!(viewer.phase(), Phase::Thinking);
}

#[test]
fn a_restored_choice_applies_only_to_a_new_turn_with_an_available_model_and_effort() {
    let saved = Selection {
        model: "sonnet".into(),
        effort: Some("high".into()),
    };
    let mut agent = AgentState {
        models: vec![Model {
            name: saved.model.clone(),
            efforts: vec!["high".into()],
            ..Model::default()
        }],
        ..AgentState::default()
    };
    let submit = |agent: &AgentState| agent.submission(Provider::Claude, Some(&saved));
    assert_eq!(submit(&agent).unwrap().selection.as_ref(), Some(&saved));
    agent.selected = saved.clone();
    assert_eq!(submit(&agent).unwrap().selection.as_ref(), Some(&saved));
    agent.models[0].efforts.clear();
    assert!(submit(&agent).is_err());
    agent.models.clear();
    assert!(submit(&agent).is_err());
    agent.turn = Some("active".into());
    assert_eq!(submit(&agent).unwrap().selection, None);
}

#[test]
fn model_and_effort_must_be_advertised_together() {
    let mut driver = driver();
    driver
        .update_agent(|state| {
            state.models = vec![Model {
                name: "fast".into(),
                efforts: vec!["low".into()],
                ..Model::default()
            }];
        })
        .unwrap();
    let send = |model: &str, effort: Option<&str>| AgentAction::Send {
        text: "start".into(),
        selection: Some(Selection {
            model: model.into(),
            effort: effort.map(str::to_owned),
        }),
    };
    for invalid in [
        send("unknown", Some("low")),
        send("fast", Some("high")),
        send("fast", None),
    ] {
        assert!(
            driver
                .control(&launch(), 0, invalid, |_, _| panic!())
                .is_err()
        );
    }
    let valid = send("fast", Some("low"));
    driver
        .control(&launch(), 0, valid.clone(), |command, _| {
            assert_eq!(command, valid);
            Ok(())
        })
        .unwrap();
}

#[test]
fn controls_are_fenced_by_launch_and_revision_but_not_text_deltas() {
    let mut driver = driver();
    let send = AgentAction::Send {
        selection: None,
        text: "start".into(),
    };
    let mut stale = launch();
    stale.generation = "previous".into();
    assert!(
        driver
            .control(&stale, 0, send.clone(), |_, _| panic!())
            .is_err()
    );
    driver
        .control(&launch(), 0, send.clone(), |_, turn| {
            assert!(turn.is_none());
            Ok(())
        })
        .unwrap();
    assert!(driver.control(&launch(), 0, send, |_, _| panic!()).is_err());
    driver
        .update_agent(|state| {
            state.turn = Some("first".into());
            state.submitting = false;
        })
        .unwrap();
    driver.publish(text("running")).unwrap();
    let revision = read(&mut driver, None)
        .state
        .unwrap()
        .agent
        .unwrap()
        .revision;
    let ticket = driver
        .ask(Question::CodexInput {
            prompt: "Which one?".into(),
        })
        .unwrap();
    assert_eq!(driver.activity(), "approval");
    assert!(
        driver
            .control(
                &launch(),
                revision,
                AgentAction::Steer("change".into()),
                |_, _| panic!()
            )
            .is_err()
    );
    driver.cancel(ticket);
    driver.publish(text("more")).unwrap();
    driver
        .control(
            &launch(),
            revision,
            AgentAction::Steer("change".into()),
            |_, turn| {
                assert_eq!(turn.as_deref(), Some("first"));
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(driver.activity(), "working");
    driver
        .update_agent(|state| {
            state.turn = None;
            state.submitting = false;
        })
        .unwrap();
    assert!(
        driver
            .control(&launch(), revision, AgentAction::Stop, |_, _| panic!())
            .is_err()
    );
    assert_eq!(driver.activity(), "idle");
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
        draft_revision: 0,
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
            draft_revision: 0,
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
        draft_revision: 0,
        sequence: 1001,
        launch: launch(),
    };
    stale.launch.generation = "old".into();
    assert!(read(&mut driver, Some(&stale)).reset);
}

#[test]
fn unsent_approval_remains_answerable() {
    let mut driver = driver();
    let ticket = driver
        .ask(Question::CodexCommand {
            command: "compile".into(),
        })
        .unwrap();
    let answer = request(Action::Answer {
        launch: launch(),
        ticket,
        decision: Decision::CodexDecline,
    });
    assert!(
        driver
            .transact(
                answer.clone(),
                |_| panic!(),
                |_, _| Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into())
            )
            .is_err()
    );
    assert_eq!(driver.activity(), "approval");
    driver
        .transact(answer, |_| panic!(), |_, _| Ok(()))
        .unwrap();
    assert_eq!(driver.activity(), "idle");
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
            draft: Draft {
                revision: 0,
                text,
                images: vec![],
            },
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

#[test]
fn failed_enqueue_never_discards_the_draft_left_on_disk() {
    for rollback in [false, true] {
        let mut driver = driver();
        let edit = Edit {
            launch: launch(),
            draft: Draft {
                text: "latest".into(),
                ..Draft::default()
            },
            uploads: vec![],
            submit: Some(Submission {
                revision: 0,
                selection: None,
            }),
        };
        let result = driver.compose(
            edit,
            move |_, pending| {
                assert!(pending != DraftWrite::Accepted);
                ensure!(pending == DraftWrite::Unconfirmed || rollback, "disk full");
                Ok(())
            },
            |_, _| bail!("queue full"),
        );
        assert!(result.is_err());
        let state = read(&mut driver, None).state.unwrap();
        assert!(!state.agent.unwrap().submitting);
        if rollback {
            assert_eq!(state.draft, Draft::default());
        } else {
            assert_eq!(state.draft.text, "latest");
            assert_eq!(state.draft.revision, 2);
        }
    }
}

#[test]
fn frequent_autosaves_never_evict_transcript_or_replay_it_with_a_receipt() {
    let mut driver = driver();
    driver.publish(text("first reply")).unwrap();
    let mut viewer = Viewer::default();
    assert!(viewer.apply(read(&mut driver, None)));
    for revision in 0..1024 {
        let edit = Edit {
            launch: launch(),
            draft: Draft {
                revision,
                text: revision.to_string(),
                images: vec![],
            },
            uploads: vec![],
            submit: None,
        };
        let receipt = driver
            .compose(edit, |_, _| Ok(()), |_, _| panic!())
            .unwrap();
        assert_eq!(receipt.entries.len(), 0);
    }
    let page = read(&mut driver, viewer.cursor());
    assert!(!page.reset);
    assert_eq!(page.entries.len(), 0);
    assert!(viewer.apply(page));
    assert_eq!(viewer.state().unwrap().draft.text, "1023");
    assert_eq!(
        read(&mut driver, None).entries[0].event,
        text("first reply")
    );
    assert!(read(&mut driver, viewer.cursor()).state.is_none());
}
#[test]
fn dictation_cannot_answer_a_question_replay_or_cross_a_restart() {
    let mut owner = driver();
    let mut cursor = Cursor {
        launch: launch(),
        draft_revision: 0,
        sequence: 0,
    };
    let commit = |cursor: &Cursor| {
        request(Action::Dictate {
            cursor: cursor.clone(),
            draft: Draft {
                revision: cursor.draft_revision,
                text: "日本語".into(),
                images: vec![],
            },
        })
    };
    let ticket = owner
        .ask(Question::CodexInput {
            prompt: "Allow?".into(),
        })
        .unwrap();
    assert!(
        owner
            .transact(commit(&cursor), |_| panic!(), |_, _| panic!())
            .is_err()
    );
    owner.cancel(ticket);
    assert!(
        owner
            .transact(commit(&cursor), |_| panic!(), |_, _| panic!())
            .is_err()
    );
    cursor.sequence = read(&mut owner, None).entries.last().unwrap().sequence;
    let mut stale = cursor.clone();
    stale.launch.generation = "previous".into();
    assert!(
        owner
            .transact(commit(&stale), |_| panic!(), |_, _| panic!())
            .is_err()
    );
    let receipt = owner
        .transact(commit(&cursor), |_| Ok(()), |_, _| panic!())
        .unwrap();
    assert_eq!(receipt.entries, []);
    let update = read(&mut owner, Some(&cursor));
    assert_eq!(update.entries, []);
    assert_eq!(update.state.unwrap().draft, receipt.state.unwrap().draft);
    assert!(
        owner
            .transact(commit(&cursor), |_| panic!(), |_, _| panic!())
            .is_err()
    );
    assert_eq!(owner.draft().text, "日本語");
}

#[test]
fn only_an_older_version_of_the_same_model_has_a_newer_one() {
    let models: Vec<_> = [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "gpt-6.1-sol",
        "gpt-6-astra",
        "gpt-6-luna",
        "gpt-5.6-luna",
        "claude-opus-5-6",
        "claude-opus-5",
        "claude-opus-4-10",
        "claude-opus-4-8[1m]",
        "claude-haiku-4-5-20251001",
        "claude-haiku-5-5",
        "opus[1m]",
    ]
    .into_iter()
    .map(|name| Model {
        name: name.into(),
        ..Model::default()
    })
    .collect();
    let newer = |name| newer_version(name, &models).map(|model| model.name.as_str());

    for current in [
        "gpt-6.3-astra",
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "gpt-6-luna",
        "claude-opus-5-6",
        "claude-opus-5-6[1m]",
        "claude-haiku-5-5",
        "claude-mythos-5-1",
        "opus",
        "opus[1m]",
        "",
    ] {
        assert_eq!(newer(current), None, "{current}");
    }
    for (older, newest) in [
        ("gpt-6.2-astra", "gpt-6.3-astra"),
        ("gpt-6-astra", "gpt-6.3-astra"),
        ("gpt-6.1-sol", "gpt-6.2-sol"),
        ("gpt-5.6-luna", "gpt-6-luna"),
        ("claude-opus-5", "claude-opus-5-6"),
        ("claude-opus-4-8[1m]", "claude-opus-5-6"),
        ("claude-haiku-4-5-20251001", "claude-haiku-5-5"),
        // No longer offered at all.
        ("claude-opus-4-1", "claude-opus-5-6"),
    ] {
        assert_eq!(newer(older), Some(newest), "{older}");
    }
    let mut old = models;
    old.retain(|model| model.name.starts_with("claude-opus-4"));
    assert_eq!(
        newer_version("claude-opus-4-8", &old).map(|model| model.name.as_str()),
        Some("claude-opus-4-10")
    );
}
