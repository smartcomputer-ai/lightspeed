//! Names that change only between upper and lower case, where the filesystem
//! finds an entry by either.

use NotAppliedReason::NotStorable;

use super::*;

impl Fixture {
    /// The names in a directory as they are stored.
    fn names(&self, path: &str) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.at(path))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn rename(&self, from: &str, to: &str) {
        std::fs::rename(self.at(from), self.at(to)).unwrap();
    }

    async fn held(&self) -> Vec<String> {
        let folder = self.manager.find("f").unwrap();
        let work = folder.work.lock().await;
        work.held.iter().cloned().collect()
    }

    async fn scan_all(&mut self) -> ScanFolderResponse {
        self.epoch += 1;
        self.scan_as(true, 1000, None).await
    }
}

async fn fixture(access: FolderAccess) -> Fixture {
    let folder = Fixture::with(|fixture| {
        fixture.access = access;
        fixture.patterns = vec!["*.log".into()];
    })
    .await;
    folder.write("PROBE", b"x");
    let ignores_case = folder.at("probe").exists();
    assert!(ignores_case, "run this where case makes no difference");
    std::fs::remove_file(folder.at("PROBE")).unwrap();
    folder
}

type Change = (&'static str, Option<TreeContent>, Option<TreeContent>);

fn check(scan: &ScanFolderResponse, expected: &[Change]) {
    let expected: Vec<_> = expected
        .iter()
        .map(|(path, common, current)| (*path, common.as_ref(), current.as_ref()))
        .collect();
    assert_eq!(entries(scan), expected);
    assert_eq!(scan.unreported_count, 0);
}

#[tokio::test]
async fn a_directory_that_the_machine_renames_moves_with_everything_in_it() {
    let mut folder = fixture(FolderAccess::Edit).await;
    folder.write("docs/file", b"x");
    folder.write("docs/Sub/deep", b"y");
    folder.write("docs/ignored.log", b"z");
    folder.take_all().await;
    folder.rename("docs/Sub", "docs/sub");
    folder.rename("docs", "Docs");
    let (dir, x, y) = (Some(directory()), Some(file(b"x")), Some(file(b"y")));
    let moved = [
        ("Docs", None, dir.clone()),
        ("Docs/file", None, x.clone()),
        ("Docs/sub", None, dir.clone()),
        ("Docs/sub/deep", None, y.clone()),
        ("docs", dir.clone(), None),
        ("docs/Sub", dir.clone(), None),
        ("docs/Sub/deep", y.clone(), None),
        ("docs/file", x.clone(), None),
    ];
    let scan = folder.scan().await;
    check(&scan, &moved);
    assert_eq!(folder.held().await, Vec::<String>::new());
    // A sync that stopped here, and one that compares everything after it.
    let scan = folder.scan_all().await;
    check(&scan, &moved);
    let taken = scan.entries.into_iter();
    let taken = taken.map(|entry| agree(entry.path.as_str(), entry.current));
    assert_eq!(folder.apply(taken.collect()).await, []);
    let after = [
        ("Docs", dir.clone(), dir.clone()),
        ("Docs/file", x.clone(), x),
        ("Docs/sub", dir.clone(), dir),
        ("Docs/sub/deep", y.clone(), y),
    ];
    check(&folder.scan_all().await, &after);
    assert_eq!(folder.apply(vec![]).await, []);
    folder.require(folder.epoch).await.unwrap();
}

#[tokio::test]
async fn a_directory_that_is_renamed_during_a_sync_loses_nothing() {
    let mut folder = fixture(FolderAccess::Edit).await;
    folder.write("a/docs/file", b"x");
    folder.write("a/docs/other", b"y");
    folder.take_all().await;
    folder.scan().await;
    folder.rename("a/docs", "a/Docs");
    folder.send(&[b"new"]).await;
    let refused = folder
        .apply(vec![
            remove("a/docs/file"),
            make("a/docs/other", file(b"new")),
            make("a/docs/added", file(b"new")),
        ])
        .await;
    assert!(refused.iter().all(|(index, _)| *index > 0), "{refused:?}");
    assert_eq!(refused.len(), 2);
    assert_eq!(folder.read("a/Docs/file"), b"x");
    assert_eq!(folder.read("a/Docs/other"), b"y");
    assert_eq!(folder.names("a/Docs"), ["file", "other"]);
    assert_eq!(folder.names("a"), ["Docs"]);
    let scan = folder.scan().await;
    let new: Vec<_> = paths(&scan)
        .into_iter()
        .filter(|path| path.contains("Docs"))
        .collect();
    assert_eq!(new, ["a/Docs", "a/Docs/file", "a/Docs/other"]);
}

/// Both sides have changed something, so the workspace has both names.
#[tokio::test]
async fn a_directory_under_two_names_has_only_one_here_and_never_mixes_them() {
    let mut folder = fixture(FolderAccess::Edit).await;
    folder.write("docs/file", b"x");
    folder.take_all().await;
    folder.rename("docs", "Docs");
    folder.scan().await;
    folder.send(&[b"theirs"]).await;
    let refused = folder
        .apply(vec![
            agree("Docs", Some(directory())),
            agree("Docs/file", Some(file(b"x"))),
            replace("docs", None, Some(directory())),
            replace("docs/added", None, Some(file(b"theirs"))),
            replace("docs/file", None, Some(file(b"theirs"))),
        ])
        .await;
    assert_eq!(
        refused,
        [(2, NotStorable), (3, NotStorable), (4, NotStorable)]
    );
    assert_eq!(folder.names(""), ["Docs"]);
    assert_eq!(folder.names("Docs"), ["file"]);
    assert_eq!(folder.read("Docs/file"), b"x");
    let scan = folder.scan().await;
    check(&scan, &[]);
    assert_eq!(left(&scan), [("docs", LeftBehindReason::NotStorable, 2)]);

    // Something that stays here is left of the other one: there is room now.
    folder.write("Docs/ignored.log", b"z");
    let refused = folder
        .apply(vec![remove("Docs/file"), remove("Docs")])
        .await;
    assert_eq!(refused, []);
    let scan = folder.scan().await;
    assert_eq!(
        scan.entries.first().map(|entry| entry.path.as_str()),
        Some("docs")
    );
    folder.send(&[b"theirs"]).await;
    let refused = folder
        .apply(vec![
            make("docs", directory()),
            make("docs/added", file(b"theirs")),
            make("docs/file", file(b"theirs")),
        ])
        .await;
    assert_eq!(refused, []);
    assert_eq!(folder.names(""), ["docs"]);
    assert_eq!(folder.names("docs"), ["added", "file", "ignored.log"]);
    let scan = folder.scan().await;
    check(&scan, &[]);
    assert_eq!(
        left(&scan),
        [("docs/ignored.log", LeftBehindReason::Ignored, 1)]
    );
}

/// A directory with build output does not get empty when its files are removed.
#[tokio::test]
async fn a_directory_that_the_workspace_renames_takes_along_what_only_the_machine_has() {
    for access in [FolderAccess::Edit, FolderAccess::Read] {
        let mut folder = fixture(access).await;
        folder.scan().await;
        folder.send(&[b"x", b"y"]).await;
        let made = vec![
            make("App/Inner/file", file(b"x")),
            make("App/top", file(b"y")),
        ];
        assert_eq!(folder.apply(made).await, []);
        folder.write("App/Inner/ignored.log", b"z");
        folder.scan().await;
        folder.send(&[b"x", b"y"]).await;
        let refused = folder
            .apply(vec![
                remove("App/top"),
                remove("App/Inner/file"),
                remove("App/Inner"),
                remove("App"),
                make("app", directory()),
                make("app/inner", directory()),
                make("app/inner/file", file(b"x")),
                make("app/top", file(b"y")),
            ])
            .await;
        assert_eq!(refused, [], "{access:?}");
        assert_eq!(folder.names(""), ["app"]);
        assert_eq!(folder.names("app"), ["inner", "top"]);
        assert_eq!(folder.names("app/inner"), ["file", "ignored.log"]);
        check(&folder.scan().await, &[]);
        assert_eq!(folder.apply(vec![]).await, []);
        folder.require(folder.epoch).await.unwrap();
    }
}

#[tokio::test]
async fn a_folder_that_only_receives_gets_its_names_back() {
    let mut folder = fixture(FolderAccess::Read).await;
    folder.scan().await;
    folder.send(&[b"x", b"y", b"z"]).await;
    let made = vec![
        make("Read.md", file(b"z")),
        make("docs", directory()),
        make("docs/Sub", directory()),
        make("docs/Sub/deep", file(b"y")),
        make("docs/file", file(b"x")),
    ];
    assert_eq!(folder.apply(made).await, []);
    folder.write("docs/own", b"mine");
    folder.rename("Read.md", "READ.md");
    folder.rename("docs/Sub", "docs/sub");
    folder.rename("docs", "DOCS");
    folder.write("DOCS/file", b"changed");
    let (dir, x, y) = (Some(directory()), Some(file(b"x")), Some(file(b"y")));
    let z = Some(file(b"z"));
    let scan = folder.scan().await;
    let gone = [
        ("Read.md", z.clone(), None),
        ("docs", dir.clone(), None),
        ("docs/Sub", dir.clone(), None),
        ("docs/Sub/deep", y.clone(), None),
        ("docs/file", x.clone(), None),
    ];
    check(&scan, &gone);
    folder.send(&[b"x", b"y", b"z"]).await;
    let back = gone
        .iter()
        .map(|(path, common, _)| replace(path, None, common.clone()))
        .collect();
    let refused = folder.apply(back).await;
    // What was changed as well comes with the next sync.
    assert_eq!(refused, [(4, NotAppliedReason::Changed)]);
    assert_eq!(folder.names(""), ["Read.md", "docs"]);
    assert_eq!(folder.names("docs"), ["Sub", "file", "own"]);
    assert_eq!(folder.read("docs/own"), b"mine");
    let changed = Some(file(b"changed"));
    let scan = folder.scan().await;
    check(&scan, &[("docs/file", x.clone(), changed.clone())]);
    folder.send(&[b"x"]).await;
    let change = replace("docs/file", changed, x);
    assert_eq!(folder.apply(vec![change]).await, []);
    folder.require(folder.epoch).await.unwrap();
}

/// A name with accents can be stored in two ways that look the same.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn another_normal_form_is_another_spelling() {
    let mut folder = fixture(FolderAccess::Edit).await;
    let (one, two) = ("caf\u{e9}", "cafe\u{301}");
    folder.write(&format!("{one}/file"), b"x");
    folder.take_all().await;
    folder.rename(one, two);
    let scan = folder.scan().await;
    assert_eq!(scan.unreported_count, 0);
    let found: Vec<_> = entries(&scan)
        .into_iter()
        .map(|(path, common, _)| (path.to_owned(), common.is_some()))
        .collect();
    let of = |name: &str, known| [(name.to_owned(), known), (format!("{name}/file"), known)];
    assert_eq!(found, [of(two, false), of(one, true)].concat());
}
