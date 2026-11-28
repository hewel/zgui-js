use std::{
    fs,
    os::unix::fs::symlink,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use host_services::{
    files::FileMode,
    locale::LocaleContext,
    system_files::{EntryKind, ReadOptions, Root, Scope},
};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "zgui-system-files-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn symlink_metadata_does_not_redeem_target_authority() {
    let temp = Temp::new();
    let home = temp.0.join("home");
    let disk = temp.0.join("disk");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&disk).unwrap();
    fs::write(disk.join("note.txt"), "outside").unwrap();
    symlink("../disk", home.join("img10")).unwrap();
    symlink("absent", home.join("img2")).unwrap();
    let root = Root::open(&home, FileMode::ReadWrite).unwrap();
    let mut scope = Scope::new(root);
    let locale = LocaleContext::live();
    let first = scope
        .read_dir(
            "",
            &ReadOptions {
                page_size: 1,
                ..ReadOptions::default()
            },
            &locale,
        )
        .unwrap();
    assert_eq!(first.total_entries, 2);
    assert_eq!(first.entries[0].relative_path, "img2");
    assert!(first.entries[0].symlink_broken);
    let second = scope
        .read_dir(
            "",
            &ReadOptions {
                cursor: first.next_cursor,
                page_size: 1,
                ..ReadOptions::default()
            },
            &locale,
        )
        .unwrap();
    assert!(second.next_cursor.is_none());
    let link = scope.lstat("img10").unwrap();
    assert_eq!(link, second.entries[0]);
    assert_eq!(link.kind, EntryKind::Symlink);
    assert_eq!(link.symlink_target.as_deref(), Some("../disk"));
    assert_eq!(link.symlink_target_kind, Some(EntryKind::Dir));
    assert!(!link.symlink_broken);
    assert_eq!(
        scope.lstat("img10/note.txt").unwrap_err().code,
        "E_PATH_ESCAPE"
    );
    // Checking only the final canonical path would grant traversal through an
    // ungranted mount that links back to an otherwise accessible directory.
    symlink("../home", disk.join("return")).unwrap();
    assert_eq!(
        scope.lstat("img10/return/img2").unwrap_err().code,
        "E_PATH_ESCAPE"
    );
    scope.add_root(Root::open(&disk, FileMode::Read).unwrap());
    assert_eq!(
        scope.lstat("img10/note.txt").unwrap().mime_type,
        "text/plain"
    );
    assert!(scope.lstat("img10/return/img2").unwrap().symlink_broken);
    assert_eq!(
        scope
            .remove_permanent("img10/note.txt", false)
            .unwrap_err()
            .code,
        "E_CAPABILITY"
    );
    assert!(disk.join("note.txt").is_file());
}

#[test]
fn recursive_removal_unlinks_only_the_symlink() {
    let temp = Temp::new();
    fs::create_dir(temp.0.join("target")).unwrap();
    fs::write(temp.0.join("target/keep.txt"), "keep").unwrap();
    symlink("target", temp.0.join("shortcut")).unwrap();
    let scope = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    scope.remove_permanent("shortcut", true).unwrap();
    assert!(fs::symlink_metadata(temp.0.join("shortcut")).is_err());
    assert_eq!(
        fs::read_to_string(temp.0.join("target/keep.txt")).unwrap(),
        "keep"
    );
}

#[test]
fn recursive_removal_cancels_between_unlinks_in_one_tree() {
    use host_services::system_files::{EntryRef, Job, run_job};
    use std::sync::atomic::AtomicBool;

    let temp = Temp::new();
    let nested = temp.0.join("tree/nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("first"), b"first").unwrap();
    fs::write(nested.join("second"), b"second").unwrap();
    let scope = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    let cancelled = AtomicBool::new(false);
    let result = run_job(
        Job::RemovePermanent {
            entries: vec![EntryRef::new(scope, "tree".into())],
            recursive: true,
        },
        None,
        &cancelled,
        |_| panic!("unexpected conflict"),
        |progress| {
            if progress.items_completed == 0 {
                cancelled.store(true, Ordering::Release);
            }
        },
    );
    assert_eq!(result.unwrap_err().code, "Cancelled");
    assert_eq!(fs::read_dir(nested).unwrap().count(), 1);
}

#[test]
fn copy_streams_large_files_and_cancels_without_publishing_partial_data() {
    use host_services::system_files::{EntryRef, Job, Progress, run_job};
    use sha2::{Digest, Sha256};
    use std::{
        io::{Read, Write},
        sync::atomic::AtomicBool,
    };

    let temp = Temp::new();
    fs::create_dir(temp.0.join("dst")).unwrap();
    let mut source = fs::File::create(temp.0.join("big.bin")).unwrap();
    for index in 0..80_u8 {
        source.write_all(&vec![index; 256 * 1024]).unwrap();
    }
    let root = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    let make_job = || Job::Copy {
        sources: vec![EntryRef::new(root.clone(), "big.bin".into())],
        destination: EntryRef::new(root.clone(), "dst".into()),
    };
    let cancelled = AtomicBool::new(false);
    let result = run_job(
        make_job(),
        None,
        &cancelled,
        |_| panic!("unexpected conflict"),
        |progress: &Progress| {
            if progress.bytes_completed > 0 {
                assert!(progress.bytes_completed < progress.bytes_total);
                cancelled.store(true, Ordering::Release);
            }
        },
    );
    assert_eq!(result.unwrap_err().code, "Cancelled");
    assert_eq!(fs::read_dir(temp.0.join("dst")).unwrap().count(), 0);
    cancelled.store(false, Ordering::Release);
    run_job(
        make_job(),
        None,
        &cancelled,
        |_| panic!("unexpected conflict"),
        |_| {},
    )
    .unwrap();
    let digest = |path| {
        let mut file = fs::File::open(path).unwrap();
        let mut digest = Sha256::new();
        let mut chunk = [0_u8; 32768];
        loop {
            let size = file.read(&mut chunk).unwrap();
            if size == 0 {
                return digest.finalize();
            }
            digest.update(&chunk[..size]);
        }
    };
    assert_eq!(
        digest(temp.0.join("big.bin")),
        digest(temp.0.join("dst/big.bin"))
    );
}

#[test]
fn conflicting_transfer_pauses_before_any_overwrite() {
    use host_services::system_files::{ConflictAction, ConflictResolution, EntryRef, Job, run_job};
    use std::sync::{atomic::AtomicBool, mpsc::sync_channel};
    let temp = Temp::new();
    fs::create_dir(temp.0.join("src")).unwrap();
    fs::create_dir(temp.0.join("dst")).unwrap();
    fs::write(temp.0.join("src/report.txt"), "incoming").unwrap();
    let root = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    for (action, expected) in [
        (ConflictAction::Skip, "existing"),
        (ConflictAction::AutoRename, "existing"),
        (ConflictAction::Cancel, "existing"),
        (ConflictAction::Overwrite, "incoming"),
    ] {
        fs::write(temp.0.join("dst/report.txt"), "existing").unwrap();
        let job = Job::Copy {
            sources: vec![EntryRef::new(root.clone(), "src/report.txt".into())],
            destination: EntryRef::new(root.clone(), "dst".into()),
        };
        let (notify, paused) = sync_channel(0);
        let (resume, decision) = sync_channel(0);
        let worker = std::thread::spawn(move || {
            run_job(
                job,
                None,
                &AtomicBool::new(false),
                |conflict| {
                    notify.send(conflict).unwrap();
                    decision.recv().unwrap()
                },
                |_| {},
            )
        });
        let conflict = paused.recv().unwrap();
        assert_eq!(conflict.destination_path, "dst/report.txt");
        assert_eq!(
            fs::read_to_string(temp.0.join("dst/report.txt")).unwrap(),
            "existing"
        );
        resume
            .send(ConflictResolution {
                action,
                apply_to_all: false,
            })
            .unwrap();
        let result = worker.join().unwrap();
        if action == ConflictAction::Cancel {
            assert_eq!(result.unwrap_err().code, "Cancelled");
        } else {
            result.unwrap();
        }
        assert_eq!(
            fs::read_to_string(temp.0.join("dst/report.txt")).unwrap(),
            expected
        );
    }
    assert_eq!(
        fs::read_to_string(temp.0.join("dst/report (1).txt")).unwrap(),
        "incoming"
    );
}

#[test]
fn freedesktop_trash_publishes_info_and_restores_the_original_path() {
    use host_services::system_files::{EntryRef, Job, JobResult, Trash, run_job};
    use std::sync::atomic::AtomicBool;
    let temp = Temp::new();
    let data_home = temp.0.join("data");
    let root = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    let trash = Trash::new(data_home.clone());
    let run = |job| {
        run_job(
            job,
            Some(&trash),
            &AtomicBool::new(false),
            |_| panic!("unexpected conflict"),
            |_| {},
        )
        .unwrap()
    };
    fs::write(temp.0.join("report #1.txt"), "recovery").unwrap();
    run(Job::Trash {
        entries: vec![EntryRef::new(root.clone(), "report #1.txt".into())],
    });
    assert!(!temp.0.join("report #1.txt").exists());
    assert_eq!(
        fs::read_to_string(data_home.join("Trash/files/report #1.txt")).unwrap(),
        "recovery"
    );
    let info_path = data_home.join("Trash/info/report #1.txt.trashinfo");
    let info = fs::read_to_string(&info_path).unwrap();
    assert!(info.starts_with("[Trash Info]\nPath=/"));
    assert!(info.contains("/report%20%231.txt\nDeletionDate="));
    assert_eq!(
        info.lines()
            .last()
            .unwrap()
            .trim_start_matches("DeletionDate=")
            .len(),
        19
    );
    let JobResult::Trash(entries) = run(Job::ListTrash {
        roots: vec![root.root().clone()],
    }) else {
        panic!("expected a Trash inventory");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "report #1.txt");
    run(Job::RestoreFromTrash {
        ids: vec![entries[0].id.clone()],
        roots: vec![root.root().clone()],
    });
    assert!(!info_path.exists());
    assert!(!data_home.join("Trash/files/report #1.txt").exists());
    assert_eq!(
        fs::read_to_string(temp.0.join("report #1.txt")).unwrap(),
        "recovery"
    );
}

#[test]
fn freedesktop_thumbnail_matches_source_seconds() {
    use host_services::system_files::{ThumbnailSize, cached_thumbnail, thumbnail_key};
    use std::os::unix::fs::MetadataExt;

    let temp = Temp::new();
    let file = temp.0.join("picture #1.png");
    fs::write(&file, "source").unwrap();
    assert_eq!(
        thumbnail_key(std::path::Path::new("/path/to/image.png")).unwrap(),
        "88e2b304a2e2fce3c76791eaffc5996e",
    );
    let cache = temp.0.join("cache");
    let dir = cache.join("thumbnails/normal");
    fs::create_dir_all(&dir).unwrap();
    let thumbnail = dir.join(format!("{}.png", thumbnail_key(&file).unwrap()));
    let mtime = fs::metadata(&file).unwrap().mtime();
    let png = |seconds| {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut push = |kind: &[u8; 4], data: &[u8]| {
            png.extend_from_slice(&(data.len() as u32).to_be_bytes());
            png.extend_from_slice(kind);
            png.extend_from_slice(data);
            let mut crc = flate2::Crc::new();
            crc.update(kind);
            crc.update(data);
            png.extend_from_slice(&crc.sum().to_be_bytes());
        };
        push(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0]);
        push(b"tEXt", format!("Thumb::MTime\0{seconds}").as_bytes());
        push(b"IDAT", &[0x78, 0x9c, 0x63, 0x60, 0, 0, 0, 2, 0, 1]);
        push(b"IEND", &[]);
        png
    };
    let valid = png(mtime);
    fs::write(&thumbnail, &valid).unwrap();
    let scope = Scope::new(Root::open(&temp.0, FileMode::Read).unwrap());
    assert_eq!(
        cached_thumbnail(&scope, "picture #1.png", ThumbnailSize::Normal, &cache)
            .unwrap()
            .as_deref(),
        Some(valid.as_slice())
    );
    fs::write(&thumbnail, png(mtime - 1)).unwrap();
    assert!(
        cached_thumbnail(&scope, "picture #1.png", ThumbnailSize::Normal, &cache)
            .unwrap()
            .is_none()
    );
}

#[test]
fn copy_overwrite_cannot_destroy_a_source_ancestor() {
    use host_services::system_files::{ConflictAction, ConflictResolution, EntryRef, Job, run_job};
    use std::sync::atomic::AtomicBool;
    let temp = Temp::new();
    fs::create_dir_all(temp.0.join("same/same")).unwrap();
    fs::write(temp.0.join("same/keep"), "original sibling").unwrap();
    fs::write(temp.0.join("same/same/inside"), "copy source").unwrap();
    let scope = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    let error = run_job(
        Job::Copy {
            sources: vec![EntryRef::new(scope.clone(), "same/same".into())],
            destination: EntryRef::new(scope, String::new()),
        },
        None,
        &AtomicBool::new(false),
        |_| ConflictResolution {
            action: ConflictAction::Overwrite,
            apply_to_all: false,
        },
        |_| {},
    )
    .unwrap_err();
    assert_eq!(error.code, "InvalidPath");
    assert_eq!(
        fs::read_to_string(temp.0.join("same/keep")).unwrap(),
        "original sibling"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("same/same/inside")).unwrap(),
        "copy source"
    );
}

#[test]
fn unsafe_home_trash_is_unavailable_without_deleting_source() {
    use host_services::system_files::{EntryRef, Job, Trash, run_job};
    use std::sync::atomic::AtomicBool;
    let temp = Temp::new();
    let data_home = temp.0.join("data");
    fs::create_dir(&data_home).unwrap();
    fs::create_dir(temp.0.join("other")).unwrap();
    symlink("../other", data_home.join("Trash")).unwrap();
    fs::write(temp.0.join("keep"), "original").unwrap();
    let root = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    let error = run_job(
        Job::Trash {
            entries: vec![EntryRef::new(root, "keep".into())],
        },
        Some(&Trash::new(data_home)),
        &AtomicBool::new(false),
        |_| panic!("unexpected conflict"),
        |_| {},
    )
    .unwrap_err();
    assert_eq!(error.code, "E_TRASH_UNAVAILABLE");
    assert_eq!(fs::read_to_string(temp.0.join("keep")).unwrap(), "original");
    assert_eq!(fs::read_dir(temp.0.join("other")).unwrap().count(), 0);
}

fn cross_device_destination(from: &Temp) -> Option<Temp> {
    use std::{os::unix::fs::MetadataExt, path::Path};

    let shm = Path::new("/dev/shm");
    let source_device = fs::metadata(&from.0).unwrap().dev();
    if !fs::metadata(shm).is_ok_and(|meta| meta.dev() != source_device) {
        return None;
    }
    let dest = shm.join(from.0.file_name().unwrap());
    match fs::create_dir(&dest) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return None;
        }
        result => result.unwrap(),
    }
    Some(Temp(dest))
}

#[test]
fn cross_device_move_streams_and_preserves_mode_and_mtime() {
    use host_services::system_files::{EntryRef, Job, run_job};
    use std::{
        os::unix::fs::{MetadataExt, PermissionsExt},
        sync::atomic::AtomicBool,
    };

    let from = Temp::new();
    let Some(dest) = cross_device_destination(&from) else {
        return; // No writable second filesystem in this test environment.
    };
    let path = from.0.join("payload");
    fs::write(&path, b"cross device").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let before = fs::metadata(&path).unwrap();
    let src = Scope::new(Root::open(&from.0, FileMode::ReadWrite).unwrap());
    let dst = Scope::new(Root::open(&dest.0, FileMode::ReadWrite).unwrap());
    let mut transferred = false;
    run_job(
        Job::Move {
            sources: vec![EntryRef::new(src, "payload".into())],
            destination: EntryRef::new(dst, String::new()),
        },
        None,
        &AtomicBool::new(false),
        |_| panic!("unexpected conflict"),
        |progress| {
            transferred |= progress.items_completed == 0 && progress.bytes_completed > 0;
        },
    )
    .unwrap();
    assert!(transferred, "cross-device move copied before committing");
    assert!(!path.exists());
    let target = dest.0.join("payload");
    assert_eq!(fs::read(&target).unwrap(), b"cross device");
    let after = fs::metadata(target).unwrap();
    assert_eq!(after.mode() & 0o7777, 0o640);
    assert_eq!(
        (after.mtime(), after.mtime_nsec()),
        (before.mtime(), before.mtime_nsec())
    );
}

#[test]
fn cross_device_move_preserves_a_modified_source_file() {
    use host_services::system_files::{EntryRef, Job, run_job};
    use std::{fs::FileTimes, sync::atomic::AtomicBool, time::SystemTime};

    let from = Temp::new();
    let Some(dest) = cross_device_destination(&from) else {
        return;
    };
    let source = from.0.join("payload");
    fs::write(&source, b"before").unwrap();
    fs::File::open(&source)
        .unwrap()
        .set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
        .unwrap();
    let src = Scope::new(Root::open(&from.0, FileMode::ReadWrite).unwrap());
    let dst = Scope::new(Root::open(&dest.0, FileMode::ReadWrite).unwrap());
    let result = run_job(
        Job::Move {
            sources: vec![EntryRef::new(src, "payload".into())],
            destination: EntryRef::new(dst, String::new()),
        },
        None,
        &AtomicBool::new(false),
        |_| panic!("unexpected conflict"),
        |progress| {
            if progress.items_completed == 0 {
                fs::write(&source, b"edited").unwrap(); // Same length and inode; only mtime differs.
            }
        },
    );
    assert_eq!(result.unwrap_err().code, "Io");
    assert_eq!(fs::read(source).unwrap(), b"edited");
    assert_eq!(fs::read(dest.0.join("payload")).unwrap(), b"before");
}

#[test]
fn cross_device_directory_move_preserves_entries_added_after_copying_a_subdirectory() {
    use host_services::system_files::{EntryRef, Job, run_job};
    use std::sync::atomic::AtomicBool;

    let from = Temp::new();
    let Some(dest) = cross_device_destination(&from) else {
        return;
    };
    let source = from.0.join("tree");
    fs::create_dir_all(source.join("left")).unwrap();
    fs::create_dir_all(source.join("right")).unwrap();
    fs::write(source.join("left/copied"), b"L").unwrap();
    fs::write(source.join("right/copied"), b"RR").unwrap();
    let src = Scope::new(Root::open(&from.0, FileMode::ReadWrite).unwrap());
    let dst = Scope::new(Root::open(&dest.0, FileMode::ReadWrite).unwrap());
    let mut first = None;
    let result = run_job(
        Job::Move {
            sources: vec![EntryRef::new(src, "tree".into())],
            destination: EntryRef::new(dst, String::new()),
        },
        None,
        &AtomicBool::new(false),
        |_| panic!("unexpected conflict"),
        |progress| match progress.bytes_completed {
            1 => first = Some("left"),
            2 => first = Some("right"),
            3 => fs::write(source.join(first.unwrap()).join("new"), b"keep").unwrap(),
            _ => unreachable!(),
        },
    );
    assert_eq!(result.unwrap_err().code, "Io");
    let first = first.unwrap();
    assert_eq!(fs::read(source.join(first).join("new")).unwrap(), b"keep");
    assert!(!source.join(first).join("copied").exists());
    assert!(!dest.0.join("tree").join(first).join("new").exists());
    assert_eq!(fs::read(dest.0.join("tree/left/copied")).unwrap(), b"L");
    assert_eq!(fs::read(dest.0.join("tree/right/copied")).unwrap(), b"RR");
}

#[test]
fn authorized_regular_input_has_fresh_offsets_and_bounded_reads() {
    use std::{
        ffi::CString,
        fs::File,
        io::{Read, Seek, SeekFrom},
        os::{
            fd::AsRawFd,
            unix::{ffi::OsStrExt, net::UnixListener},
        },
    };
    let temp = Temp::new();
    let grant = temp.0.join("grant");
    let another = temp.0.join("other");
    fs::create_dir(&grant).unwrap();
    fs::create_dir(&another).unwrap();
    fs::write(another.join("input"), "éabc").unwrap();
    fs::write(grant.join("invalid"), [0xff]).unwrap();
    symlink("../other/input", grant.join("link")).unwrap();
    let fifo = CString::new(grant.join("fifo").as_os_str().as_bytes()).unwrap();
    // SAFETY: fifo is a live NUL-terminated filesystem pathname.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let _socket = UnixListener::bind(grant.join("socket")).unwrap();
    let mut scope = Scope::new(Root::open(&grant, FileMode::ReadWrite).unwrap());
    assert_eq!(
        scope.open_regular_input("link").unwrap_err().code,
        "E_PATH_ESCAPE"
    );
    scope.add_root(Root::open(&another, FileMode::Read).unwrap());
    for path in ["", "fifo", "socket"] {
        assert_eq!(
            scope.open_regular_input(path).unwrap_err().code,
            "InvalidPath"
        );
    }
    let mut first = File::from(scope.open_regular_input("link").unwrap());
    let mut second = File::from(scope.open_regular_input("link").unwrap());
    symlink(
        format!("/proc/self/fd/{}", first.as_raw_fd()),
        grant.join("magic"),
    )
    .unwrap();
    assert_eq!(
        scope.open_regular_input("magic").unwrap_err().code,
        "E_PATH_ESCAPE"
    );
    first.seek(SeekFrom::Start(2)).unwrap();
    let mut bytes = [0; 2];
    second.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, "é".as_bytes());
    let mut rest = String::new();
    first.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "abc");
    assert_eq!(scope.read_file_text("link", 5).unwrap(), "éabc");
    assert_eq!(
        scope.read_file_text("link", 4).unwrap_err().code,
        "TooLarge"
    );
    assert_eq!(
        scope.read_file_text("invalid", 1).unwrap_err().code,
        "InvalidUtf8"
    );
    assert_eq!(scope.read_file_bytes("link", 3, 50).unwrap(), b"bc");
    assert!(scope.read_file_bytes("link", 50, 3).unwrap().is_empty());
    assert_eq!(
        scope.read_file_bytes("link", u64::MAX, 1).unwrap_err().code,
        "InvalidOffset"
    );
    let dir = scope.open_archive_destination_dir("").unwrap();
    assert!(
        rustix::io::fcntl_getfd(&dir)
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    assert!(File::from(dir).metadata().unwrap().is_dir());
    let read_only = Scope::new(Root::open(&grant, FileMode::Read).unwrap());
    assert_eq!(
        read_only.open_archive_destination_dir("").unwrap_err().code,
        "E_CAPABILITY"
    );
}

fn rename_items(pairs: &[(&str, &str)]) -> Vec<host_services::system_files::RenameItem> {
    pairs
        .iter()
        .map(
            |(source, destination)| host_services::system_files::RenameItem {
                source_name: (*source).into(),
                destination_name: (*destination).into(),
            },
        )
        .collect()
}

#[test]
fn rename_cycles_and_case_changes_use_only_same_parent_basenames() {
    use host_services::system_files::{EntryRef, Job, JobResult, RenameOutcome, run_job};
    use std::sync::atomic::AtomicBool;
    let temp = Temp::new();
    fs::write(temp.0.join("a"), b"A").unwrap();
    fs::create_dir(temp.0.join("b")).unwrap();
    fs::write(temp.0.join("b/file"), b"B").unwrap();
    fs::write(temp.0.join("c"), b"C").unwrap();
    fs::write(temp.0.join("case"), b"same").unwrap();
    let scope = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    let run = |pairs: &[(&str, &str)]| {
        run_job(
            Job::Rename {
                directory: EntryRef::new(scope.clone(), String::new()),
                items: rename_items(pairs),
            },
            None,
            &AtomicBool::new(false),
            |_| panic!("not an external conflict"),
            |_| {},
        )
    };
    for invalid in [
        vec![("a", "../escape")],
        vec![("a", "\\x2e\\x2e")],
        vec![("a", "\\x00")],
        vec![("a", "same"), ("b", "\\x73ame")],
        vec![("a", "a"), ("\\x61", "b")],
    ] {
        assert_eq!(run(&invalid).unwrap_err().code, "InvalidPath");
    }
    let JobResult::Rename(report) =
        run(&[("a", "b"), ("b", "c"), ("c", "a"), ("case", "Case")]).unwrap()
    else {
        panic!("expected per-item outcomes");
    };
    assert!(
        report
            .items
            .iter()
            .all(|item| item.outcome == RenameOutcome::Completed)
    );
    assert_eq!(fs::read(temp.0.join("a")).unwrap(), b"C");
    assert_eq!(fs::read(temp.0.join("b")).unwrap(), b"A");
    assert_eq!(fs::read(temp.0.join("c/file")).unwrap(), b"B");
    assert_eq!(fs::read(temp.0.join("Case")).unwrap(), b"same");
    assert!(!temp.0.join("case").exists());
    assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 4);
}

#[test]
fn late_rename_collision_rolls_back_publications_and_preserves_external_backup() {
    use host_services::system_files::{
        ConflictAction, ConflictResolution, EntryRef, Job, JobResult, RenameOutcome, run_job,
    };
    use std::sync::atomic::AtomicBool;
    let temp = Temp::new();
    for name in ["a", "b", "c", "external"] {
        fs::write(temp.0.join(name), name).unwrap();
    }
    let scope = Scope::new(Root::open(&temp.0, FileMode::ReadWrite).unwrap());
    let JobResult::Rename(report) = run_job(
        Job::Rename {
            directory: EntryRef::new(scope, String::new()),
            items: rename_items(&[("a", "first"), ("b", "obstruction"), ("c", "external")]),
        },
        None,
        &AtomicBool::new(false),
        |conflict| {
            assert_eq!(conflict.destination_path, "external");
            // This target was previously checked and is not approved for overwrite.
            fs::write(temp.0.join("obstruction"), b"another writer").unwrap();
            ConflictResolution {
                action: ConflictAction::Overwrite,
                apply_to_all: false,
            }
        },
        |_| {},
    )
    .unwrap() else {
        panic!("expected rename report");
    };
    assert_eq!(report.items[0].outcome, RenameOutcome::RolledBack);
    assert!(matches!(
        report.items[1].outcome,
        RenameOutcome::Failed {
            code: "AlreadyExists",
            ..
        }
    ));
    assert_eq!(report.items[2].outcome, RenameOutcome::RolledBack);
    for name in ["a", "b", "c", "external"] {
        assert_eq!(fs::read_to_string(temp.0.join(name)).unwrap(), name);
    }
    assert_eq!(
        fs::read(temp.0.join("obstruction")).unwrap(),
        b"another writer"
    );
    assert!(!temp.0.join("first").exists());
    assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 5);
}

#[test]
fn watch_reports_encoded_immediate_names_and_invalidates_the_original_directory() {
    use host_services::system_files::SystemDirectoryWatcher;
    use std::{
        ffi::OsStr,
        os::unix::ffi::OsStrExt,
        sync::{Arc, mpsc},
        time::{Duration, Instant},
    };
    for move_dir in [true, false] {
        let temp = Temp::new();
        let watched = temp.0.join("watched");
        fs::create_dir_all(watched.join("nested")).unwrap();
        let scope = Scope::new(Root::open(&temp.0, FileMode::Read).unwrap());
        let confined = Scope::new(scope.root().clone().confine_to_entry(OsStr::new("watched")));
        assert_eq!(
            SystemDirectoryWatcher::start(&confined, "watched", 10, Arc::new(|| {}))
                .unwrap_err()
                .code,
            "E_CAPABILITY"
        );
        let (tx, inbox) = mpsc::channel();
        let watch = SystemDirectoryWatcher::start(
            &scope,
            "watched",
            10,
            Arc::new(move || {
                let _ = tx.send(());
            }),
        )
        .unwrap();
        fs::write(watched.join("nested/no-event"), b"nested").unwrap();
        fs::write(watched.join(OsStr::from_bytes(b"bad-\xff")), b"visible").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let await_batch =
            |accept: &dyn Fn(&host_services::system_files::SystemWatchBatch) -> bool| {
                loop {
                    if let Some(batch) = watch.try_recv() {
                        assert!(batch.events.iter().all(|event| !event.path.contains('/')));
                        if accept(&batch) {
                            break batch;
                        }
                    }
                    inbox
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .expect("system watcher wake");
                }
            };
        let batch =
            await_batch(&|batch| batch.events.iter().any(|event| event.path == "bad-\\xff"));
        assert!(batch.events.iter().all(|event| event.path == "bad-\\xff"));
        if move_dir {
            fs::rename(&watched, temp.0.join("moved")).unwrap();
        } else {
            fs::remove_dir_all(&watched).unwrap();
        }
        let terminal = await_batch(&|batch| batch.invalidated);
        assert!(terminal.events.is_empty());
        fs::create_dir(&watched).unwrap();
        assert!(watch.try_recv().is_none());
    }
}

#[test]
fn preview_keeps_seeded_bytes_across_rename_and_coalesces_scripted_watch_overflow() {
    use host_services::{
        files::{WatchEvent, WatchEventKind},
        system_files::{
            ConflictResolution, EntryRef, Job, JobResult, PreviewSystemFiles, RenameOutcome,
            SystemWatchBatch,
        },
    };
    use std::{
        path::Path,
        sync::{Arc, atomic::AtomicBool},
    };
    let root = Path::new("/fixture");
    let mut preview = PreviewSystemFiles::default();
    preview.seed_file_bytes(&root.join("row"), Arc::from(b"hello".as_slice()));
    preview.seed_file(&root.join("large"), 1 << 40);
    let scope = Scope::new(preview.open(root, FileMode::ReadWrite).unwrap());
    let entry = |name: &str| EntryRef::new(scope.clone(), name.into());
    assert_eq!(
        preview.read_file_text(&entry("row"), 4).unwrap_err().code,
        "TooLarge"
    );
    assert_eq!(
        preview
            .read_file_bytes(&entry("large"), (1 << 40) - 1, 12)
            .unwrap(),
        [0]
    );
    let JobResult::Rename(report) = preview
        .run_job(
            Job::Rename {
                directory: entry(""),
                items: rename_items(&[("row", "large"), ("large", "row")]),
            },
            &AtomicBool::new(false),
            |_| ConflictResolution::CANCEL,
            |_| {},
        )
        .unwrap()
    else {
        panic!("expected preview rename report")
    };
    assert!(
        report
            .items
            .iter()
            .all(|item| item.outcome == RenameOutcome::Completed)
    );
    assert_eq!(
        preview.read_file_bytes(&entry("large"), 2, 8).unwrap(),
        b"llo"
    );
    let watch = preview
        .watch_directory(&entry(""), 10, Arc::new(|| {}))
        .unwrap();
    let events = (0..5000)
        .map(|i| WatchEvent {
            path: format!("row-{i}"),
            kind: WatchEventKind::Create,
        })
        .collect();
    preview
        .trigger_directory_watch(
            root,
            SystemWatchBatch {
                events,
                ..SystemWatchBatch::default()
            },
        )
        .unwrap();
    preview
        .trigger_directory_watch(
            root,
            SystemWatchBatch {
                events: vec![WatchEvent {
                    path: "large".into(),
                    kind: WatchEventKind::Modify,
                }],
                ..SystemWatchBatch::default()
            },
        )
        .unwrap();
    let overflow = watch.try_recv().unwrap();
    assert!(overflow.rescan && overflow.events.is_empty() && !overflow.invalidated);
    preview
        .trigger_directory_watch(
            root,
            SystemWatchBatch {
                invalidated: true,
                ..SystemWatchBatch::default()
            },
        )
        .unwrap();
    assert!(watch.try_recv().unwrap().invalidated);
}
