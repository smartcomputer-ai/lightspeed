//! What only Windows does: names it refuses, files and directories that are in
//! use, junctions, and long paths.

use std::{
    fs::OpenOptions,
    os::windows::{
        fs::{OpenOptionsExt, symlink_dir, symlink_file},
        process::CommandExt,
    },
    process::{Child, Command, Stdio},
};

use NotAppliedReason::{Changed, NotStorable, Refused};

use super::*;

const SHARE_READ: u32 = 1;
const SHARE_READ_WRITE: u32 = 3;
const SHARE_ALL: u32 = 7;

fn verbatim(path: &Path) -> PathBuf {
    let text = path.to_str().unwrap().replace('/', "\\");
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    PathBuf::from(format!(r"\\?\{text}"))
}

fn junction(at: &Path, target: &Path) {
    let native = |path: &Path| {
        let text = path.to_str().unwrap().replace('/', "\\");
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    };
    let status = Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(native(at))
        .arg(native(target))
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

/// A command that has a directory as its working folder until it is dropped.
struct Resident(Child);

impl Resident {
    fn new(directory: &Path) -> Self {
        let text = directory.to_str().unwrap();
        let child = Command::new("cmd.exe")
            .raw_arg("/c pause")
            .current_dir(text.strip_prefix(r"\\?\").unwrap_or(text))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        Self(child)
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn names_that_windows_refuses_are_kept_for_the_runtime() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.send(&[b"x"]).await;
    let names = [
        "CON",
        "a:b",
        "aux.txt",
        "back\\slash",
        "dot.",
        "nul",
        "question?",
        "space ",
        "tab\t",
        "star*",
    ];
    let mut changes: Vec<_> = names.iter().map(|name| make(name, file(b"x"))).collect();
    changes.push(make("dir./in", file(b"x")));
    changes.push(make("only/nul", file(b"x")));
    changes.push(make("fine/com1.log", file(b"x")));
    changes.push(make("fine/console", file(b"x")));
    let refused = folder.apply(changes).await;
    let expected: Vec<_> = (0..13).map(|index| (index, NotStorable)).collect();
    assert_eq!(refused, expected);
    let mut there: Vec<_> = std::fs::read_dir(folder.at(""))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    there.sort();
    assert_eq!(there, ["fine", "only"]);
    assert_eq!(folder.read("fine/console"), b"x");

    let scan = folder.scan().await;
    assert_eq!(entries(&scan), []);
    // Of `dir.` and what is in it, only the first is named.
    assert_eq!(scan.left_behind.len(), 13, "{:?}", scan.left_behind);
    let all = folder.scan_as(true, 1000, None).await;
    assert!(
        all.entries
            .iter()
            .all(|entry| entry.common == entry.current)
    );
    assert_eq!(all.entries.len(), 13 + 1 + 3);
}

#[tokio::test]
async fn local_names_that_windows_only_has_in_its_native_form_stay_behind() {
    let mut folder = Fixture::new().await;
    folder.write("usual", b"x");
    let odd = verbatim(&folder.at("")).join("dot.");
    std::fs::write(&odd, b"x").unwrap();
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["usual"]);
    assert_eq!(
        left(&scan),
        [("dot.", LeftBehindReason::UnsupportedName, 1)]
    );
    std::fs::remove_file(odd).unwrap();
}

#[tokio::test]
async fn a_property_that_windows_cannot_store_is_not_lost() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.send(&[b"one"]).await;
    let script = |data: &[u8], executable| TreeContent::File {
        size_bytes: data.len() as u64,
        executable,
        digest: Some(digest(data)),
    };
    assert_eq!(
        folder.apply(vec![make("run", script(b"one", true))]).await,
        []
    );
    assert_eq!(entries(&folder.scan().await), []);
    folder.write("run", b"two");
    let scan = folder.scan().await;
    let two = script(b"two", true);
    assert_eq!(
        entries(&scan),
        [("run", Some(&script(b"one", true)), Some(&two))]
    );
    folder.apply(vec![agree("run", Some(two.clone()))]).await;
    // Only the property changes in the workspace.
    folder.scan().await;
    let plain = script(b"two", false);
    let change = replace("run", Some(two), Some(plain));
    assert_eq!(folder.apply(vec![change]).await, []);
    assert_eq!(entries(&folder.scan().await), []);
}

#[tokio::test]
async fn a_file_that_is_in_use_is_neither_gone_nor_replaced() {
    let mut folder = Fixture::new().await;
    folder.write("locked", b"old");
    folder.write("open", b"old");
    folder.write("gone", b"old");
    folder.take_all().await;
    let base = folder.at("");
    let hold = |path: &str, share| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(share)
            .open(base.join(path))
            .unwrap()
    };
    folder.epoch += 1;
    folder.write("locked", b"changed");
    let locked = hold("locked", 0);
    let open = hold("open", SHARE_READ_WRITE);
    let gone = hold("gone", SHARE_READ);
    let scan = folder.scan_as(false, 1000, None).await;
    assert_eq!(entries(&scan), [], "nobody can tell what is in it");
    assert_eq!(left(&scan), [("locked", LeftBehindReason::Unreadable, 1)]);
    folder.send(&[b"theirs"]).await;
    let changes = || {
        vec![
            make("locked", file(b"theirs")),
            make("open", file(b"theirs")),
            remove("gone"),
        ]
    };
    let refused = folder.apply(changes()).await;
    assert_eq!(refused, [(0, Refused), (1, Refused), (2, Refused)]);
    assert_eq!(folder.staged(), Vec::<String>::new());
    drop((locked, open, gone));

    // The content was kept.
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["locked"]);
    let refused = folder.apply(changes()).await;
    assert_eq!(refused, [(0, Changed)]);
    assert_eq!(folder.read("locked"), b"changed");
    assert_eq!(folder.read("open"), b"theirs");
    assert!(!folder.at("gone").exists());
}

/// Programs that let others rename a file they read get the new one the next
/// time they open it, as on other systems.
#[tokio::test]
async fn a_file_that_is_open_for_others_too_can_be_replaced_and_removed() {
    use std::io::Read as _;
    let mut folder = Fixture::new().await;
    folder.write("replaced", b"old");
    folder.write("removed", b"old");
    folder.write("turned", b"old");
    folder.take_all().await;
    let base = folder.at("");
    let hold = |path: &str| {
        OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .open(base.join(path))
            .unwrap()
    };
    let mut replaced = hold("replaced");
    let _others = (hold("removed"), hold("turned"));
    folder.epoch += 1;
    folder.scan_as(false, 1000, None).await;
    folder.send(&[b"theirs"]).await;
    let refused = folder
        .apply(vec![
            make("replaced", file(b"theirs")),
            remove("removed"),
            make("turned", directory()),
            make("turned/in", file(b"theirs")),
        ])
        .await;
    assert_eq!(refused, []);
    assert_eq!(folder.read("replaced"), b"theirs");
    assert_eq!(folder.read("turned/in"), b"theirs");
    assert!(!folder.at("removed").exists());
    let mut old = String::new();
    replaced.read_to_string(&mut old).unwrap();
    assert_eq!(old, "old");
}

#[tokio::test]
async fn a_file_that_is_written_during_a_scan_is_reported_once_it_is_whole() {
    use std::io::Write as _;
    let mut folder = Fixture::new().await;
    folder.write("log", b"");
    folder.take_all().await;
    let path = folder.at("log");
    let stop = Arc::new(AtomicBool::new(false));
    let lines = Arc::new(AtomicUsize::new(0));
    let writer = std::thread::spawn({
        let (stop, lines) = (stop.clone(), lines.clone());
        move || {
            let mut log = OpenOptions::new()
                .append(true)
                .share_mode(SHARE_READ)
                .open(path)
                .unwrap();
            while !stop.load(Ordering::Relaxed) {
                // It must not get too large to be reported.
                if lines.fetch_add(1, Ordering::Relaxed) < 100_000 {
                    log.write_all(b"line\n").unwrap();
                }
            }
        }
    });
    while lines.load(Ordering::Relaxed) < 2 {
        std::thread::yield_now();
    }
    for _ in 0..4 {
        let scan = folder.scan().await;
        assert!(scan.entries.iter().all(|entry| entry.current.is_some()));
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    let scan = folder.scan().await;
    let whole = file(&folder.read("log"));
    let expected = [("log", Some(&file(b"")), Some(&whole))];
    assert_eq!(entries(&scan), expected, "{scan:?}");
}

/// Comparisons go on all the time, and a program that saves a file by renaming
/// it must not fail because of them.
#[tokio::test]
async fn programs_can_rename_and_remove_while_a_folder_is_walked() {
    let folder = Fixture::new().await;
    folder.write("dir/file", b"x");
    let connected = folder.manager.find("f").unwrap();
    let work = connected.work.lock().await;
    let Root::Here(root, _) = folder.manager.find_root(&work.record.path) else {
        panic!("the folder is there");
    };
    let directory = root.child("dir".as_ref()).unwrap();
    std::fs::rename(folder.at("dir/file"), folder.at("dir/renamed")).unwrap();
    std::fs::rename(folder.at("dir"), folder.at("moved")).unwrap();
    assert_eq!(directory.names().unwrap(), ["renamed"]);
    std::fs::remove_dir_all(folder.at("moved")).unwrap();
    std::fs::rename(folder.at(""), folder.base().join("root/home/away")).unwrap();
}

#[tokio::test]
async fn a_directory_in_which_a_command_runs_stays() {
    let mut folder = Fixture::new().await;
    folder.write("dir/file", b"x");
    folder.take_all().await;
    let resident = Resident::new(&folder.at("dir"));
    folder.write("dir/new", b"x");
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["dir/new"]);
    folder.send(&[b"theirs"]).await;
    let refused = folder
        .apply(vec![
            agree("dir/new", Some(file(b"x"))),
            make("dir/file", file(b"theirs")),
        ])
        .await;
    assert_eq!(refused, []);
    folder.scan().await;
    let changes = || vec![remove("dir/file"), remove("dir/new"), remove("dir")];
    assert_eq!(folder.apply(changes()).await, [(2, Refused)]);
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), [], "the directory is still common");
    drop(resident);
    folder.scan().await;
    assert_eq!(folder.apply(vec![remove("dir")]).await, []);
    assert!(!folder.at("dir").exists());

    // The folder itself, too.
    let _resident = Resident::new(&folder.at(""));
    folder.write("again", b"x");
    assert_eq!(paths(&folder.scan().await), ["again"]);
}

#[tokio::test]
async fn links_and_junctions_are_neither_followed_nor_taken_for_a_removal() {
    let mut folder = Fixture::new().await;
    for path in ["dir/file", "junction/file", "file"] {
        folder.write(path, b"data");
    }
    folder.take_all().await;
    let outside = folder.base().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("file"), b"untouched").unwrap();
    std::fs::remove_dir_all(folder.at("dir")).unwrap();
    std::fs::remove_dir_all(folder.at("junction")).unwrap();
    std::fs::remove_file(folder.at("file")).unwrap();
    symlink_dir(&outside, folder.at("dir")).unwrap();
    symlink_file(outside.join("file"), folder.at("file")).unwrap();
    junction(&folder.at("junction"), &outside);
    junction(&folder.at("new"), &outside);
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), []);
    let names: Vec<_> = left(&scan)
        .into_iter()
        .map(|(path, reason, _)| (path, reason))
        .collect();
    use LeftBehindReason::NotAFile;
    assert_eq!(
        names,
        [
            ("dir", NotAFile),
            ("file", NotAFile),
            ("junction", NotAFile),
            ("new", NotAFile)
        ]
    );
    folder.send(&[b"theirs"]).await;
    let refused = folder
        .apply(vec![
            make("dir/file", file(b"theirs")),
            make("junction/file", file(b"theirs")),
            make("new/file", file(b"theirs")),
            make("file", file(b"theirs")),
            remove("junction/file"),
        ])
        .await;
    assert_eq!(refused.len(), 5);
    assert!(refused.iter().all(|(_, reason)| *reason == Refused));

    folder.access = FolderAccess::Read;
    folder.connect(1, false).await.unwrap();
    folder.scan().await;
    folder.send(&[b"data"]).await;
    let refused = folder
        .apply(vec![
            replace("junction", None, Some(directory())),
            replace("junction/file", None, Some(file(b"data"))),
            replace("file", None, Some(file(b"data"))),
        ])
        .await;
    assert_eq!(refused, []);
    assert_eq!(folder.read("junction/file"), b"data");
    assert_eq!(folder.read("file"), b"data");
    assert_eq!(std::fs::read(outside.join("file")).unwrap(), b"untouched");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
}

#[tokio::test]
async fn paths_can_be_longer_than_the_old_limit() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.send(&[b"deep"]).await;
    let part = "a-directory-with-a-rather-long-name-0123456789";
    let path = format!("{}/file", [part; 12].join("/"));
    assert!(path.len() > 500);
    assert_eq!(folder.apply(vec![make(&path, file(b"deep"))]).await, []);
    let native = verbatim(&folder.at(&path));
    assert_eq!(std::fs::read(&native).unwrap(), b"deep");
    std::fs::write(&native, b"changed").unwrap();
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), [path.as_str()]);
    let current = file(b"changed");
    let mut changes = vec![replace(&path, Some(current), None)];
    let mut around = split(&path);
    while !around.is_empty() {
        changes.push(remove(around));
        around = split(around);
    }
    assert_eq!(folder.apply(changes).await, []);
    assert!(!folder.at(part).exists());
}

fn split(path: &str) -> &str {
    compare::split(path).0
}

#[tokio::test]
async fn a_name_can_change_only_its_case_on_both_sides() {
    let mut folder = Fixture::new().await;
    folder.write("Read.md", b"x");
    folder.write("Docs/in", b"x");
    folder.take_all().await;
    std::fs::rename(folder.at("Read.md"), folder.at("README.md")).unwrap();
    let scan = folder.scan().await;
    assert_eq!(
        entries(&scan),
        [
            ("README.md", None, Some(&file(b"x"))),
            ("Read.md", Some(&file(b"x")), None),
        ]
    );
    let refused = folder
        .apply(vec![
            agree("README.md", Some(file(b"x"))),
            agree("Read.md", None),
        ])
        .await;
    assert_eq!(refused, []);
    folder.scan().await;
    folder.send(&[b"x"]).await;
    let refused = folder
        .apply(vec![
            remove("README.md"),
            make("readme.md", file(b"x")),
            remove("Docs/in"),
            remove("Docs"),
            make("docs", directory()),
            make("docs/in", file(b"x")),
        ])
        .await;
    assert_eq!(refused, []);
    let mut names: Vec<_> = std::fs::read_dir(folder.at(""))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["docs", "readme.md"]);
    assert_eq!(entries(&folder.scan().await), []);

    // A second directory that differs only in case has no room.
    folder.send(&[b"y"]).await;
    let refused = folder
        .apply(vec![
            make("DOCS", directory()),
            make("DOCS/in", file(b"y")),
            make("DOCS/more", file(b"y")),
        ])
        .await;
    assert_eq!(
        refused,
        [(0, NotStorable), (1, NotStorable), (2, NotStorable)]
    );
    assert_eq!(folder.read("docs/in"), b"x");
    assert!(!folder.at("docs/more").exists());
}
