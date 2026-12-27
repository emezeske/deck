use super::*;
use deck_protocol::control::Project;
use projects::git;

fn checkout(root: &Path) -> Checkout {
    Checkout {
        path: root.canonicalize().unwrap().display().to_string(),
        project: Project {
            id: "test".into(),
            name: "sample".into(),
            remote: None,
            worktree: "main".into(),
        },
    }
}

fn baseline(repo: &Path) {
    fs::create_dir(repo).unwrap();
    git(repo, &["init", "-q"]).unwrap();
    fs::write(repo.join("a"), b"one\n2\n3\n4\n5\n6\n7\n8\n9\nten\n").unwrap();
    fs::write(repo.join("remove"), b"remove").unwrap();
    git(repo, &["add", "."]).unwrap();
    commit(repo);
}

fn commit(repo: &Path) {
    git(
        repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "base",
        ],
    )
    .unwrap();
}

#[test]
fn checked_rounds_preserve_staging_and_independent_edits() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let target = dir.path().join("target");
    let state = dir.path().join("state");
    baseline(&source);
    git(dir.path(), &["clone", "-q", "source", "target"]).unwrap();
    let a = checkout(&source);
    let b = checkout(&target);
    let send = |patch: &Patch, reverse, dry_run| {
        deliver(
            &b,
            &state,
            &id_of(patch).unwrap(),
            patch,
            reverse,
            dry_run,
            false,
        )
    };
    fs::write(source.join("a"), "staged\n").unwrap();
    git(&source, &["add", "a"]).unwrap();
    fs::write(source.join("a"), "changed\n2\n3\n4\n5\n6\n7\n8\n9\nten\n").unwrap();
    fs::write(source.join("run me"), "#!/bin/sh\n").unwrap();
    fs::write(source.join("binary"), [0, 1, 255]).unwrap();
    fs::remove_file(source.join("remove")).unwrap();
    fs::write(target.join("a"), "one\n2\n3\n4\n5\n6\n7\n8\n9\nother\n").unwrap();
    git(&target, &["add", "a"]).unwrap();
    let indexes = || [&source, &target].map(|p| fs::read(p.join(".git/index")).unwrap());
    let saved = indexes();
    let patch = prepare(&a, vec![], None, false).unwrap();
    assert_eq!(send(&patch, false, true).unwrap(), "Would apply");
    assert!(!target.join("binary").exists());
    send(&patch, false, false).unwrap();
    assert_eq!(send(&patch, false, false).unwrap(), "Already applied");
    assert_eq!(fs::read(target.join("binary")).unwrap(), [0, 1, 255]);
    assert!(!target.join("remove").exists());
    assert!(
        fs::read_to_string(target.join("a"))
            .unwrap()
            .contains("other")
    );
    assert!(
        fs::read_to_string(target.join("a"))
            .unwrap()
            .starts_with("changed")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_ne!(
            fs::metadata(target.join("run me"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
    }
    send(&patch, true, false).unwrap();
    assert!(target.join("remove").exists());
    assert!(!target.join("binary").exists());
    assert!(
        fs::read_to_string(target.join("a"))
            .unwrap()
            .starts_with("one")
    );
    fs::write(target.join("a"), "conflict\n").unwrap();
    assert!(send(&patch, false, false).is_err());
    assert!(!target.join("binary").exists());
    assert_eq!(saved, indexes());
}

#[test]
fn marked_file_requires_the_earlier_round() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("checkout");
    baseline(&repo);
    let item = checkout(&repo);
    fs::write(repo.join("a"), "round one\n").unwrap();
    let mark = prepare(&item, vec![], None, true).unwrap();
    fs::write(repo.join("a"), "round two\n").unwrap();
    fs::write(repo.join("other"), "not sent").unwrap();
    let patch = prepare(&item, vec!["a".into()], Some(("r1".into(), mark)), false).unwrap();
    assert_eq!(patch.paths, ["a"]);
    fs::write(repo.join("a"), "missing\n").unwrap();
    assert!(plan(&item, &patch, &patch.head, false).is_err());
    fs::write(repo.join("a"), "round one\n").unwrap();
    let receipt = plan(&item, &patch, &patch.head, false).unwrap();
    assert!(receipt.edits[0].bytes.starts_with(b"round two"));
    assert!(mark_path(dir.path(), "../escape").is_err());
}

#[test]
fn a_conflicting_hunk_cannot_move_to_another_copy_of_the_same_block() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("checkout");
    baseline(&repo);
    let item = checkout(&repo);
    let block = "0\n1\n2\n3\nold\n5\n6\n7\n8\n";
    let original = block.repeat(2);
    fs::write(repo.join("a"), &original).unwrap();
    git(&repo, &["add", "a"]).unwrap();
    commit(&repo);
    fs::write(repo.join("a"), original.replacen("old", "new", 1)).unwrap();
    let patch = prepare(&item, vec![], None, false).unwrap();
    let conflicting = original.replacen("old", "conflict", 1);
    fs::write(repo.join("a"), &conflicting).unwrap();
    let error = plan(&item, &patch, &patch.head, false).err().unwrap();
    assert!(error.to_string().contains("conflicts"), "{error:#}");
    assert_eq!(fs::read_to_string(repo.join("a")).unwrap(), conflicting);
    let moved = format!("{block}{}", block.replace("old", "new"));
    fs::write(repo.join("a"), &moved).unwrap();
    let error = plan(&item, &patch, &patch.head, true).err().unwrap();
    assert!(error.to_string().contains("conflicts"), "{error:#}");
    assert_eq!(fs::read_to_string(repo.join("a")).unwrap(), moved);
}

#[test]
fn interrupted_mark_delivery_resumes_only_its_own_files_and_reverses() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("checkout");
    baseline(&repo);
    let item = checkout(&repo);
    let state = dir.path().join("state");
    let first = repo.join("added");
    let last = repo.join("remove");
    fs::write(&first, "prior").unwrap();
    fs::remove_file(&last).unwrap();
    let mark = prepare(&item, vec![], None, true).unwrap();
    fs::remove_file(&first).unwrap();
    fs::write(&last, "returned").unwrap();
    let patch = prepare(&item, vec![], Some(("one".into(), mark)), false).unwrap();
    let id = id_of(&patch).unwrap();
    let send = |reverse| deliver(&item, &state, &id, &patch, reverse, false, false);
    fs::write(&first, "prior").unwrap();
    fs::remove_file(&last).unwrap();
    let mut receipt = plan(&item, &patch, &patch.head, false).unwrap();
    fs::write(&last, "independent").unwrap();
    let journal = state.join(format!("{id}.receipt"));
    assert!(publish(&transfer::root(&item).unwrap(), &mut receipt, &journal).is_err());
    assert!(!first.exists());
    assert!(send(true).is_err());
    assert!(send(false).is_err());
    assert_eq!(fs::read(&last).unwrap(), b"independent");
    fs::remove_file(&last).unwrap();
    assert_eq!(send(false).unwrap(), "Applied");
    assert_eq!(fs::read(&last).unwrap(), b"returned");
    assert_eq!(send(true).unwrap(), "Reversed");
    assert_eq!(fs::read(&first).unwrap(), b"prior");
    assert!(!last.exists());
    assert_eq!(send(true).unwrap(), "Already reversed");
}

#[test]
fn a_staged_gitlink_matching_the_nested_checkout_still_needs_to_match_head() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("checkout");
    baseline(&repo);
    let repo = repo.canonicalize().unwrap();
    let head = projects::text(&repo, &["rev-parse", "HEAD"]).unwrap();
    git(&repo, &["clone", "-q", ".", "nested"]).unwrap();
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},nested"),
        ],
    )
    .unwrap();
    let scope = vec!["a".to_owned()];
    assert!(validate_repo(&repo, &scope).is_err());
    commit(&repo);
    fs::write(repo.join("nested/a"), "independent").unwrap();
    validate_repo(&repo, &scope).unwrap();
    assert!(validate_repo(&repo, &[]).is_err());
    git(&repo, &["update-index", "--force-remove", "nested"]).unwrap();
    assert!(validate_repo(&repo, &scope).is_err());
}

#[test]
fn a_patch_can_exceed_what_other_tools_may_print() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    baseline(&source);
    git(dir.path(), &["clone", "-q", "source", "target"]).unwrap();
    // Random bytes do not compress, and the diff encodes them in base85.
    // Many files, since Git's time to apply a binary one grows much faster
    // than its size.
    let mut state = 1_u64;
    let large: Vec<u8> = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    })
    .take((27 << 20) / 8)
    .flatten()
    .collect();
    let files = || large.chunks(1 << 20).enumerate();
    for (index, bytes) in files() {
        fs::write(source.join(format!("large{index}")), bytes).unwrap();
    }
    let patch = prepare(&checkout(&source), vec![], None, false).unwrap();
    assert!(patch.diff.len() > 32 << 20);
    let target = dir.path().join("target");
    let state = dir.path().join("state");
    let id = id_of(&patch).unwrap();
    deliver(&checkout(&target), &state, &id, &patch, false, false, false).unwrap();
    for (index, bytes) in files() {
        assert!(fs::read(target.join(format!("large{index}"))).unwrap() == bytes);
    }
}
