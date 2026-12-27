//! Only while the broker is stopped. Keep the original (including torn
//! bytes) and every retired generation for inspection. Never auto-promote.
use super::*;
use crate::store::WorkerCoordinationStore;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{DirBuilderExt, symlink},
};

fn sync_parent(path: &Path) -> Result<()> {
    files::sync_and_close(File::open(path.parent().ok_or(HOLD)?)?)
}

fn committed(path: &Path) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    if let Some(file) = files::optional(File::open(path))? {
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 && line.ends_with(b"\n") {
            hash.update(&line);
            line.clear();
        }
    }
    Ok(hash.finalize().into())
}

pub(super) fn compare(db: &Database, path: &Path) -> Result<()> {
    let before = lines::version(path)?;
    let mut hash = Sha256::new();
    db.validate(|line, _| {
        hash.update(line.as_bytes());
        hash.update(b"\n");
        Ok(())
    })?;
    if <[u8; 32]>::from(hash.finalize()) != committed(path)? || lines::version(path)? != before {
        return Err(StoreError::Changed(
            "Coordination SQLite and v1 committed history disagree",
        ));
    }
    db.check()
}

fn clear(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    sync_parent(path)
}

fn stable(path: &Path, before: Version) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    private(&metadata)?;
    if Version::from(metadata) != before {
        return Err(HOLD);
    }
    Ok(())
}

fn build(path: &Path, activate: bool) -> Result<()> {
    if files::optional(path.with_file_name(SHADOW).symlink_metadata())?.is_some() {
        return Err(StoreError::Invalid(
            "Disable the existing shadow before importing",
        ));
    }
    if files::optional(path.symlink_metadata())?.is_none() {
        files::write_atomic_private_file(path, [])?;
    }
    let before = Version::from(path.symlink_metadata()?);
    stable(path, before)?;
    let id = Uuid::new_v4();
    let dir = path.with_file_name(format!("coordination-sqlite-{id}"));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    sync_parent(&dir)?;
    let backup = dir.join("source.jsonl");
    if activate {
        files::write_atomic_private_body(
            &backup,
            |out| {
                std::io::copy(&mut File::open(path)?, out)?;
                Ok(())
            },
            || stable(path, before),
        )?;
    }
    let db_path = dir.join("store.sqlite");
    Database::create(&db_path, id, if activate { &backup } else { path })?.close()?;
    files::sync_private_file(&db_path)?;
    let db = Database::open(&db_path, id)?;
    compare(&db, path)?;
    let version = db.version();
    db.close()?;
    let selection = Selection {
        id,
        dev: version.dev,
        ino: version.ino,
    };
    if selection.stamp(path)? != version {
        return Err(HOLD);
    }
    let marker = path.with_file_name(if activate { GUARD } else { SHADOW });
    let payload = serde_json::to_vec(&selection)?;
    files::write_atomic_private_body(
        &marker,
        |out| Ok(out.write_all(&payload)?),
        || stable(path, before),
    )?;
    if activate {
        fault("guard");
        let temp = dir.join("selector");
        symlink(selection.target(), &temp)?;
        stable(path, before)?;
        if Selection::read(path, GUARD)?.as_ref() != Some(&selection) {
            return Err(HOLD);
        }
        fs::rename(&temp, path)?;
        fault("selected");
        sync_parent(path)?;
        sync_parent(&temp)?;
        if selected(path)?.as_ref() != Some(&selection) {
            return Err(HOLD);
        }
    }
    Ok(())
}

fn downgrade(path: &Path, selection: Selection) -> Result<()> {
    let db = selection.open(path)?;
    let mut hash = Sha256::new();
    let mut length = 0u64;
    // Stage and verify the actual bytes on disk before switching the name.
    let export = selection
        .database(path)
        .with_file_name(format!("export-{}.jsonl", Uuid::new_v4()));
    files::write_atomic_private_body(
        &export,
        |out| {
            db.validate(|line, _| {
                for bytes in [line.as_bytes(), b"\n"] {
                    out.write_all(bytes)?;
                    hash.update(bytes);
                    length += bytes.len() as u64;
                }
                Ok(())
            })
        },
        || db.check(),
    )?;
    let expected: [u8; 32] = hash.finalize().into();
    let before = Version::from(export.symlink_metadata()?);
    if before.size != length
        || committed(&export)? != expected
        || selected(path)?.as_ref() != Some(&selection)
    {
        return Err(HOLD);
    }
    db.check()?;
    db.close()?;
    stable(&export, before)?;
    fault("export");
    fs::rename(&export, path)?;
    fault("restored");
    sync_parent(path)?;
    sync_parent(&export)?;
    clear(&path.with_file_name(GUARD))
}

// Recover only a cut where the selector is regular and agrees with every
// committed database byte. A missing selector, divergent history or stale
// pre-import backup is never an automatic downgrade.
fn recover(path: &Path) -> Result<()> {
    let selection = Selection::read(path, GUARD)?.ok_or(HOLD)?;
    let before = Version::from(path.symlink_metadata()?);
    stable(path, before)?;
    let db = selection.open(path)?;
    compare(&db, path)?;
    db.close()?;
    stable(path, before)?;
    sync_parent(path)?;
    clear(&path.with_file_name(GUARD))
}

pub(crate) fn transition(root: &Path, action: &str) -> Result<()> {
    directory(root)?;
    let path = WorkerCoordinationStore::new(root).path;
    let parent = path.parent().ok_or(HOLD)?;
    if files::optional(parent.symlink_metadata())?.is_some() {
        directory(parent)?;
    }
    for lock in [
        root.join("broker.lock.sqlite"),
        path.with_file_name("worker-coordination-v1.jsonl.lock.sqlite"),
    ] {
        if let Some(m) = files::optional(lock.symlink_metadata())? {
            private(&m)?;
        }
    }
    let _owner = files::try_acquire_file_lock(&root.join("broker.lock.sqlite"))?.ok_or(
        StoreError::Changed("Stop the broker before coordination maintenance"),
    )?;
    // The old broker releases its lock before the replacement can
    // acquire it. A vacant lock during a supervised handoff is not a
    // maintenance window. Never change store format under that request.
    if action != "verify" {
        for handoff in [
            "strigoi-maintenance/current.json",
            "strigoi-maintenance.json",
        ] {
            if files::optional(root.join(handoff).symlink_metadata())?.is_some() {
                return Err(StoreError::Changed(
                    "Resolve pending broker maintenance before changing the coordination store",
                ));
            }
        }
    }
    files::with_journal_exclusivity(&path, || {
        if action == "recover" {
            return recover(&path);
        }
        let selected = selected(&path)?;
        match (action, selected) {
            ("activate" | "shadow", None) => build(&path, action == "activate"),
            ("downgrade", Some(selection)) => downgrade(&path, selection),
            ("verify", Some(selection)) => {
                let db = selection.open(&path)?;
                db.validate(|_, _| Ok(()))?;
                db.close()
            }
            ("verify", None) => {
                if let Some(shadow) = Shadow::start(&path)? {
                    shadow.db.close()
                } else {
                    WorkerCoordinationStore::new(root)
                        .replay_copy()?
                        .discard_receipts();
                    Ok(())
                }
            }
            ("off", None) => {
                let shadow = path.with_file_name(SHADOW);
                private(&shadow.symlink_metadata()?)?;
                clear(&shadow)
            }
            _ => Err(StoreError::Invalid(
                "Coordination operation incompatible with selected store",
            )),
        }
    })
}

fn fault(_stage: &str) {
    #[cfg(test)]
    if std::env::var("CD_TEST_INTERRUPTED_SELECTOR").as_deref() == Ok(_stage) {
        std::process::exit(77);
    }
}
