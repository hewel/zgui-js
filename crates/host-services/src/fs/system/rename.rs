#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, openat, renameat_with, statat};
use serde::{Deserialize, Serialize};

use super::{
    ConflictAction, EntryRef,
    jobs::{Run, alternate_name, append_name, remove_tree},
    path::{decode_relative, encode_name, fd_path},
};
use crate::{ServiceError, fs::workspace::map_io_error};

/// A same-parent rename from and to a reversible encoded basename.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenameItem {
    pub source_name: String,
    pub destination_name: String,
}

/// Final state of one requested rename.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum RenameOutcome {
    Completed,
    Skipped,
    RolledBack,
    Failed { code: &'static str, message: String },
}

impl From<ServiceError> for RenameOutcome {
    fn from(error: ServiceError) -> Self {
        Self::Failed {
            code: error.code,
            message: error.message,
        }
    }
}

/// An entry in a rename report, with the chosen name after any auto-rename.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameItemResult {
    pub source_name: String,
    pub destination_name: String,
    pub outcome: RenameOutcome,
}

/// Per-item result in request order. Rename batches are not crash-atomic.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct RenameReport {
    pub items: Vec<RenameItemResult>,
}

pub(crate) struct Snapshot<T> {
    pub actual_name: OsString,
    pub token: T,
}

pub(crate) struct Planned<T> {
    pub source: OsString,
    pub destination: OsString,
    pub original: Option<Snapshot<T>>,
    pub displaced: Option<Snapshot<T>>,
    pub active: bool,
}

pub(crate) struct Plan<T> {
    pub entries: Vec<Planned<T>>,
    pub report: RenameReport,
    reserved: BTreeSet<OsString>,
}

/// Decode one basename; the same encoding is used in listings and watch batches.
pub(crate) fn basename(name: &str) -> Result<OsString, ServiceError> {
    if name.is_empty() || name.contains('/') {
        return Err(invalid_names());
    }
    Ok(decode_relative(name)?.into_os_string())
}

fn invalid_names() -> ServiceError {
    ServiceError::new(
        "InvalidPath",
        "rename requires unique decoded source and destination basenames",
    )
}

impl<T> Plan<T> {
    pub(crate) fn new(items: Vec<RenameItem>) -> Result<Self, ServiceError> {
        let mut sources = BTreeSet::new();
        let mut destinations = BTreeSet::new();
        let mut entries = Vec::with_capacity(items.len());
        let mut results = Vec::with_capacity(items.len());
        for RenameItem {
            source_name,
            destination_name,
        } in items
        {
            let source = basename(&source_name)?;
            let destination = basename(&destination_name)?;
            if !sources.insert(source.clone()) || !destinations.insert(destination.clone()) {
                return Err(invalid_names());
            }
            entries.push(Planned {
                original: None,
                displaced: None,
                active: source != destination,
                source,
                destination,
            });
            results.push(RenameItemResult {
                source_name,
                destination_name,
                outcome: RenameOutcome::Skipped,
            });
        }
        destinations.append(&mut sources);
        Ok(Self {
            entries,
            report: RenameReport { items: results },
            reserved: destinations,
        })
    }

    pub(crate) fn prepare(
        &mut self,
        relative: &str,
        run: &mut Run<'_>,
        mut probe: impl FnMut(&OsStr) -> Result<Option<Snapshot<T>>, ServiceError>,
    ) -> Result<(), (usize, ServiceError)> {
        let mut owners = BTreeMap::new();
        for (i, entry) in self.entries.iter_mut().enumerate() {
            let at = |error| (i, error);
            run.check().map_err(at)?;
            let original = probe(&entry.source)
                .map_err(at)?
                .ok_or_else(|| at(missing_source()))?;
            if owners.insert(original.actual_name.clone(), i).is_some() {
                return Err(at(invalid_names()));
            }
            self.reserved.insert(original.actual_name.clone());
            entry.original = Some(original);
        }
        let mut dependents = vec![Vec::new(); self.entries.len()];
        let mut skipped = VecDeque::new();
        let mut external = BTreeSet::new();
        for (i, entry) in self.entries.iter_mut().enumerate() {
            let at = |error| (i, error);
            if !entry.active {
                skipped.push_back(i);
                continue;
            }
            run.check().map_err(at)?;
            let Some(target) = probe(&entry.destination).map_err(at)? else {
                continue;
            };
            if let Some(&owner) = owners.get(&target.actual_name) {
                if owner != i {
                    dependents[owner].push(i);
                }
                continue;
            }
            let src = append_name(relative, &entry.source);
            let dst = append_name(relative, &entry.destination);
            match run.decide(&src, &dst).map_err(at)? {
                ConflictAction::Overwrite => {
                    if !external.insert(target.actual_name.clone()) {
                        return Err(at(invalid_names()));
                    }
                    entry.displaced = Some(target);
                }
                ConflictAction::Skip => {
                    entry.active = false;
                    skipped.push_back(i);
                }
                ConflictAction::AutoRename => {
                    for index in 1.. {
                        run.check().map_err(at)?;
                        let candidate = alternate_name(&entry.destination, index);
                        if !self.reserved.contains(&candidate)
                            && probe(&candidate).map_err(at)?.is_none()
                        {
                            self.reserved.insert(candidate.clone());
                            self.report.items[i].destination_name = encode_name(&candidate);
                            entry.destination = candidate;
                            break;
                        }
                    }
                }
                ConflictAction::Cancel => unreachable!("cancel is an error"),
            }
        }
        // A skipped source stays in place: dependent renames cannot consume it.
        while let Some(i) = skipped.pop_front() {
            for &j in &dependents[i] {
                if self.entries[j].active {
                    self.entries[j].active = false;
                    skipped.push_back(j);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn fail(&mut self, i: usize, error: ServiceError) {
        self.report.items[i].outcome = error.into();
    }
}

pub(super) fn missing_source() -> ServiceError {
    ServiceError::new("NotFound", "rename source does not exist")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
}

struct Token {
    _pin: File,
    id: Identity,
}

fn probe(parent: &File, name: &OsStr) -> Result<Option<Snapshot<Token>>, ServiceError> {
    let fd = match openat(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(map_io_error(error.into())),
    };
    let meta = fd.metadata().map_err(map_io_error)?;
    // Read the actual dentry name. Case-folded lookup can reach a differently
    // spelled source even when inode identity alone would also match a hardlink.
    let path = fs::read_link(fd_path(&fd)).map_err(map_io_error)?;
    let actual_name = path.file_name().ok_or_else(missing_source)?.to_owned();
    let id = Identity {
        dev: meta.dev(),
        ino: meta.ino(),
    };
    verify(parent, &actual_name, id)?;
    if actual_name != name {
        verify(parent, name, id)?;
    }
    Ok(Some(Snapshot {
        actual_name,
        token: Token { _pin: fd, id },
    }))
}

fn identity(parent: &File, name: &OsStr) -> Result<Identity, ServiceError> {
    let stat =
        statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|err| map_io_error(err.into()))?;
    Ok(Identity {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
    })
}

fn verify(parent: &File, name: &OsStr, expected: Identity) -> Result<(), ServiceError> {
    if identity(parent, name)? != expected {
        return Err(ServiceError::new(
            "Io",
            "rename entry changed since it was inspected",
        ));
    }
    Ok(())
}

struct Step {
    item: usize,
    from: OsString,
    to: OsString,
    inode: Identity,
}

fn move_entry(parent: &File, from: &OsStr, to: &OsStr) -> io::Result<()> {
    renameat_with(parent, from, parent, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

fn record_move(
    parent: &File,
    journal: &mut Vec<Step>,
    item: usize,
    from: &OsStr,
    to: OsString,
    inode: Identity,
) -> Result<(), ServiceError> {
    // Record the move before checking for a raced replacement, so even that
    // failure takes the rollback path and never invokes automatic deletion.
    journal.push(Step {
        item,
        from: from.to_owned(),
        to,
        inode,
    });
    let step = journal.last_mut().expect("the completed move is journaled");
    let actual = identity(parent, &step.to)?;
    if actual != inode {
        // The source was replaced between verification and rename. Restore the
        // moved object only if its current name still denotes the same inode.
        step.inode = actual;
        return Err(ServiceError::new(
            "Io",
            "rename source changed during the move",
        ));
    }
    Ok(())
}

fn stage<T>(
    parent: &File,
    run: &Run<'_>,
    plan: &Plan<T>,
    journal: &mut Vec<Step>,
    item: usize,
    from: &OsStr,
    inode: Identity,
) -> Result<usize, ServiceError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        run.check()?;
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = OsString::from(format!(".zgui-rename-tmp-{}-{n}", std::process::id()));
        if plan.reserved.contains(&temp) {
            continue;
        }
        verify(parent, from, inode)?;
        match move_entry(parent, from, &temp) {
            Ok(()) => {
                let index = journal.len();
                record_move(parent, journal, item, from, temp, inode)?;
                return Ok(index);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(map_io_error(error)),
        }
    }
}

fn execute(
    parent: &File,
    plan: &Plan<Token>,
    journal: &mut Vec<Step>,
    run: &Run<'_>,
) -> Result<Vec<(usize, usize)>, (usize, ServiceError)> {
    let mut staged = Vec::new();
    let mut backups = Vec::new();
    for (i, entry) in plan.entries.iter().enumerate().filter(|(_, e)| e.active) {
        let original = entry
            .original
            .as_ref()
            .expect("planned source was inspected");
        let index = stage(
            parent,
            run,
            plan,
            journal,
            i,
            &original.actual_name,
            original.token.id,
        )
        .map_err(|e| (i, e))?;
        staged.push((i, index));
    }
    for &(i, _) in &staged {
        if let Some(displaced) = &plan.entries[i].displaced {
            let index = stage(
                parent,
                run,
                plan,
                journal,
                i,
                &displaced.actual_name,
                displaced.token.id,
            )
            .map_err(|e| (i, e))?;
            backups.push((i, index));
        }
    }
    for (i, index) in staged {
        let at = |error| (i, error);
        run.check().map_err(at)?;
        let temp = journal[index].to.clone();
        let inode = journal[index].inode;
        let dest = &plan.entries[i].destination;
        verify(parent, &temp, inode).map_err(at)?;
        move_entry(parent, &temp, dest)
            .map_err(map_io_error)
            .map_err(at)?;
        record_move(parent, journal, i, &temp, dest.clone(), inode).map_err(at)?;
    }
    if let Some(step) = journal.last() {
        run.check().map_err(|e| (step.item, e))?;
    }
    Ok(backups)
}

pub(super) fn run(
    directory: EntryRef,
    items: Vec<RenameItem>,
    run: &mut Run<'_>,
) -> Result<RenameReport, ServiceError> {
    let parent = File::from(
        directory
            .scope
            .open_archive_destination_dir(&directory.relative_path)?,
    );
    let mut plan = Plan::new(items)?;
    if let Err((i, error)) =
        plan.prepare(&directory.relative_path, run, |name| probe(&parent, name))
    {
        plan.fail(i, error);
        return Ok(plan.report);
    }
    let mut journal = Vec::new();
    let backups = match execute(&parent, &plan, &mut journal, run) {
        Ok(backups) => backups,
        Err((i, error)) => {
            rollback(&parent, &mut plan.report, journal);
            if !matches!(plan.report.items[i].outcome, RenameOutcome::Failed { .. }) {
                plan.fail(i, error);
            }
            return Ok(plan.report);
        }
    };
    for (i, entry) in plan.entries.iter().enumerate() {
        if entry.active {
            plan.report.items[i].outcome = RenameOutcome::Completed;
        }
    }
    // Only the committed, explicitly displaced targets may be deleted. No Drop
    // guard ever owns user data. If cleanup fails, preserve the backup name.
    let parent_path = fd_path(&parent);
    for (i, index) in backups {
        let step = &journal[index];
        let path = parent_path.join(&step.to);
        let cleanup = verify(&parent, &step.to, step.inode).and_then(|()| {
            let meta = fs::symlink_metadata(&path).map_err(map_io_error)?;
            if meta.dev() != step.inode.dev || meta.ino() != step.inode.ino {
                return Err(ServiceError::new(
                    "Io",
                    "rename backup changed before cleanup",
                ));
            }
            remove_tree(&path, &meta, true, &AtomicBool::new(false), &mut || {})
        });
        if let Err(err) = cleanup {
            plan.report.items[i].outcome =
                recovery_error(&plan.report.items[i].outcome, &step.to, err);
        }
    }
    run.state.items_total = plan.entries.len();
    for entry in plan.entries {
        run.item_done(append_name(&directory.relative_path, &entry.destination));
    }
    Ok(plan.report)
}

fn rollback(parent: &File, report: &mut RenameReport, journal: Vec<Step>) {
    for step in journal.into_iter().rev() {
        let outcome = &mut report.items[step.item].outcome;
        let restored = verify(parent, &step.to, step.inode)
            .and_then(|()| move_entry(parent, &step.to, &step.from).map_err(map_io_error));
        match restored {
            Ok(()) if !matches!(outcome, RenameOutcome::Failed { .. }) => {
                *outcome = RenameOutcome::RolledBack
            }
            Ok(()) => {}
            Err(err) => *outcome = recovery_error(outcome, &step.to, err),
        }
    }
}

fn recovery_error(previous: &RenameOutcome, name: &OsStr, error: ServiceError) -> RenameOutcome {
    let name = encode_name(name);
    let detail = format!("could not recover or clean up {name}: {}", error.message);
    let message = match previous {
        RenameOutcome::Failed { message, .. } => format!("{message}; {detail}"),
        RenameOutcome::Completed => format!("rename committed; {detail}"),
        _ => detail,
    };
    RenameOutcome::Failed {
        code: error.code,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fs::ConflictResolution, worker::tests::TempDir};

    #[test]
    fn blocked_rollback_leaves_both_the_original_and_the_new_entry_intact() {
        let dir = TempDir::new();
        let path = dir.join("file");
        fs::write(&path, b"original").unwrap();
        let parent = File::open(path.parent().unwrap()).unwrap();
        let mut plan = Plan::new(vec![RenameItem {
            source_name: "file".into(),
            destination_name: "renamed".into(),
        }])
        .unwrap();
        let cancelled = AtomicBool::new(false);
        let mut conflict = |_| ConflictResolution::CANCEL;
        let mut progress = |_: &crate::fs::Progress| {};
        let mut run = Run::new(&cancelled, &mut conflict, &mut progress);
        plan.prepare("", &mut run, |name| probe(&parent, name))
            .unwrap();
        let mut journal = Vec::new();
        let original = plan.entries[0].original.as_ref().unwrap();
        let index = stage(
            &parent,
            &run,
            &plan,
            &mut journal,
            0,
            &original.actual_name,
            original.token.id,
        )
        .unwrap();
        let temp = journal[index].to.clone();
        fs::write(&path, b"third party").unwrap();
        rollback(&parent, &mut plan.report, journal);
        let RenameOutcome::Failed { code, message } = &plan.report.items[0].outcome else {
            panic!("blocked rollback needs recovery status");
        };
        assert_eq!(*code, "AlreadyExists");
        assert!(message.contains(&encode_name(&temp)));
        assert_eq!(fs::read(&path).unwrap(), b"third party");
        assert_eq!(fs::read(path.with_file_name(temp)).unwrap(), b"original");
    }
}
