use super::*;

fn drift(path: &Path) -> store::Result<()> {
    let file = File::open(path)?;
    if file.metadata()?.modified()? != std::time::UNIX_EPOCH {
        file.set_modified(std::time::UNIX_EPOCH)?;
    }
    Ok(())
}

#[test]
fn post_write_drift_rechecks_raw_prefix_and_each_line_in_a_batch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = shared(root);
    let path = publication::path(&shared);
    // Deliberately non-canonical. A re-serialization is not a byte proof.
    let raw = format!(" {} \r\n", envelope(1));
    files::open_private_append_file(&path)
        .unwrap()
        .write_all(raw.as_bytes())
        .unwrap();
    let writer = &shared.coordination;
    writer.startup(&shared).unwrap();
    let publication = shared.publication.get().unwrap();
    let log = path.clone();
    *publication.before_sync.lock() = Some(Box::new(move || drift(&log)));
    writer
        .locked(root, &shared, |j| {
            j.append(envelope(2))?;
            assert!(j.can_continue());
            j.append(envelope(3))?;
            assert!(j.can_continue());
            Ok(())
        })
        .unwrap();
    assert!(publication.pending.lock().is_none());
    assert_eq!(shared.generation(Cache::Replay), 2);
    let bytes = fs::read_to_string(&path).unwrap();
    assert!(bytes.starts_with(&raw));
    assert_eq!(bytes.lines().count(), 3);
    writer
        .locked(root, &shared, |j| {
            assert_eq!(j.current.lines, 3);
            Ok(())
        })
        .unwrap();
}

#[test]
fn post_write_drift_never_hides_edits_replacement_or_loss_of_privacy() {
    use std::os::unix::fs::FileExt;
    for case in [
        "prefix", "line", "replace", "extra", "truncate", "mode", "link", "symlink",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let shared = shared(root);
        let path = publication::path(&shared);
        let writer = &shared.coordination;
        writer
            .locked(root, &shared, |j| j.append(envelope(1)))
            .unwrap();
        let cut = fs::metadata(&path).unwrap().len();
        let publication = shared.publication.get().unwrap();
        let log = path.clone();
        *publication.before_sync.lock() = Some(Box::new(move || {
            let file = File::options().write(true).open(&log)?;
            match case {
                "prefix" => file.write_all_at(b" ", 0)?,
                "line" => file.write_all_at(b" ", cut)?,
                "replace" => files::write_atomic_private_file(&log, fs::read(&log)?)?,
                "extra" => file.write_all_at(b"\n", file.metadata()?.len())?,
                "truncate" => file.set_len(cut)?,
                "mode" => file.set_permissions(fs::Permissions::from_mode(0o644))?,
                "link" => fs::hard_link(&log, log.with_extension("alias"))?,
                "symlink" => {
                    let target = log.with_extension("moved");
                    fs::rename(&log, &target)?;
                    std::os::unix::fs::symlink(target, &log)?;
                }
                _ => unreachable!(),
            }
            drift(&log)
        }));
        let attempt = || writer.locked(root, &shared, |j| j.append(envelope(2)));
        let failure = attempt().unwrap_err();
        assert_eq!(code(failure), "JOURNAL_CHANGED", "{case}");
        let bytes = fs::read(&path).unwrap();
        *publication.before_sync.lock() = None;
        assert_eq!(code(attempt().unwrap_err()), "JOURNAL_CHANGED", "{case}");
        assert!(publication.pending.lock().is_some(), "{case}");
        assert_eq!(shared.generation(Cache::Replay), 1);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn slow_writer_and_stale_independent_selection_serialize_on_the_sidecar() {
    use std::{sync::mpsc, time::Duration};
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let first = shared(root);
    let second = shared(root);
    first
        .coordination
        .locked(root, &first, |j| j.append(envelope(1)))
        .unwrap();
    second.coordination.startup(&second).unwrap();
    let (begin, wait) = mpsc::channel();
    let (done, ready) = mpsc::channel();
    std::thread::scope(|scope| {
        first
            .coordination
            .locked(root, &first, |j| {
                scope.spawn(|| {
                    begin.send(()).unwrap();
                    second
                        .coordination
                        .locked(root, &second, |other| {
                            assert_eq!(other.current.lines, 2);
                            other.append(envelope(3))
                        })
                        .unwrap();
                    done.send(()).unwrap();
                });
                wait.recv().unwrap();
                assert!(matches!(
                    ready.recv_timeout(Duration::from_millis(100)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ));
                j.append(envelope(2))
            })
            .unwrap();
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    first
        .coordination
        .locked(root, &first, |j| {
            assert_eq!(j.current.lines, 3);
            Ok(())
        })
        .unwrap();
}

#[test]
fn confirmation_failure_keeps_first_append_uncertain_until_synced() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = shared(root);
    let path = publication::path(&shared);
    let writer = &shared.coordination;
    writer.startup(&shared).unwrap();
    let publication = shared.publication.get().unwrap();
    let log = path.clone();
    *publication.before_sync.lock() = Some(Box::new(move || {
        if fs::metadata(&log)?.modified()? == std::time::UNIX_EPOCH {
            return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
        }
        drift(&log)
    }));
    let attempt = || writer.locked(root, &shared, |j| j.append(envelope(1)));
    assert_eq!(code(attempt().unwrap_err()), "IO");
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert!(publication.reader(&shared).is_err());
    assert_eq!(shared.generation(Cache::Replay), 0);
    assert!(publication.pending.lock().is_some());
    *publication.before_sync.lock() = None;
    assert_eq!(code(attempt().unwrap_err()), "DUPLICATE_TRANSACTION_ID");
    assert_eq!(shared.generation(Cache::Replay), 1);
    assert!(publication.pending.lock().is_none());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn drift_before_append_or_during_confirmation_is_still_a_conflict() {
    for during_confirmation in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let shared = shared(root);
        let path = publication::path(&shared);
        let writer = &shared.coordination;
        let failure = writer
            .locked(root, &shared, |j| {
                j.append(envelope(1))?;
                if during_confirmation {
                    let log = path.clone();
                    *shared.publication.get().unwrap().before_sync.lock() =
                        Some(Box::new(move || {
                            let file = File::open(&log)?;
                            let epoch = std::time::UNIX_EPOCH;
                            file.set_modified(if file.metadata()?.modified()? == epoch {
                                epoch + std::time::Duration::from_secs(60)
                            } else {
                                epoch
                            })?;
                            Ok(())
                        }));
                } else {
                    drift(&path)?;
                }
                j.append(envelope(2))
            })
            .unwrap_err();
        assert_eq!(code(failure), "JOURNAL_CHANGED");
        assert_eq!(shared.generation(Cache::Replay), 1);
        assert_eq!(
            fs::read_to_string(path).unwrap().lines().count(),
            if during_confirmation { 2 } else { 1 }
        );
    }
}

#[test]
fn post_write_drift_batch_from_missing_or_mode_repaired_file() {
    for existing in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let shared = shared(root);
        let path = publication::path(&shared);
        if existing {
            files::write_atomic_private_file(&path, format!("{}\n", envelope(1))).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let writer = &shared.coordination;
        writer.startup(&shared).unwrap();
        let log = path.clone();
        *shared.publication.get().unwrap().before_sync.lock() = Some(Box::new(move || drift(&log)));
        writer
            .locked(root, &shared, |j| {
                j.append(envelope(2))?;
                j.append(envelope(3))
            })
            .unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(
            fs::read_to_string(path).unwrap().lines().count(),
            2 + usize::from(existing)
        );
    }
}

#[test]
fn drift_after_tail_repair_cannot_reuse_the_pre_repair_hash() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = shared(root);
    let path = publication::path(&shared);
    files::write_atomic_private_file(&path, format!("{}\ntorn", envelope(1))).unwrap();
    let writer = &shared.coordination;
    writer.startup(&shared).unwrap();
    let publication = shared.publication.get().unwrap();
    let log = path.clone();
    *publication.before_sync.lock() = Some(Box::new(move || drift(&log)));
    let error = writer
        .locked(root, &shared, |j| j.append(envelope(2)))
        .unwrap_err();
    assert!(error.to_string().contains("missing prefix proof"));
    assert_eq!(code(error), "JOURNAL_CHANGED");
    assert_eq!(shared.generation(Cache::Replay), 0);
    assert!(publication.pending.lock().is_some());
}
