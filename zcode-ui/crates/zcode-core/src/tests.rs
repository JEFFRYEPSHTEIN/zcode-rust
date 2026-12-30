use std::{fs, path::Path};

use super::{
    SearchLimits, files, search_project,
    state::{Effort, Mode, Recovery, Store, Submission},
};

fn root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("zcode-ui")).unwrap();
    fs::create_dir(root.path().join("zcode-ui/src")).unwrap();
    fs::write(
        root.path().join("zcode-ui/src/main.rs"),
        "fn main() {\n    println!(\"Rust core\");\n}\n",
    )
    .unwrap();
    root
}

fn write_history(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("tasks.json"),
        r#"{"tasks":[{"id":4,"title":"Ранняя версия","project":"ui","pinned":true,"archived":false,"messages":[{"text":"Старый текст","mode":"question","file":"src/main.rs","created":1}]}]}"#,
    )
    .unwrap();
}

#[test]
fn opens_legacy_history_and_updates_it_atomically() {
    let root = root();
    let state = root.path().join("zcode-ui/.state");
    write_history(&state);
    let mut store = Store::open(&state).unwrap();
    assert_eq!(store.snapshot().task(4).unwrap().title, "Ранняя версия");
    let id = store
        .update(|workspace| {
            workspace.submit(Submission {
                model: String::new(),
                provider: String::new(),
                references: String::new(),
                project: "ui".into(),
                effort: Effort::Max,
                id: 4,
                text: "Новое сообщение".into(),
                mode: Mode::Plan,
                file: String::new(),
            })
        })
        .unwrap();
    assert_eq!(id, 4);
    drop(store);
    let reopened = Store::open(&state).unwrap();
    assert_eq!(reopened.snapshot().task(4).unwrap().messages.len(), 2);
    assert!(!state.join("tasks.tmp").exists());
}

#[test]
fn failed_workspace_change_keeps_both_memory_and_disk_unchanged() {
    let root = root();
    let state = root.path().join("zcode-ui/.state");
    write_history(&state);
    let before = fs::read(state.join("tasks.json")).unwrap();
    let mut store = Store::open(&state).unwrap();
    let result = store.update(|workspace| {
        workspace.tasks[0].title = "Не сохранять".into();
        Err(super::state::Failure::Invalid)
    });
    assert!(result.is_err());
    assert_eq!(store.snapshot().task(4).unwrap().title, "Ранняя версия");
    assert_eq!(fs::read(state.join("tasks.json")).unwrap(), before);
}

#[test]
fn search_reads_only_allowlisted_files_and_returns_line_context() {
    let root = root();
    let project = files::project("ui").unwrap();
    let matches = search_project(root.path(), project, "RUST CORE", Default::default()).matches;
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].path, "src/main.rs");
    assert_eq!(matches[0].line, 2);
    assert!(matches[0].text.contains("Rust core"));
    assert!(
        search_project(root.path(), project, "not-present", Default::default())
            .matches
            .is_empty()
    );
    assert!(files::read(root.path(), project, "../zcode-ui/.state/tasks.json").is_err());
}

#[test]
fn search_reports_matches_over_the_limits() {
    let root = root();
    let src = root.path().join("zcode-ui/src");
    fs::write(src.join("main.rs"), "needle\n".repeat(60)).unwrap();
    fs::write(src.join("lib.rs"), "needle\n".repeat(5)).unwrap();
    let project = files::project("ui").unwrap();

    let report = search_project(root.path(), project, "needle", Default::default());
    assert_eq!((report.matches.len(), report.total), (45, 65));
    let in_main = report.matches.iter().filter(|m| m.path == "src/main.rs");
    assert_eq!(in_main.count(), 40);

    let limits = SearchLimits {
        max_results: 10,
        ..Default::default()
    };
    let report = search_project(root.path(), project, "needle", limits);
    assert_eq!((report.matches.len(), report.total), (10, 65));
}

#[test]
fn search_names_files_it_could_not_check() {
    let root = root();
    let src = root.path().join("zcode-ui/src");
    let limit = 128 * 1024;
    fs::write(src.join("app.rs"), "x".repeat(limit + 1)).unwrap();
    fs::write(src.join("lib.rs"), [0xff, 0xfe, 0x00]).unwrap();
    fs::write(src.join("ui.rs"), "y".repeat(limit)).unwrap();
    let project = files::project("ui").unwrap();
    let report = search_project(root.path(), project, "rust core", Default::default());
    assert_eq!(report.total, 1);
    // A file of exactly the limit is read; listed files that do not exist are not reported.
    let mut skipped = report.skipped;
    skipped.sort_unstable();
    assert_eq!(skipped, ["src/app.rs", "src/lib.rs"]);
}

#[cfg(unix)]
#[test]
fn symlinked_files_and_directories_are_not_read() {
    use std::os::unix::fs::symlink;
    let root = root();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), "outside secret").unwrap();
    fs::write(outside.path().join("style.css"), "outside secret").unwrap();
    let ui = root.path().join("zcode-ui");
    symlink(outside.path().join("secret.txt"), ui.join("src/lib.rs")).unwrap();
    symlink(outside.path(), ui.join("assets")).unwrap();
    let project = files::project("ui").unwrap();
    for file in ["src/lib.rs", "assets/style.css"] {
        let error = files::read(root.path(), project, file).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied, "{file}");
    }
    let report = search_project(root.path(), project, "outside secret", Default::default());
    assert_eq!(report.total, 0);
}

// A new source file must also be added to `PROJECTS`, or search and the file list miss it.
#[test]
fn ui_catalogue_lists_every_source_file() {
    let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let project = files::project("ui").unwrap();
    for (dir, extensions) in [
        ("src", &["rs"][..]),
        ("crates/zcode-core/src", &["rs"]),
        ("tests", &["rs", "cjs"]),
        ("assets", &["css", "js", "svg"]),
    ] {
        for entry in fs::read_dir(ui.join(dir)).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if extensions.iter().any(|e| name.ends_with(&format!(".{e}"))) {
                let file = format!("{dir}/{name}");
                assert!(project.files.contains(&file.as_str()), "{file} is missing");
            }
        }
    }
    for file in project.files {
        let size = fs::metadata(ui.join(file)).expect(file).len();
        assert!(size <= 128 * 1024, "{file} is too large to open");
    }
}

fn add_task(store: &mut Store, text: &str) -> u64 {
    let submission = Submission {
        model: String::new(),
        provider: String::new(),
        references: String::new(),
        project: "ui".into(),
        effort: Effort::Max,
        id: 0,
        text: text.into(),
        mode: Mode::Code,
        file: String::new(),
    };
    store.update(|w| w.submit(submission)).unwrap()
}

#[test]
fn damaged_history_is_restored_from_the_backup_without_losing_the_last_task() {
    let root = root();
    let state = root.path().join("state");
    let mut store = Store::open(&state).unwrap();
    assert_eq!(store.recovery(), None);
    add_task(&mut store, "Первая");
    add_task(&mut store, "Последняя");
    drop(store);

    let path = state.join("tasks.json");
    let good = fs::read(&path).unwrap();
    let damaged = &good[..good.len() / 2];
    fs::write(&path, damaged).unwrap();

    let mut store = Store::open(&state).unwrap();
    let Some(Recovery {
        restored: true,
        kept: Some(kept),
    }) = store.recovery().cloned()
    else {
        panic!("{:?}", store.recovery());
    };
    assert_eq!(store.snapshot().task(2).unwrap().title, "Последняя");
    assert_eq!(fs::read(state.join(kept)).unwrap(), damaged);
    assert_eq!(fs::read(&path).unwrap(), good);
    store.dismiss_recovery();
    assert_eq!(store.recovery(), None);
    assert_eq!(add_task(&mut store, "Ещё одна"), 3);
    drop(store);
    assert_eq!(Store::open(&state).unwrap().recovery(), None);
}

#[test]
fn missing_history_is_restored_from_the_backup() {
    let root = root();
    let state = root.path().join("state");
    let mut store = Store::open(&state).unwrap();
    add_task(&mut store, "Задача");
    drop(store);
    fs::remove_file(state.join("tasks.json")).unwrap();
    let store = Store::open(&state).unwrap();
    let restored = Recovery {
        restored: true,
        kept: None,
    };
    assert_eq!(store.recovery(), Some(&restored));
    assert_eq!(store.snapshot().tasks.len(), 1);
}

#[test]
fn damaged_history_and_backup_are_both_kept_and_the_app_still_opens() {
    let root = root();
    let state = root.path().join("state");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("tasks.json"), "{\"tasks\":[").unwrap();
    fs::write(state.join("tasks.backup.json"), "").unwrap();
    let mut store = Store::open(&state).unwrap();
    assert!(!store.recovery().unwrap().restored);
    assert!(store.snapshot().tasks.is_empty());
    add_task(&mut store, "Новая");
    let kept = fs::read_dir(&state)
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("tasks.damaged-")
        })
        .count();
    assert_eq!(kept, 2);
}

#[test]
fn existing_history_gets_a_backup_on_first_open() {
    let root = root();
    let state = root.path().join("state");
    write_history(&state);
    drop(Store::open(&state).unwrap());
    assert_eq!(
        fs::read(state.join("tasks.json")).unwrap(),
        fs::read(state.join("tasks.backup.json")).unwrap()
    );
}

#[test]
fn failed_write_keeps_history_and_backup_unchanged() {
    let root = root();
    let state = root.path().join("state");
    let mut store = Store::open(&state).unwrap();
    add_task(&mut store, "Сохранена");
    let before = fs::read(state.join("tasks.json")).unwrap();
    // A directory in place of the temporary file makes the write fail.
    fs::create_dir(state.join("tasks.tmp")).unwrap();
    let result = store.update(|w| {
        w.tasks[0].title = "Не сохранена".into();
        Ok(1)
    });
    assert!(result.is_err());
    assert_eq!(store.snapshot().task(1).unwrap().title, "Сохранена");
    assert_eq!(fs::read(state.join("tasks.json")).unwrap(), before);
    assert_eq!(fs::read(state.join("tasks.backup.json")).unwrap(), before);
}
