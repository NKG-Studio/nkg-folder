use super::*;
use std::{
    fs,
    os::windows::{ffi::OsStringExt, process::CommandExt},
    process::Command,
};

#[test]
fn recursive_usage_lazy_rows_and_junctions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("项目");
    let child = root.join("Assets");
    fs::create_dir_all(child.join("Empty")).unwrap();
    let link = child.join("loop");
    let output = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&root)
        .creation_flags(0x08000000)
        .output()
        .unwrap();
    assert!(output.status.success());
    let native = std::ffi::OsString::from_wide(&[0xd800, 46, 116]);
    fs::write(child.join(&native), vec![42; 65536]).unwrap();
    fs::write(root.join("a.txt"), b"test").unwrap();
    let session = Session::start(root.clone(), egui::Context::default());
    let next = || {
        session
            .updates
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
    };
    let allocated = loop {
        match next() {
            Update::Progress(..) => continue,
            Update::Ready(stats, warning) => {
                assert!(warning.is_empty(), "{warning}");
                assert_eq!(
                    (stats.bytes, stats.files, stats.folders, stats.links),
                    (65540, 2, 2, 1)
                );
                break stats.allocated;
            }
            _ => panic!("missing totals"),
        }
    };
    let Update::Children(0, rows, true, _) = next() else {
        panic!()
    };
    assert_eq!(
        allocated,
        rows.iter().map(|e| e.stats.allocated).sum::<u64>()
    );
    assert_eq!(rows[0].stats.bytes, 65536);
    assert_eq!(rows[1].path, PathBuf::from("a.txt"));
    let id = rows[0].id.unwrap();
    session.requests.send(Request::List(id)).unwrap();
    let Update::Children(parent, rows, true, _) = next() else {
        panic!()
    };
    assert_eq!(parent, id);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].path, PathBuf::from(native));
    assert_eq!(rows[1].stats.files, 0);
    assert!(scan::Tree::scan(link.clone(), &AtomicBool::new(false), &mut |_| true).is_err());
    fs::remove_dir(link).unwrap();
}

#[test]
fn partial_directory_deletion_refreshes_only_survivors_with_stable_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("cache");
    fs::create_dir_all(dir.join("nested")).unwrap();
    fs::create_dir(root.join("sibling")).unwrap();
    fs::write(dir.join("large.bin"), vec![0; 65536]).unwrap();
    fs::write(dir.join("nested/keep"), vec![1; 8192]).unwrap();
    let session = Session::start(root.to_owned(), egui::Context::default());
    let next = || {
        session
            .updates
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap()
    };
    while !matches!(next(), Update::Ready(..)) {}
    let Update::Children(0, mut rows, true, _) = next() else {
        panic!()
    };
    let old = rows.remove(0);
    let sibling = rows[0].id;
    fs::remove_file(dir.join("large.bin")).unwrap();
    fs::create_dir(root.join("unrelated")).unwrap();
    session
        .requests
        .send(Request::Reconcile {
            parent: 0,
            old,
            failed: true,
        })
        .unwrap();
    let Update::Changed(Some(entry), _) = next() else {
        panic!()
    };
    assert_eq!(
        (entry.stats.files, entry.stats.folders, entry.stats.bytes),
        (1, 1, 8192)
    );
    session.requests.send(Request::List(0)).unwrap();
    let Update::Children(0, rows, true, _) = next() else {
        panic!()
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].id, sibling);
    session
        .requests
        .send(Request::List(entry.id.unwrap()))
        .unwrap();
    let Update::Children(_, children, true, _) = next() else {
        panic!()
    };
    session
        .requests
        .send(Request::List(children[0].id.unwrap()))
        .unwrap();
    let Update::Children(_, files, true, _) = next() else {
        panic!()
    };
    assert_eq!(files[0].path, PathBuf::from("keep"));
}

#[test]
fn multiple_buffers_cancellation_and_missing_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_owned();
    for i in 0..650 {
        fs::write(root.join(format!("{i}-{}", "x".repeat(60))), vec![0; i]).unwrap();
    }
    let stop = AtomicBool::new(false);
    let mut tree = scan::Tree::scan(root.clone(), &stop, &mut |update| {
        if let Update::Ready(total, _) = update {
            assert_eq!(total.files, 650);
            assert_eq!(total.bytes, 649 * 650 / 2);
        }
        true
    })
    .unwrap()
    .unwrap();
    let mut sizes = vec![];
    tree.list(0, &stop, &mut |update| {
        let Update::Children(_, entries, done, _) = update else {
            panic!()
        };
        assert!(
            entries
                .windows(2)
                .all(|w| w[0].stats.allocated >= w[1].stats.allocated)
        );
        sizes.push((entries.len(), done));
        true
    })
    .unwrap();
    assert_eq!(sizes, [(512, false), (138, true)]);
    assert!(scan::Tree::scan(root.join("missing"), &stop, &mut |_| true).is_err());
    stop.store(true, Ordering::Relaxed);
    assert!(
        scan::Tree::scan(root, &stop, &mut |_| panic!("cancelled scan published"))
            .unwrap()
            .is_none()
    );
}
