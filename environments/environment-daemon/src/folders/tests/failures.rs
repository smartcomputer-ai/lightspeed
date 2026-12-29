//! What must not go wrong when something else does: a full disk, a daemon that
//! is stopped, a listing that misses a name, a file nobody can read.

use NotAppliedReason::{Changed, MissingContent, Refused};

use super::*;

impl Fixture {
    async fn missing(&self, contents: &[&[u8]]) -> Vec<ContentDigest> {
        let digests = contents.iter().map(|data| digest(data)).collect();
        let params = ListMissingContentParams {
            folder_id: "f".into(),
            connection: 1,
            digests,
        };
        self.manager.list_missing(params).await.unwrap().digests
    }

    async fn part(&self, content: &[u8], from: usize, to: usize) -> Result<(), ProtocolError> {
        let params = WriteFolderContentParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: self.epoch,
            parts: vec![ContentPart {
                digest: digest(content),
                size_bytes: content.len() as u64,
                offset: from as u64,
                data: content[from..to].into(),
            }],
        };
        self.manager.write_content(params).await.map(drop)
    }

    /// Stops the daemon at the step `at` that comes after `before` others of
    /// the same kind, and starts it again.
    async fn stop_at(&mut self, changes: Vec<FolderChange>, at: Step, before: usize) {
        let count = AtomicUsize::new(0);
        let stopped = self
            .manager
            .apply_with(self.params(changes, true), move |step| {
                if step == at && count.fetch_add(1, Ordering::Relaxed) >= before {
                    Err(ProtocolError::internal("stopped"))
                } else {
                    Ok(())
                }
            })
            .await;
        assert!(stopped.is_err(), "{at:?} was not reached");
    }
}

fn not_ready(result: Result<(), ProtocolError>) {
    let error = result.unwrap_err();
    let expected = Some(PreconditionReason::FolderNotReady);
    assert_eq!(reason(&error), expected, "{error}");
}

/// The runtime starts a command without the folder for this error only, and the
/// command may be the one that makes room.
#[tokio::test]
async fn a_full_disk_makes_a_folder_not_ready_and_nothing_else() {
    let mut folder = Fixture::with(|fixture| fixture.access = FolderAccess::Read).await;
    folder.scan().await;
    folder.send(&[b"theirs"]).await;
    folder.apply(vec![make("file", file(b"theirs"))]).await;
    folder.write("file", b"mine");
    folder.manager.touch();
    let connected = folder.manager.find("f").unwrap();
    connected.work.lock().await.index.refuse_writes(true);
    not_ready(folder.require(1).await);
}

#[cfg(unix)]
#[tokio::test]
async fn an_index_that_cannot_be_opened_now_is_not_forgotten() {
    use std::os::unix::fs::PermissionsExt;
    let is_root = rustix::process::geteuid().is_root();
    assert!(
        !is_root,
        "run this test as another user: root can open everything"
    );
    let mut folder = Fixture::new().await;
    folder.write("file", b"data");
    folder.take_all().await;
    let indexes = std::fs::read_dir(folder.base().join("state/folders")).unwrap();
    let index = indexes.flatten().next().unwrap().path();
    let set = |mode| {
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set(0o000);
    folder.restart();
    folder.epoch += 1;
    let scan = || {
        folder.manager.scan(ScanFolderParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: folder.epoch,
            all: false,
            complete: false,
            cursor: None,
            limit: 10,
        })
    };
    let refused = scan().await;
    let connected = folder.connect(1, true).await;
    let required = folder.require(1).await;
    set(0o755);
    // Not `notFound`: the runtime would connect it anew, without its memory.
    for error in [refused.unwrap_err(), connected.unwrap_err()] {
        assert_eq!(error.kind(), ProtocolErrorKind::Unavailable, "{error}");
    }
    not_ready(required);
    let scan = scan().await.unwrap();
    assert_eq!(scan.status.condition, FolderCondition::Known);
    assert_eq!(scan.status.state, Some(1));
    assert_eq!(entries(&scan), []);
    folder.require(1).await.unwrap();
}

#[tokio::test]
async fn a_file_beside_the_indexes_does_not_keep_the_daemon_from_starting() {
    let mut folder = Fixture::new().await;
    folder.write("file", b"data");
    folder.take_all().await;
    std::fs::write(folder.base().join("state/folders/.DS_Store"), b"x").unwrap();
    folder.restart();
    assert_eq!(folder.manager.list().await.folders.len(), 1);
}

/// Otherwise a loss of power leaves an empty file, and the common state says
/// that both sides had its content: the runtime would take it for a change.
#[tokio::test]
async fn what_came_from_the_machine_is_on_the_disk_before_it_is_common() {
    for count in [3, 90] {
        let mut folder = Fixture::new().await;
        folder.write("removed", b"x");
        folder.take_all().await;
        std::fs::remove_file(folder.at("removed")).unwrap();
        for index in 0..count {
            folder.write(&format!("{index}"), b"x");
        }
        let scan = folder.scan().await;
        let mut changes: Vec<_> = scan
            .entries
            .iter()
            .map(|entry| agree(entry.path.as_str(), entry.current.clone()))
            .collect();
        // The same content on both sides, found by the daemon itself.
        folder.write("same", b"same");
        changes.push(make("same", file(b"same")));
        let steps = Arc::new(Mutex::new(Vec::new()));
        let seen = steps.clone();
        let applied = folder
            .manager
            .apply_with(folder.params(changes, true), move |step| {
                lock(&seen).push(step);
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(applied.not_applied, []);
        let steps = lock(&steps);
        let flushed = Step::Flushed {
            files: count + 1,
            directories: 1,
        };
        let flushed = steps.iter().position(|step| *step == flushed);
        let stored = steps.iter().position(|step| *step == Step::Stored);
        assert!(flushed.is_some() && flushed < stored, "{steps:?}");
    }
}

/// A command such as `git clean` removes the temporary file of a stopped daemon.
/// That is no sign that it was renamed.
#[tokio::test]
async fn a_temporary_file_that_somebody_removed_was_not_renamed() {
    let mut folder = Fixture::new().await;
    folder.write("file", b"old");
    folder.take_all().await;
    folder.scan().await;
    folder.send(&[b"new", b"added"]).await;
    let changes = vec![
        make("file", file(b"new")),
        make("dir/added", file(b"added")),
    ];
    folder.stop_at(changes, Step::Noted, 0).await;
    let staged = folder.staged();
    assert_eq!(staged.len(), 2);
    for name in staged {
        let _ = std::fs::remove_file(folder.at(&name));
        let _ = std::fs::remove_file(folder.at("dir").join(&name));
    }
    folder.restart();
    folder.epoch += 1;
    let scan = folder.scan_as(true, 1000, None).await;
    let old = file(b"old");
    let known: Vec<_> = entries(&scan)
        .into_iter()
        .filter(|(path, ..)| !path.starts_with("dir"))
        .collect();
    assert_eq!(known, [("file", Some(&old), Some(&old))]);
    assert!(!paths(&scan).contains(&"dir/added"));
}

/// Files are renamed on several threads, so some of a later directory can be in
/// their place and some of an earlier one not.
#[tokio::test]
async fn a_stop_between_renames_leaves_every_file_as_it_was_or_as_it_should_be() {
    for before in [0, 1, 7, 40, 99] {
        let mut folder = Fixture::with(|fixture| fixture.limits.max_new_files = 1000).await;
        let path = |index: usize| format!("{}/{index}", index % 10);
        for index in 0..100 {
            folder.write(&path(index), b"old");
        }
        folder.take_all().await;
        folder.scan().await;
        let contents: Vec<String> = (0..100).map(|index| format!("new {index}")).collect();
        let bytes: Vec<&[u8]> = contents.iter().map(|content| content.as_bytes()).collect();
        folder.send(&bytes).await;
        let changes = |_: ()| -> Vec<_> {
            (0..100)
                .map(|index| make(&path(index), file(bytes[index])))
                .collect()
        };
        folder.stop_at(changes(()), Step::Renamed, before).await;
        folder.restart();
        folder.epoch += 1;
        let scan = folder.scan_as(true, 1000, None).await;
        assert_eq!(folder.staged(), Vec::<String>::new());
        assert_eq!(scan.status.state, None);
        let mut renamed = 0;
        for (index, content) in bytes.iter().enumerate() {
            let path = path(index);
            let entry = scan
                .entries
                .iter()
                .find(|entry| entry.path.as_str() == path);
            let entry = entry.unwrap();
            let there = file(&folder.read(&path));
            assert_eq!(entry.common.as_ref(), Some(&there), "{path}");
            assert_eq!(entry.current.as_ref(), Some(&there), "{path}");
            assert!(there == file(b"old") || there == file(content));
            renamed += usize::from(there != file(b"old"));
        }
        assert!(renamed > before, "{renamed} of {before}");
        assert_eq!(folder.apply(changes(())).await, []);
        assert_eq!(folder.read("7/97"), b"new 97");
    }
}

/// A file that the daemon renamed itself counts as settled at once. That only
/// holds if every later write shows, also one of the same size right after it.
#[tokio::test]
async fn a_write_right_after_our_own_is_found() {
    let mut folder = Fixture::with(|fixture| fixture.limits.max_new_files = 1000).await;
    let paths: Vec<String> = (0..40).map(|index| format!("{index}")).collect();
    for round in 0..15u8 {
        folder.scan().await;
        let theirs = [round, 0];
        folder.send(&[&theirs]).await;
        let changes = paths.iter().map(|path| make(path, file(&theirs))).collect();
        let writers: Vec<_> = paths
            .iter()
            .map(|path| {
                let path = folder.at(path);
                std::thread::spawn(move || {
                    // As soon as it is there, in place and with the same size.
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while Instant::now() < deadline {
                        if std::fs::read(&path).is_ok_and(|data| data == [round, 0]) {
                            std::fs::write(&path, [round, 1]).unwrap();
                            return;
                        }
                    }
                    panic!("the file did not come");
                })
            })
            .collect();
        let refused = folder.apply(changes).await;
        for writer in writers {
            writer.join().unwrap();
        }
        let scan = folder.scan().await;
        let mine = file(&[round, 1]);
        for path in &paths {
            let found = scan
                .entries
                .iter()
                .find(|entry| entry.path.as_str() == path);
            let current = found.and_then(|entry| entry.current.as_ref());
            assert_eq!(
                current,
                Some(&mine),
                "round {round}: {path}, {refused:?}, {:?}",
                scan.left_behind
            );
        }
        let taken = paths.iter().map(|path| agree(path, Some(mine.clone())));
        folder.apply(taken.collect()).await;
        folder
            .manager
            .find("f")
            .unwrap()
            .work
            .lock()
            .await
            .reports
            .clear();
    }
}

/// Also if somebody writes before we have looked at the renamed file, and a slow
/// system lets that become old before we go on.
#[tokio::test]
async fn a_write_that_comes_before_our_first_look_is_found_on_a_slow_system() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.send(&[b"theirs"]).await;
    let params = folder.params(vec![make("file", file(b"theirs"))], true);
    let base = folder.at("");
    let applied = folder.manager.apply_with(params, move |step| {
        if step == Step::Noted {
            let mut names = std::fs::read_dir(&base).unwrap().flatten();
            let staged = names.next().unwrap().path();
            // In place, as a program does that has just found the file.
            std::fs::write(staged, b"MINE!!").unwrap();
        } else if step == Step::Renamed {
            std::thread::sleep(compare::SETTLE + Duration::from_millis(200));
        }
        Ok(())
    });
    assert_eq!(applied.await.unwrap().not_applied, []);
    let scan = folder.scan().await;
    let (theirs, mine) = (file(b"theirs"), file(b"MINE!!"));
    assert_eq!(entries(&scan), [("file", Some(&theirs), Some(&mine))]);
}

#[tokio::test]
async fn a_command_does_not_start_in_a_folder_that_is_gone() {
    let mut folder = Fixture::new().await;
    folder.write("file", b"data");
    folder.take_all().await;
    folder.require(1).await.unwrap();
    // While the daemon runs, and nobody has compared since.
    let away = folder.base().join("root/home/away");
    std::fs::rename(folder.at(""), &away).unwrap();
    std::fs::create_dir(folder.at("")).unwrap();
    not_ready(folder.require(1).await);

    let mut folder = Fixture::new().await;
    folder.write("file", b"data");
    folder.take_all().await;
    folder.restart();
    folder.require(1).await.unwrap();
    // While it did not.
    folder.restart();
    std::fs::remove_dir_all(folder.at("")).unwrap();
    not_ready(folder.require(1).await);
    let status = &folder.manager.list().await.folders[0];
    assert_eq!(status.condition, FolderCondition::Fresh);
}

/// An agent made a directory in the place of a file, with something of its own
/// in it. That stays, and must not stop every command from now on.
#[tokio::test]
async fn an_entry_that_was_refused_does_not_block_commands_as_long_as_it_is_the_same() {
    let mut folder = Fixture::with(|fixture| fixture.access = FolderAccess::Read).await;
    folder.scan().await;
    folder.send(&[b"notes"]).await;
    folder.apply(vec![make("notes", file(b"notes"))]).await;
    std::fs::remove_file(folder.at("notes")).unwrap();
    folder.write("notes/x", b"mine");
    folder.manager.touch();
    not_ready(folder.require(1).await);
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["notes"]);
    folder.send(&[b"notes"]).await;
    let back = || replace("notes", Some(directory()), Some(file(b"notes")));
    assert_eq!(folder.apply(vec![back()]).await, [(0, Refused)]);
    folder.require(folder.epoch).await.unwrap();
    folder.manager.touch();
    folder.require(folder.epoch).await.unwrap();

    // Now it could work, so it has to be tried again.
    let count = folder.manager.list().await.folders[0].change_count;
    std::fs::remove_file(folder.at("notes/x")).unwrap();
    folder.manager.touch();
    not_ready(folder.require(folder.epoch).await);
    assert_ne!(folder.manager.list().await.folders[0].change_count, count);
    folder.scan().await;
    assert_eq!(folder.apply(vec![back()]).await, []);
    folder.require(folder.epoch).await.unwrap();
}

#[tokio::test]
async fn a_content_that_cannot_be_copied_is_missing() {
    let mut folder = Fixture::new().await;
    folder.write("held", b"content");
    folder.write("changed", b"other");
    folder.take_all().await;

    // Too large to be compared, so nobody knows what is in it.
    folder.write("held", &vec![b'x'; 2 * MIB as usize]);
    let scan = folder.scan().await;
    assert_eq!(left(&scan), [("held", LeftBehindReason::TooLarge, 1)]);
    assert_eq!(folder.missing(&[b"content"]).await, [digest(b"content")]);

    // Changed after it was compared: that only shows when it is copied.
    folder.write("changed", b"OTHER");
    assert_eq!(folder.missing(&[b"other"]).await, []);
    let copy = || make("copy", file(b"other"));
    let page = folder.params(vec![copy()], false);
    let answer = folder.manager.apply(page).await.unwrap();
    assert_eq!(answer.not_applied[0].reason, MissingContent);
    assert_eq!(folder.missing(&[b"other"]).await, [digest(b"other")]);
    folder.send(&[b"other"]).await;
    assert_eq!(folder.apply(vec![copy()]).await, []);
    assert_eq!(folder.read("copy"), b"other");
}

#[tokio::test]
async fn what_a_listing_leaves_out_is_not_gone_if_it_is_there() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.send(&[b"data"]).await;
    let path = compare::UNLISTED;
    assert_eq!(folder.apply(vec![make(path, file(b"data"))]).await, []);
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), []);
    std::fs::remove_file(folder.at(path)).unwrap();
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), [(path, Some(&file(b"data")), None)]);
}

/// The workspace has a newer version, and the machine's file is larger than a
/// scan reports by itself.
#[tokio::test]
async fn a_known_file_that_grew_too_large_is_reported_once_it_is_in_the_way() {
    let mut folder = Fixture::new().await;
    folder.write("log", b"small");
    folder.take_all().await;
    let large = vec![b'x'; 2 * MIB as usize];
    folder.write("log", &large);
    assert_eq!(entries(&folder.scan().await), []);
    folder.send(&[b"theirs"]).await;
    let refused = folder.apply(vec![make("log", file(b"theirs"))]).await;
    assert_eq!(refused, [(0, Changed)]);
    let scan = folder.scan().await;
    let (small, grown) = (file(b"small"), file(&large));
    assert_eq!(entries(&scan), [("log", Some(&small), Some(&grown))]);
    folder.send(&[b"theirs"]).await;
    let change = replace("log", Some(grown), Some(file(b"theirs")));
    assert_eq!(folder.apply(vec![change]).await, []);
    assert_eq!(folder.read("log"), b"theirs");
    // From now on the limit counts again.
    folder.write("log", &large);
    assert_eq!(entries(&folder.scan().await), []);
}

#[tokio::test]
async fn files_without_number_are_neither_remembered_nor_listed_one_by_one() {
    let mut folder = Fixture::new().await;
    folder.write(".gitignore", b"*.log\n");
    folder.write("known/file", b"x");
    folder.take_all().await;
    for index in 0..500 {
        folder.write(&format!("{index}"), b"x");
        folder.write(&format!("known/{index}.log"), b"x");
    }
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), []);
    let left = left(&scan);
    // How many are in it is only counted for a moment.
    assert_eq!(left[0].0, ".");
    assert_eq!(left[0].1, LeftBehindReason::TooManyNew);
    assert_eq!(left[1..], [("known", LeftBehindReason::Ignored, 500)]);
    let connected = folder.manager.find("f").unwrap();
    let work = connected.work.lock().await;
    let Root::Here(root, _) = folder.manager.find_root(&work.record.path) else {
        panic!("the folder is there");
    };
    let comparison = folder.manager.compare_root(&work, &root, false).unwrap();
    assert!(comparison.most_new <= 102, "{}", comparison.most_new);
}

/// Windows and macOS count characters, and other systems could not store it.
#[cfg(any(target_os = "macos", windows))]
#[tokio::test]
async fn a_name_with_more_bytes_than_others_can_store_stays_behind() {
    let mut folder = Fixture::new().await;
    let long = "雪".repeat(86);
    folder.write(&long, b"x");
    folder.write(&"雪".repeat(85), b"x");
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["雪".repeat(85)]);
    let reason = LeftBehindReason::UnsupportedName;
    assert_eq!(left(&scan), [(long.as_str(), reason, 1)]);
}

#[cfg(unix)]
#[tokio::test]
async fn many_partial_contents_use_up_no_descriptors() {
    let open = || std::fs::read_dir("/dev/fd").unwrap().count();
    let mut folder = Fixture::new().await;
    folder.scan().await;
    let parts = (0..150u32)
        .map(|index| ContentPart {
            digest: digest(&index.to_le_bytes()),
            size_bytes: 100,
            offset: 0,
            data: b"x".as_slice().into(),
        })
        .collect();
    let before = open();
    folder
        .manager
        .write_content(WriteFolderContentParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: 1,
            parts,
        })
        .await
        .unwrap();
    // Other tests open some at the same time.
    assert!(open() < before + 100, "{before} and now {}", open());
    let connected = folder.manager.find("f").unwrap();
    let files = std::fs::read_dir(connected.directory.join("received")).unwrap();
    assert!(files.count() <= 64);
}

impl Fixture {
    /// Bytes on the disk of contents that were received.
    async fn received_bytes(&self) -> u64 {
        let connected = self.manager.find("f").unwrap();
        let _work = connected.work.lock().await;
        let files = std::fs::read_dir(connected.directory.join("received")).unwrap();
        files
            .map(|file| file.unwrap().metadata().unwrap().len())
            .sum()
    }

    async fn limit_received(&self, bytes: u64) {
        let connected = self.manager.find("f").unwrap();
        connected.work.lock().await.received.most_bytes = bytes;
    }
}

/// Several large files that are sent at the same time can reach the limit before
/// one of them is complete, and then nothing would ever make room.
#[tokio::test]
async fn a_sync_with_more_than_fits_goes_on_file_by_file() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.limit_received(1000).await;
    let contents: Vec<Vec<u8>> = (0..3u8).map(|index| vec![index; 600]).collect();
    for from in [0, 200, 400] {
        for content in &contents {
            folder.part(content, from, from + 200).await.unwrap();
            assert!(folder.received_bytes().await <= 1200);
        }
    }
    let change = |index: usize| make(&index.to_string(), file(&contents[index]));
    let page = folder.params((0..3).map(change).collect(), false);
    let refused = folder.manager.apply(page).await.unwrap().not_applied;
    assert!(!refused.is_empty());
    for change in refused {
        assert_eq!(change.reason, MissingContent);
        // As the runtime does: one after the other, from the beginning.
        let index = change.index as usize;
        for from in [0, 200, 400] {
            let content = &contents[index];
            folder.part(content, from, from + 200).await.unwrap();
        }
        let page = folder.params(
            vec![make(&index.to_string(), file(&contents[index]))],
            false,
        );
        assert_eq!(folder.manager.apply(page).await.unwrap().not_applied, []);
    }
    // One that is larger than the limit comes too.
    let large = vec![9; 5000];
    for from in (0..5000).step_by(500) {
        folder.part(&large, from, from + 500).await.unwrap();
    }
    assert_eq!(folder.apply(vec![make("large", file(&large))]).await, []);
    assert_eq!(folder.read("large"), large);
    assert_eq!(folder.received_bytes().await, 0);
}

/// Complete ones too: a sync that stopped can have left them.
#[tokio::test]
async fn contents_that_nobody_used_make_room_for_the_next_ones() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.limit_received(1000).await;
    let contents: Vec<Vec<u8>> = (0..5u8).map(|index| vec![index; 400]).collect();
    for content in &contents[..3] {
        folder.part(content, 0, 200).await.unwrap();
        folder.part(content, 200, 400).await.unwrap();
    }
    folder.scan().await;
    folder.send(&[&contents[3]]).await;
    folder.part(&contents[4], 0, 200).await.unwrap();
    folder.part(&contents[4], 200, 400).await.unwrap();
    assert!(folder.received_bytes().await <= 1200);
    assert_eq!(folder.missing(&[&contents[4]]).await, []);
    assert_eq!(folder.apply(vec![make("4", file(&contents[4]))]).await, []);
}

/// While one page of small files is applied, the next ones arrive already.
#[tokio::test]
async fn small_contents_do_not_stay_until_the_sync_ends() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    let connected = folder.manager.find("f").unwrap();
    connected.work.lock().await.received.segment_bytes = 1000;
    let contents: Vec<Vec<u8>> = (0..60u8).map(|index| vec![index; 400]).collect();
    let mut most = 0;
    folder.send(&[&contents[0], &contents[1]]).await;
    for (index, content) in contents.iter().enumerate() {
        if let Some(next) = contents.get(index + 2) {
            folder.send(&[next]).await;
        }
        let page = folder.params(vec![make(&index.to_string(), file(content))], false);
        assert_eq!(folder.manager.apply(page).await.unwrap().not_applied, []);
        most = most.max(folder.received_bytes().await);
    }
    assert!(most <= 3000, "{most} of {}", 60 * 400);
    assert_eq!(folder.received_bytes().await, 0);
    // One that was used is still found, now in the folder.
    assert_eq!(folder.missing(&[&contents[0]]).await, []);
    let moved = vec![remove("0"), make("again", file(&contents[0]))];
    assert_eq!(folder.apply(moved).await, []);
    assert_eq!(folder.read("again"), contents[0]);
}

/// A directory full of logs is named as a whole, and still none of them wakes
/// anybody when it is written.
#[tokio::test]
async fn many_ignored_files_in_one_directory_are_not_heard() {
    let mut folder = Fixture::new().await;
    folder.write(".gitignore", b"*.log\n");
    for index in 0..500 {
        folder.write(&format!("logs/{index}.log"), b"x");
    }
    folder.write("logs/file", b"x");
    folder.take_all().await;
    let connected = folder.manager.find("f").unwrap();
    let activity = || lock(&connected.live).activity;
    // Events of what was written before can come late.
    let quiet = async || {
        for _ in 0..50 {
            let before = activity();
            tokio::time::sleep(Duration::from_millis(500)).await;
            if activity() == before {
                return before;
            }
        }
        panic!("the folder does not come to rest");
    };
    assert!(lock(&connected.live).status.watched);
    let before = quiet().await;
    for index in [0, 250, 499] {
        folder.write(&format!("logs/{index}.log"), b"another line");
    }
    assert_eq!(quiet().await, before);
    folder.write("logs/file", b"heard");
    let deadline = Instant::now() + Duration::from_secs(10);
    while activity() == before {
        assert!(Instant::now() < deadline, "nothing is heard at all");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn parts_of_a_content_come_in_any_order_and_go_on_after_a_broken_sync() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    let content: Vec<u8> = (0..100_000u32).flat_map(u32::to_le_bytes).collect();
    let end = content.len();
    for (from, to) in [
        (300_000, end),
        (0, 100_000),
        (150_000, 250_000),
        (0, 100_000),
    ] {
        folder.part(&content, from, to).await.unwrap();
    }
    let other = folder.part(&content[..10], 0, 5).await;
    other.unwrap();
    // The sync breaks, and the next one asks how far it came.
    folder.scan().await;
    let answer = folder
        .manager
        .list_missing(ListMissingContentParams {
            folder_id: "f".into(),
            connection: 1,
            digests: vec![digest(b"unknown"), digest(&content)],
        })
        .await
        .unwrap();
    assert_eq!(answer.digests, [digest(b"unknown"), digest(&content)]);
    let [partial] = answer.partial.as_slice() else {
        panic!("{:?}", answer.partial);
    };
    assert_eq!(
        (partial.digest, partial.offset),
        (digest(&content), 100_000)
    );
    folder.part(&content, 100_000, 200_000).await.unwrap();
    folder.part(&content, 200_000, 300_000).await.unwrap();
    // It is complete, so nothing has to come any more.
    assert_eq!(folder.missing(&[&content]).await, []);
    folder.part(&content, 300_000, end).await.unwrap();
    assert_eq!(folder.apply(vec![make("large", file(&content))]).await, []);
    assert_eq!(folder.read("large"), content);
}

#[tokio::test]
async fn a_part_with_other_bytes_does_not_pass() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    let content = vec![1; 3000];
    let mut wrong = content.clone();
    wrong[1500] = 2;
    let bad = WriteFolderContentParams {
        folder_id: "f".into(),
        connection: 1,
        epoch: 1,
        parts: vec![ContentPart {
            digest: digest(&content),
            size_bytes: 3000,
            offset: 1000,
            data: wrong[1000..2000].into(),
        }],
    };
    folder.manager.write_content(bad).await.unwrap();
    folder.part(&content, 2000, 3000).await.unwrap();
    let error = folder.part(&content, 0, 1000).await.unwrap_err();
    assert_eq!(reason(&error), Some(PreconditionReason::DigestMismatch));
    // It starts again.
    assert_eq!(folder.missing(&[&content]).await, [digest(&content)]);
    for from in [2000, 0, 1000] {
        folder.part(&content, from, from + 1000).await.unwrap();
    }
    assert_eq!(folder.missing(&[&content]).await, []);
}

#[test]
fn a_folder_has_room_for_all_files_of_a_workspace_and_their_directories() {
    assert_eq!(crate::data_limits().folder.unwrap().max_entries, 200_000);
}

/// Somebody wants everything saved, and the last edit of an agent that works
/// fast is part of that.
#[tokio::test]
async fn a_complete_scan_reports_files_that_change_too_often() {
    let mut folder = Fixture::new().await;
    folder.write("notes", b"");
    folder.take_all().await;
    let mut last = 0;
    for round in 1..9 {
        folder.write("notes", &vec![b'x'; round]);
        let scan = folder.scan().await;
        let current = scan.entries.first().and_then(|entry| entry.current.clone());
        if let Some(current) = current {
            assert_eq!(scan.unreported_count, 0);
            folder.apply(vec![agree("notes", Some(current))]).await;
        } else {
            assert_eq!(scan.unreported_count, 1);
            assert!(scan.left_behind[0].unreported_change);
            folder.apply(vec![]).await;
            last = round;
        }
    }
    assert_eq!(last, 8, "it was not held back");
    folder.complete = true;
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["notes"]);
    assert_eq!(scan.entries[0].current, Some(file(&[b'x'; 8])));
    assert_eq!((scan.unreported_count, left(&scan)), (0, vec![]));
    // Also if the last comparison is recent enough, but held it back.
    folder.complete = false;
    folder.write("notes", b"once more");
    assert_eq!(folder.scan().await.unreported_count, 1);
    let connected = folder.manager.find("f").unwrap();
    let mut work = connected.work.lock().await;
    let since = Instant::now() - Duration::from_secs(1);
    let entries = folder
        .manager
        .compare_unless_done(&connected, &mut work, since, true)
        .unwrap();
    assert!(entries.is_some());
    let entries = folder
        .manager
        .compare_unless_done(&connected, &mut work, since, true)
        .unwrap();
    assert!(entries.is_none());
}

/// Whoever turns the folder into one that only receives has to know this: the
/// machine's version would be overwritten.
#[cfg(unix)]
#[tokio::test]
async fn known_entries_with_a_change_that_is_not_reported_are_counted_and_named_first() {
    use std::os::unix::fs::symlink;
    let mut folder = Fixture::new().await;
    for path in ["dir/a", "dir/b", "large", "link", "fine"] {
        folder.write(path, b"data");
    }
    folder.take_all().await;
    folder.complete = true;
    assert_eq!(folder.scan().await.unreported_count, 0);
    folder.write("large", &vec![b'x'; 2 * MIB as usize]);
    folder.write("new and large", &vec![b'x'; 2 * MIB as usize]);
    std::fs::remove_file(folder.at("link")).unwrap();
    symlink("fine", folder.at("link")).unwrap();
    symlink("fine", folder.at("another link")).unwrap();
    std::fs::remove_dir_all(folder.at("dir")).unwrap();
    symlink("nowhere", folder.at("dir")).unwrap();
    for index in 0..30 {
        folder.write(&format!("node_modules/{index}"), b"x");
    }
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), []);
    // `dir` with both files in it, `large` and `link`.
    assert_eq!(scan.unreported_count, 5);
    let named: Vec<_> = scan
        .left_behind
        .iter()
        .map(|left| (left.path.as_str(), left.unreported_change))
        .collect();
    assert_eq!(
        named,
        [
            ("dir", true),
            ("large", true),
            ("link", true),
            ("node_modules", false),
            ("another link", false),
            ("new and large", false),
        ]
    );
}
