//! `knobly::files::file_notices()` on real files (spec 4.4; the cargo feature `watch`): an in-place write, a save by
//! rename and a new glob match each notify `finished`; a new glob match is `changed` first (created, still empty); a
//! delete and a rename away from a name of interest are only `changed` (the middle of a save, never its end); a
//! missing directory starts quietly; and a watch over the file
//! source with these notices and a clock it never reaches hands over a save. Each test waits for the notice itself.
#![cfg(feature = "watch")]

use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use knobly::files::{file_notices, file_source};
use knobly::io::{NoticeHandle, NoticeTargets, WatchedSpec};
use knobly::written::{Processor, WatchEvent, WatchOptions};
use knobly::NoticeKind;

/// How long a test waits for a notice that must come before it calls it a failure (never reached when green).
const DEADLINE: Duration = Duration::from_secs(10);

fn temp_dir(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("knobly-notices-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("parts")).unwrap();
    format!("{}/", dir.display())
}

fn start(targets: NoticeTargets) -> (Box<dyn NoticeHandle>, Receiver<NoticeKind>) {
    let (tx, rx) = channel();
    let handle = file_notices()
        .start(
            &targets,
            Arc::new(move |kind| {
                let _ = tx.send(kind);
            }),
        )
        .unwrap();
    (handle, rx)
}

/// Waits until a `finished` notice comes (a `changed` one may come first, while the writer writes).
fn wait_finished(rx: &Receiver<NoticeKind>) {
    loop {
        match rx.recv_timeout(DEADLINE) {
            Ok(NoticeKind::Finished) => return,
            Ok(NoticeKind::Changed) => continue,
            Err(e) => panic!("no finished notice: {e}"),
        }
    }
}

#[test]
fn a_file_written_in_place_is_finished() {
    let dir = temp_dir("in-place");
    let main = format!("{dir}main.conf");
    std::fs::write(&main, "x 1;\n").unwrap();
    let (handle, rx) = start(NoticeTargets::new(vec![main.clone()], vec![]));
    std::fs::write(&main, "x 2;\n").unwrap();
    wait_finished(&rx);
    handle.close();
}

#[test]
fn a_save_by_rename_into_place_is_finished() {
    let dir = temp_dir("rename");
    let main = format!("{dir}main.conf");
    std::fs::write(&main, "x 1;\n").unwrap();
    let staged = format!("{dir}main.conf.tmp");
    std::fs::write(&staged, "x 3;\n").unwrap();
    let (handle, rx) = start(NoticeTargets::new(vec![main.clone()], vec![]));
    std::fs::rename(&staged, &main).unwrap();
    wait_finished(&rx);
    handle.close();
}

#[test]
fn a_new_file_a_glob_matches_is_finished() {
    let dir = temp_dir("glob");
    let main = format!("{dir}main.conf");
    let (handle, rx) = start(NoticeTargets::new(
        vec![],
        vec![WatchedSpec::new("parts/*.conf", main)],
    ));
    std::fs::write(format!("{dir}parts/new.conf"), "n;\n").unwrap();
    wait_finished(&rx);
    handle.close();
}

/// The first notice that comes.
fn first(rx: &Receiver<NoticeKind>) -> NoticeKind {
    rx.recv_timeout(DEADLINE).expect("no notice")
}

#[test]
fn a_new_file_a_glob_matches_is_changed_when_created() {
    let dir = temp_dir("glob-created");
    let main = format!("{dir}main.conf");
    let (handle, rx) = start(NoticeTargets::new(
        vec![],
        vec![WatchedSpec::new("parts/*.conf", main)],
    ));
    std::fs::write(format!("{dir}parts/new.conf"), "n;\n").unwrap();
    assert_eq!(first(&rx), NoticeKind::Changed);
    wait_finished(&rx);
    handle.close();
}

#[test]
fn a_delete_of_a_file_of_interest_is_only_changed() {
    let dir = temp_dir("delete");
    let main = format!("{dir}main.conf");
    std::fs::write(&main, "x 1;\n").unwrap();
    let (handle, rx) = start(NoticeTargets::new(vec![main.clone()], vec![]));
    std::fs::remove_file(&main).unwrap();
    assert_eq!(first(&rx), NoticeKind::Changed);
    handle.close();
}

#[test]
fn a_rename_away_from_a_name_of_interest_is_only_changed() {
    let dir = temp_dir("rename-away");
    let main = format!("{dir}main.conf");
    std::fs::write(&main, "x 1;\n").unwrap();
    let (handle, rx) = start(NoticeTargets::new(vec![main.clone()], vec![]));
    // The first half of a save that moves the old file aside (vim's backup).
    std::fs::rename(&main, format!("{dir}main.conf~")).unwrap();
    assert_eq!(first(&rx), NoticeKind::Changed);
    handle.close();
}

#[test]
fn a_directory_that_does_not_exist_starts_quietly() {
    let dir = temp_dir("missing");
    let (handle, _rx) = start(NoticeTargets::new(
        vec![format!("{dir}missing/a.conf")],
        vec![],
    ));
    handle.close();
}

#[test]
fn a_watch_over_the_file_source_hands_over_a_save_on_its_notice() {
    let dir = temp_dir("watch");
    let main = format!("{dir}main.conf");
    std::fs::write(&main, "x 1;\n").unwrap();
    let mut watch = Processor::new(file_source(), vec![])
        .watch(
            &main,
            WatchOptions::new()
                .check_seconds(Duration::from_secs(3600)) // only the notice can bring the save in time
                .notices(file_notices()),
        )
        .unwrap();
    let handle = watch.handle();
    let first = watch.next().unwrap();
    assert!(matches!(first, WatchEvent::Loaded(_)));
    // If no notice comes, the deadline closes the watch and next() returns None.
    let (done, deadline) = channel::<()>();
    let guard = thread::spawn(move || {
        if deadline.recv_timeout(DEADLINE).is_err() {
            handle.close();
        }
    });
    std::fs::write(&main, "x 9;\n").unwrap();
    let event = watch.next();
    let _ = done.send(());
    guard.join().unwrap();
    match event {
        Some(WatchEvent::Loaded(graph)) => assert_eq!(graph.root().saved_text(), "x 9;\n"),
        other => panic!("expected the save, got {other:?}"),
    }
}
