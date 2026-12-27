use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{Scope, ScopedJoinHandle};

use serde_json::json;

use fmv_core::backup::create_backup;
use fmv_core::copy::{self, CopyOutcome};
use fmv_core::fsops::{self, RenameOutcome};

use crate::cli::{Options, Overwrite};

struct MoveItem {
    source: PathBuf,
    destination: PathBuf,
}

struct DirJob {
    source: PathBuf,
    destination: PathBuf,
    meta: Metadata,
    created: bool,
    top: usize,
}

struct FileJob {
    source: PathBuf,
    destination: PathBuf,
    symlink: bool,
    hardlink_to: Option<PathBuf>,
    top: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DestKind {
    File,
    Dir,
}

#[derive(Default)]
struct Stats {
    moved: usize,
    skipped: usize,
    declined: usize,
}

pub fn run(options: &Options) -> ExitCode {
    let (errors, stats) = execute(options);

    if options.json {
        for error in &errors {
            println!("{}", json!({ "event": "error", "message": error }));
        }
        println!(
            "{}",
            json!({
                "event": "summary",
                "moved": stats.moved,
                "skipped": stats.skipped,
                "declined": stats.declined,
                "failed": errors.len() + stats.declined,
                "dry_run": options.dry_run,
            })
        );
    } else {
        for error in &errors {
            eprintln!("fmv: {error}");
        }
    }

    if errors.is_empty() && stats.declined == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn execute(options: &Options) -> (Vec<String>, Stats) {
    if options.dry_run {
        return execute_dry_run(options);
    }

    let (items, mut errors) = resolve_items(options);
    let mut stats = Stats::default();
    if items.is_empty() {
        return (errors, stats);
    }

    let mut attempts: Vec<(usize, io::Result<RenameOutcome>)> = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match fsops::try_rename_noreplace(&item.source, &item.destination) {
            Ok(true) => attempts.push((index, Ok(RenameOutcome::Renamed))),
            Ok(false) => {
                if is_same_file(item) {
                    if options.overwrite == Overwrite::NoClobber {
                        report_skipped(options, item, &mut stats, false, "exists");
                    } else {
                        errors.push(format!(
                            "'{}' and '{}' are the same file",
                            item.source.display(),
                            item.destination.display()
                        ));
                    }
                    continue;
                }

                match validate_item(item, options, true) {
                    Ok(true) => {}
                    Ok(false) => {
                        report_skipped(options, item, &mut stats, false, "exists");
                        continue;
                    }
                    Err(error) => {
                        errors.push(error);
                        continue;
                    }
                }

                if options.update && update_says_skip(item) {
                    report_skipped(options, item, &mut stats, false, "not newer");
                    continue;
                }
                if options.overwrite == Overwrite::Interactive
                    && !confirm_overwrite(&item.destination)
                {
                    stats.declined += 1;
                    report_skipped(options, item, &mut stats, false, "declined");
                    continue;
                }

                if let Some(backup) = &options.backup
                    && let Err(error) = create_backup(&item.destination, backup)
                {
                    errors.push(format!(
                        "cannot back up '{}': {}",
                        item.destination.display(),
                        error
                    ));
                    continue;
                }

                attempts.push((
                    index,
                    fsops::rename_entry(&item.source, &item.destination, false),
                ));
            }
            Err(error) => attempts.push((index, Err(error))),
        }
    }

    let mut cross_items = Vec::new();
    for (index, attempt) in attempts {
        let item = &items[index];
        match attempt {
            Ok(RenameOutcome::Renamed) => {
                report_moved(options, item, &mut stats, "rename", false);
            }
            Ok(RenameOutcome::Skipped) => {
                report_skipped(options, item, &mut stats, false, "exists");
            }
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                cross_items.push(index);
            }
            Err(error) => errors.push(describe_rename_error(item, &error)),
        }
    }

    if !cross_items.is_empty() {
        errors.extend(move_across_filesystems(
            &items,
            &cross_items,
            options,
            &mut stats,
        ));
    }

    (errors, stats)
}

fn execute_dry_run(options: &Options) -> (Vec<String>, Stats) {
    let (items, mut errors) = resolve_items(options);
    let mut stats = Stats::default();

    for item in &items {
        let source_meta = match fs::symlink_metadata(&item.source) {
            Ok(meta) => meta,
            Err(error) => {
                errors.push(format!(
                    "cannot stat '{}': {}",
                    item.source.display(),
                    error
                ));
                continue;
            }
        };

        match validate_item(item, options, true) {
            Ok(true) => {
                if options.update && update_says_skip(item) {
                    report_skipped(options, item, &mut stats, true, "not newer");
                    continue;
                }
                let mode = match destination_device(&item.destination) {
                    Some(device) if device == source_meta.dev() => "rename",
                    _ => "copy",
                };
                report_moved(options, item, &mut stats, mode, true);
            }
            Ok(false) => report_skipped(options, item, &mut stats, true, "exists"),
            Err(error) => errors.push(error),
        }
    }

    (errors, stats)
}

fn destination_device(destination: &Path) -> Option<u64> {
    if let Ok(meta) = fs::symlink_metadata(destination) {
        return Some(meta.dev());
    }
    let parent = destination.parent()?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    fs::metadata(parent).ok().map(|meta| meta.dev())
}

fn report_moved(options: &Options, item: &MoveItem, stats: &mut Stats, mode: &str, dry_run: bool) {
    stats.moved += 1;
    let event = if dry_run { "would_move" } else { "moved" };

    if options.json {
        println!(
            "{}",
            json!({
                "event": event,
                "source": item.source.to_string_lossy(),
                "destination": item.destination.to_string_lossy(),
                "mode": mode,
            })
        );
    } else if dry_run {
        println!(
            "would move '{}' -> '{}'",
            item.source.display(),
            item.destination.display()
        );
    } else if options.verbose {
        println!(
            "renamed '{}' -> '{}'",
            item.source.display(),
            item.destination.display()
        );
    }
}

fn report_skipped(
    options: &Options,
    item: &MoveItem,
    stats: &mut Stats,
    dry_run: bool,
    reason: &str,
) {
    stats.skipped += 1;
    let event = if dry_run { "would_skip" } else { "skipped" };

    if options.json {
        println!(
            "{}",
            json!({
                "event": event,
                "source": item.source.to_string_lossy(),
                "destination": item.destination.to_string_lossy(),
                "reason": reason,
            })
        );
    } else if dry_run {
        println!(
            "would skip '{}' -> '{}' ({reason})",
            item.source.display(),
            item.destination.display()
        );
    }
}

fn is_same_file(item: &MoveItem) -> bool {
    let Ok(destination_meta) = fs::symlink_metadata(&item.destination) else {
        return false;
    };
    let Ok(source_meta) = fs::symlink_metadata(&item.source) else {
        return false;
    };
    source_meta.dev() == destination_meta.dev() && source_meta.ino() == destination_meta.ino()
}

fn destination_exists(item: &MoveItem) -> bool {
    fs::symlink_metadata(&item.destination).is_ok()
}

fn update_says_skip(item: &MoveItem) -> bool {
    let Ok(source_meta) = fs::symlink_metadata(&item.source) else {
        return false;
    };
    if source_meta.is_dir() {
        return false;
    }
    let Ok(destination_meta) = fs::symlink_metadata(&item.destination) else {
        return false;
    };
    if destination_meta.is_dir() {
        return false;
    }

    let source_time = (source_meta.mtime(), source_meta.mtime_nsec());
    let destination_time = (destination_meta.mtime(), destination_meta.mtime_nsec());
    source_time <= destination_time
}

fn confirm_overwrite(destination: &Path) -> bool {
    eprint!("fmv: overwrite '{}'? ", destination.display());
    let _ = io::stderr().flush();

    let mut answer = String::new();
    match io::stdin().read_line(&mut answer) {
        Ok(0) | Err(_) => false,
        Ok(_) => answer.trim_start().starts_with(['y', 'Y']),
    }
}

fn resolve_items(options: &Options) -> (Vec<MoveItem>, Vec<String>) {
    let mut errors = Vec::new();
    let mut items = Vec::new();

    let (root, exact) = if let Some(target) = &options.target_dir {
        match fs::metadata(target) {
            Ok(meta) if meta.is_dir() => (Some(target.clone()), None),
            Ok(_) => {
                return (
                    items,
                    vec![format!("target '{}' is not a directory", target.display())],
                );
            }
            Err(error) => {
                return (
                    items,
                    vec![format!(
                        "cannot access target '{}': {}",
                        target.display(),
                        error
                    )],
                );
            }
        }
    } else {
        let Some(destination) = &options.dest else {
            return (items, vec!["missing destination file operand".to_string()]);
        };
        let destination_is_dir = !options.no_target_dir
            && fs::metadata(destination)
                .map(|meta| meta.is_dir())
                .unwrap_or(false);
        if destination_is_dir {
            (Some(destination.clone()), None)
        } else {
            (None, Some(destination.clone()))
        }
    };

    if let Some(exact) = &exact
        && options.sources.len() > 1
    {
        return (
            items,
            vec![format!("target '{}' is not a directory", exact.display())],
        );
    }

    for source in &options.sources {
        let destination = if let Some(root) = &root {
            let Some(name) = source.file_name() else {
                errors.push(format!(
                    "cannot move '{}': it has no file name",
                    source.display()
                ));
                continue;
            };
            root.join(name)
        } else {
            exact.as_ref().unwrap().clone()
        };

        let item = MoveItem {
            source: source.clone(),
            destination,
        };

        if item.source == item.destination {
            errors.push(format!(
                "'{}' and '{}' are the same file",
                item.source.display(),
                item.destination.display()
            ));
            continue;
        }

        items.push(item);
    }

    (items, errors)
}

fn validate_item(item: &MoveItem, options: &Options, dry_run: bool) -> Result<bool, String> {
    let source_meta = fs::symlink_metadata(&item.source)
        .map_err(|error| format!("cannot stat '{}': {}", item.source.display(), error))?;

    if let Ok(destination_meta) = fs::symlink_metadata(&item.destination) {
        if source_meta.dev() == destination_meta.dev()
            && source_meta.ino() == destination_meta.ino()
        {
            return Err(format!(
                "'{}' and '{}' are the same file",
                item.source.display(),
                item.destination.display()
            ));
        }
        if options.overwrite == Overwrite::NoClobber {
            return Ok(false);
        }
        if destination_meta.is_dir() && !source_meta.is_dir() {
            return Err(format!(
                "cannot overwrite directory '{}' with non-directory '{}'",
                item.destination.display(),
                item.source.display()
            ));
        }
        if !destination_meta.is_dir() && source_meta.is_dir() {
            return Err(format!(
                "cannot overwrite non-directory '{}' with directory '{}'",
                item.destination.display(),
                item.source.display()
            ));
        }
        if destination_meta.is_dir() && source_meta.is_dir() {
            let mut entries = fs::read_dir(&item.destination).map_err(|error| {
                format!(
                    "cannot read directory '{}': {}",
                    item.destination.display(),
                    error
                )
            })?;
            if entries.next().is_some() {
                return Err(format!(
                    "cannot move '{}' to '{}': Directory not empty",
                    item.source.display(),
                    item.destination.display()
                ));
            }
            drop(entries);
            if !dry_run {
                fs::remove_dir(&item.destination).map_err(|error| {
                    format!(
                        "cannot remove target '{}': {}",
                        item.destination.display(),
                        error
                    )
                })?;
            }
        }
    } else if let Some(parent) = item.destination.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        return Err(format!(
            "cannot move '{}' to '{}': destination directory does not exist",
            item.source.display(),
            item.destination.display()
        ));
    }

    if source_meta.is_dir() && destination_inside_source(&source_meta, &item.destination) {
        return Err(format!(
            "cannot move '{}' to a subdirectory of itself, '{}'",
            item.source.display(),
            item.destination.display()
        ));
    }

    Ok(true)
}

fn canonical_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    };
    loop {
        if let Ok(canonical) = fs::canonicalize(&current) {
            return Some(canonical);
        }
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent.to_path_buf(),
            Some(_) if current != Path::new(".") => current = PathBuf::from("."),
            _ => return None,
        }
    }
}

fn destination_inside_source(source_meta: &Metadata, destination: &Path) -> bool {
    let Some(parent) = destination.parent() else {
        return false;
    };
    let Some(mut current) = canonical_existing_ancestor(parent) else {
        return false;
    };

    loop {
        if let Ok(meta) = fs::metadata(&current) {
            if meta.dev() == source_meta.dev() && meta.ino() == source_meta.ino() {
                return true;
            }
        } else {
            return false;
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => return false,
        }
    }
}

fn describe_rename_error(item: &MoveItem, error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(libc::EISDIR) => format!(
            "cannot overwrite directory '{}' with non-directory '{}'",
            item.destination.display(),
            item.source.display()
        ),
        Some(libc::ENOTDIR) => format!(
            "cannot overwrite non-directory '{}' with directory '{}'",
            item.destination.display(),
            item.source.display()
        ),
        Some(libc::ENOTEMPTY) | Some(libc::EEXIST) => format!(
            "cannot move '{}' to '{}': Directory not empty",
            item.source.display(),
            item.destination.display()
        ),
        Some(libc::EINVAL)
            if fs::symlink_metadata(&item.source)
                .map(|meta| meta.is_dir())
                .unwrap_or(false) =>
        {
            format!(
                "cannot move '{}' to a subdirectory of itself, '{}'",
                item.source.display(),
                item.destination.display()
            )
        }
        _ => format!(
            "cannot move '{}' to '{}': {}",
            item.source.display(),
            item.destination.display(),
            error
        ),
    }
}

fn move_across_filesystems(
    items: &[MoveItem],
    cross_items: &[usize],
    options: &Options,
    stats: &mut Stats,
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut failed = vec![false; cross_items.len()];
    let mut ready = vec![false; cross_items.len()];

    for (top, &index) in cross_items.iter().enumerate() {
        let item = &items[index];
        match validate_item(item, options, true) {
            Ok(true) => {
                if options.update && update_says_skip(item) {
                    report_skipped(options, item, stats, false, "not newer");
                    continue;
                }
                if options.overwrite == Overwrite::Interactive
                    && destination_exists(item)
                    && !confirm_overwrite(&item.destination)
                {
                    stats.declined += 1;
                    report_skipped(options, item, stats, false, "declined");
                    continue;
                }
                if let Some(backup) = &options.backup
                    && destination_exists(item)
                    && let Err(error) = create_backup(&item.destination, backup)
                {
                    failed[top] = true;
                    errors.push(format!(
                        "cannot back up '{}': {}",
                        item.destination.display(),
                        error
                    ));
                    continue;
                }

                match validate_item(item, options, false) {
                    Ok(true) => ready[top] = true,
                    Ok(false) => report_skipped(options, item, stats, false, "exists"),
                    Err(error) => {
                        failed[top] = true;
                        errors.push(error);
                    }
                }
            }
            Ok(false) => report_skipped(options, item, stats, false, "exists"),
            Err(error) => {
                failed[top] = true;
                errors.push(error);
            }
        }
    }

    let mut walker = Walker::new(options, cross_items.len());
    let copy = |job: &FileJob, chunk_threads: usize| {
        copy_file_job(job, options, chunk_threads).map(|_| ())
    };
    let (top_errors, copy_errors) = run_pipeline(options.threads, &copy, |pipeline| {
        let mut top_errors = Vec::new();
        for (top, &index) in cross_items.iter().enumerate() {
            if !ready[top] || walker.stopped {
                continue;
            }
            let item = &items[index];
            if let Err(error) = walker.entry(pipeline, &item.source, &item.destination, top) {
                failed[top] = true;
                top_errors.push(error);
            }
        }
        let chunk_threads = if walker.jobs == 1 { options.threads } else { 1 };
        (top_errors, chunk_threads)
    });
    errors.extend(top_errors);

    for (top, walk_failed) in walker.failed.iter().enumerate() {
        if *walk_failed {
            failed[top] = true;
        }
    }

    for (_, (top, error)) in copy_errors {
        failed[top] = true;
        errors.push(error);
    }

    for job in &walker.deferred {
        if let Err((top, error)) = hardlink_file_job(job) {
            failed[top] = true;
            errors.push(error);
        }
    }

    for job in walker.dirs.iter().rev() {
        if job.created
            && let Err(error) =
                fsops::apply_dir_meta(&job.source, &job.destination, &job.meta, options.preserve)
        {
            failed[job.top] = true;
            errors.push(format!(
                "cannot set attributes on '{}': {}",
                job.destination.display(),
                error
            ));
        }
    }

    for job in walker.dirs.iter().rev() {
        match fs::remove_dir(&job.source) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOTEMPTY) | Some(libc::EEXIST) | Some(libc::ENOENT)
                ) => {}
            Err(error) => {
                failed[job.top] = true;
                errors.push(format!(
                    "cannot remove '{}': {}",
                    job.source.display(),
                    error
                ));
            }
        }
    }

    errors.extend(walker.errors);

    for (top, &index) in cross_items.iter().enumerate() {
        if ready[top] && !failed[top] {
            report_moved(options, &items[index], stats, "copy", false);
        }
    }

    errors
}

fn copy_file_job(
    job: &FileJob,
    options: &Options,
    chunk_threads: usize,
) -> Result<usize, (usize, String)> {
    let outcome = if job.symlink {
        copy::copy_symlink(
            &job.source,
            &job.destination,
            options.overwrite == Overwrite::NoClobber,
            options.preserve,
        )
    } else {
        copy::copy_file(
            &job.source,
            &job.destination,
            options.overwrite == Overwrite::NoClobber,
            chunk_threads,
            options.preserve,
        )
    };

    match outcome {
        Ok(CopyOutcome::Copied) => match fs::remove_file(&job.source) {
            Ok(()) => Ok(job.top),
            Err(error) => Err((
                job.top,
                format!("cannot remove '{}': {}", job.source.display(), error),
            )),
        },
        Ok(CopyOutcome::Skipped) => Ok(job.top),
        Err(error) => Err((
            job.top,
            format!(
                "cannot copy '{}' to '{}': {}",
                job.source.display(),
                job.destination.display(),
                error
            ),
        )),
    }
}

fn hardlink_file_job(job: &FileJob) -> Result<usize, (usize, String)> {
    let Some(first) = &job.hardlink_to else {
        return Err((job.top, "missing hard-link target".to_string()));
    };

    match fs::hard_link(first, &job.destination) {
        Ok(()) => match fs::remove_file(&job.source) {
            Ok(()) => Ok(job.top),
            Err(error) => Err((
                job.top,
                format!("cannot remove '{}': {}", job.source.display(), error),
            )),
        },
        Err(error) => Err((
            job.top,
            format!(
                "cannot link '{}' to '{}': {}",
                first.display(),
                job.destination.display(),
                error
            ),
        )),
    }
}

struct TopDestination {
    kind: DestKind,
    group: Option<usize>,
}

struct FileIdentity {
    key: (u64, u64),
    nlink: u64,
}

impl FileIdentity {
    fn of(meta: &Metadata) -> Self {
        Self {
            key: (meta.dev(), meta.ino()),
            nlink: meta.nlink(),
        }
    }
}

enum Child {
    Dir {
        source: PathBuf,
        destination: PathBuf,
        meta: Metadata,
    },
    File {
        source: PathBuf,
        destination: PathBuf,
        identity: FileIdentity,
    },
    Symlink {
        source: PathBuf,
        destination: PathBuf,
    },
    Failed(String),
}

struct Walker<'a> {
    options: &'a Options,
    tops: HashMap<PathBuf, TopDestination>,
    hardlinks: HashMap<(u64, u64), PathBuf>,
    dirs: Vec<DirJob>,
    deferred: Vec<FileJob>,
    errors: Vec<String>,
    failed: Vec<bool>,
    jobs: usize,
    stopped: bool,
}

type CopyPipeline<'scope, 'env> = Pipeline<'scope, 'env, FileJob, (usize, String)>;

impl<'a> Walker<'a> {
    fn new(options: &'a Options, tops: usize) -> Self {
        Self {
            options,
            tops: HashMap::new(),
            hardlinks: HashMap::new(),
            dirs: Vec::new(),
            deferred: Vec::new(),
            errors: Vec::new(),
            failed: vec![false; tops],
            jobs: 0,
            stopped: false,
        }
    }

    fn entry(
        &mut self,
        pipeline: &mut CopyPipeline<'_, '_>,
        source: &Path,
        destination: &Path,
        top: usize,
    ) -> Result<(), String> {
        let meta = fs::symlink_metadata(source)
            .map_err(|error| format!("cannot stat '{}': {}", source.display(), error))?;

        if meta.is_symlink() || meta.is_file() {
            match self.tops.get(destination).map(|existing| existing.kind) {
                Some(DestKind::Dir) => {
                    return Err(format!(
                        "cannot overwrite directory '{}' with non-directory '{}'",
                        destination.display(),
                        source.display()
                    ));
                }
                Some(DestKind::File) => {
                    if !pipeline.drain() {
                        self.stopped = true;
                        return Ok(());
                    }
                }
                None => {
                    self.tops.insert(
                        destination.to_path_buf(),
                        TopDestination {
                            kind: DestKind::File,
                            group: None,
                        },
                    );
                }
            }
            let identity = meta.is_file().then(|| FileIdentity::of(&meta));
            self.queue_file(pipeline, source, destination, top, identity, true);
            return Ok(());
        }
        if !meta.is_dir() {
            return Err(format!(
                "cannot move '{}': unsupported file type",
                source.display()
            ));
        }

        match self.tops.get(destination).map(|existing| existing.kind) {
            Some(DestKind::Dir) => {
                return Err(format!(
                    "cannot move '{}' to '{}': Directory not empty",
                    source.display(),
                    destination.display()
                ));
            }
            Some(DestKind::File) => {
                return Err(format!(
                    "cannot overwrite non-directory '{}' with directory '{}'",
                    destination.display(),
                    source.display()
                ));
            }
            None => {}
        }
        self.tops.insert(
            destination.to_path_buf(),
            TopDestination {
                kind: DestKind::Dir,
                group: None,
            },
        );
        if let Err(error) = self.create_directory(source, destination, meta, top) {
            self.tops.remove(destination);
            return Err(error);
        }
        self.walk_directory(pipeline, source, destination, top)
    }

    fn fail(&mut self, top: usize, error: String) {
        self.failed[top] = true;
        self.errors.push(error);
    }

    fn queue_file(
        &mut self,
        pipeline: &mut CopyPipeline<'_, '_>,
        source: &Path,
        destination: &Path,
        top: usize,
        identity: Option<FileIdentity>,
        top_level: bool,
    ) {
        let symlink = identity.is_none();
        let hardlink_to = identity.and_then(|identity| {
            if let Some(first) = self.hardlinks.get(&identity.key) {
                return Some(first.clone());
            }
            if identity.nlink > 1 {
                self.hardlinks
                    .insert(identity.key, destination.to_path_buf());
            }
            None
        });

        let deferred = hardlink_to.is_some()
            && self.options.preserve.links
            && self.options.overwrite == Overwrite::Force
            && !self.options.update;
        let job = FileJob {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            symlink,
            hardlink_to,
            top,
        };
        let sequence = self.jobs;
        self.jobs += 1;

        if deferred {
            self.deferred.push(job);
            return;
        }

        let group = if top_level {
            match self.tops.get_mut(destination) {
                Some(existing) => *existing.group.get_or_insert(sequence),
                None => sequence,
            }
        } else {
            sequence
        };
        if !pipeline.submit((group, sequence), job) {
            self.stopped = true;
        }
    }

    fn create_directory(
        &mut self,
        source: &Path,
        destination: &Path,
        meta: Metadata,
        top: usize,
    ) -> Result<(), String> {
        let created = fsops::create_dir(
            destination,
            self.options.preserve.mode.then_some(meta.mode()),
        )
        .map_err(|error| {
            format!(
                "cannot create directory '{}': {}",
                destination.display(),
                error
            )
        })?;

        self.dirs.push(DirJob {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            meta,
            created,
            top,
        });
        Ok(())
    }

    fn walk_directory(
        &mut self,
        pipeline: &mut CopyPipeline<'_, '_>,
        source: &Path,
        destination: &Path,
        top: usize,
    ) -> Result<(), String> {
        let children = read_children(source, destination)?;

        for child in children {
            if self.stopped {
                break;
            }
            match child {
                Child::Dir {
                    source,
                    destination,
                    meta,
                } => {
                    let result = self
                        .create_directory(&source, &destination, meta, top)
                        .and_then(|()| self.walk_directory(pipeline, &source, &destination, top));
                    if let Err(error) = result {
                        self.fail(top, error);
                    }
                }
                Child::File {
                    source,
                    destination,
                    identity,
                } => self.queue_file(pipeline, &source, &destination, top, Some(identity), false),
                Child::Symlink {
                    source,
                    destination,
                } => self.queue_file(pipeline, &source, &destination, top, None, false),
                Child::Failed(error) => self.fail(top, error),
            }
        }

        Ok(())
    }
}

fn read_children(source: &Path, destination: &Path) -> Result<Vec<Child>, String> {
    let entries = fs::read_dir(source)
        .map_err(|error| format!("cannot read directory '{}': {}", source.display(), error))?;

    let mut children = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                children.push(Child::Failed(format!(
                    "cannot read directory '{}': {}",
                    source.display(),
                    error
                )));
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                children.push(Child::Failed(format!(
                    "cannot stat '{}': {}",
                    entry.path().display(),
                    error
                )));
                continue;
            }
        };
        let child_source = entry.path();
        let child_destination = destination.join(entry.file_name());

        let child = if file_type.is_dir() || file_type.is_file() {
            match entry.metadata() {
                Ok(meta) if file_type.is_dir() => Child::Dir {
                    source: child_source,
                    destination: child_destination,
                    meta,
                },
                Ok(meta) => Child::File {
                    source: child_source,
                    destination: child_destination,
                    identity: FileIdentity::of(&meta),
                },
                Err(error) => Child::Failed(format!(
                    "cannot stat '{}': {}",
                    child_source.display(),
                    error
                )),
            }
        } else if file_type.is_symlink() {
            Child::Symlink {
                source: child_source,
                destination: child_destination,
            }
        } else {
            Child::Failed(format!(
                "cannot move '{}': unsupported file type",
                child_source.display()
            ))
        };
        children.push(child);
    }

    Ok(children)
}

const BATCH_SIZE: usize = 32;

type JobOrder = (usize, usize);

struct Batch<T> {
    chunk_threads: usize,
    jobs: Vec<(JobOrder, T)>,
}

#[derive(Default)]
struct ProgressState {
    outstanding: usize,
    aborted: bool,
}

#[derive(Default)]
struct Progress {
    state: Mutex<ProgressState>,
    idle: Condvar,
}

impl Progress {
    fn state(&self) -> MutexGuard<'_, ProgressState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin(&self, count: usize) {
        self.state().outstanding += count;
    }

    fn complete(&self, count: usize) {
        let mut state = self.state();
        state.outstanding = state.outstanding.saturating_sub(count);
        if state.outstanding == 0 {
            self.idle.notify_all();
        }
    }

    fn abort(&self) {
        self.state().aborted = true;
        self.idle.notify_all();
    }

    fn aborted(&self) -> bool {
        self.state().aborted
    }

    fn wait_idle(&self) -> bool {
        let mut state = self.state();
        while state.outstanding > 0 && !state.aborted {
            state = self
                .idle
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        !state.aborted
    }
}

struct JobQueue<T> {
    receiver: Mutex<Option<Receiver<Batch<T>>>>,
    progress: Progress,
}

impl<T> JobQueue<T> {
    fn next(&self) -> Option<Batch<T>> {
        let receiver = self.receiver.lock().unwrap_or_else(PoisonError::into_inner);
        receiver.as_ref()?.recv().ok()
    }

    fn close(&self) {
        self.progress.abort();
        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(receiver);
    }
}

struct CloseOnPanic<'a, T>(&'a JobQueue<T>);

impl<T> Drop for CloseOnPanic<'_, T> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.close();
        }
    }
}

type JobHandler<'env, T, E> = &'env (dyn Fn(&T, usize) -> Result<(), E> + Sync);

struct Pipeline<'scope, 'env, T, E> {
    scope: &'scope Scope<'scope, 'env>,
    queue: &'env JobQueue<T>,
    handler: JobHandler<'env, T, E>,
    sender: SyncSender<Batch<T>>,
    pending: Vec<(JobOrder, T)>,
    workers: Vec<ScopedJoinHandle<'scope, Vec<(JobOrder, E)>>>,
    threads: usize,
}

impl<'scope, 'env, T: Send + 'env, E: Send + 'env> Pipeline<'scope, 'env, T, E> {
    fn submit(&mut self, order: JobOrder, job: T) -> bool {
        self.pending.push((order, job));
        if self.pending.len() >= BATCH_SIZE {
            self.flush(1)
        } else {
            !self.queue.progress.aborted()
        }
    }

    fn drain(&mut self) -> bool {
        self.flush(1) && self.queue.progress.wait_idle()
    }

    fn flush(&mut self, chunk_threads: usize) -> bool {
        if self.queue.progress.aborted() {
            self.pending.clear();
            return false;
        }
        if self.pending.is_empty() {
            return true;
        }
        let jobs = std::mem::replace(&mut self.pending, Vec::with_capacity(BATCH_SIZE));
        let count = jobs.len();
        if self.workers.len() < self.threads {
            let queue = self.queue;
            let handler = self.handler;
            self.workers
                .push(self.scope.spawn(move || run_worker(queue, handler)));
        }
        self.queue.progress.begin(count);
        if self
            .sender
            .send(Batch {
                chunk_threads,
                jobs,
            })
            .is_err()
        {
            self.queue.progress.abort();
            return false;
        }
        true
    }

    fn finish(mut self, chunk_threads: usize) -> Vec<(JobOrder, E)> {
        self.flush(chunk_threads);
        let Self {
            sender, workers, ..
        } = self;
        drop(sender);

        let mut errors = Vec::new();
        let mut panic = None;
        for worker in workers {
            match worker.join() {
                Ok(found) => errors.extend(found),
                Err(payload) => {
                    panic.get_or_insert(payload);
                }
            }
        }
        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
        errors.sort_by_key(|(order, _)| *order);
        errors
    }
}

fn run_worker<T, E>(queue: &JobQueue<T>, handler: JobHandler<'_, T, E>) -> Vec<(JobOrder, E)> {
    let _close = CloseOnPanic(queue);
    let mut errors = Vec::new();
    while let Some(batch) = queue.next() {
        for (order, job) in &batch.jobs {
            if let Err(error) = handler(job, batch.chunk_threads) {
                errors.push((*order, error));
            }
        }
        queue.progress.complete(batch.jobs.len());
    }
    errors
}

fn run_pipeline<T, E, O, W>(
    threads: usize,
    handler: &(dyn Fn(&T, usize) -> Result<(), E> + Sync),
    walk: W,
) -> (O, Vec<(JobOrder, E)>)
where
    T: Send,
    E: Send,
    W: FnOnce(&mut Pipeline<'_, '_, T, E>) -> (O, usize),
{
    let threads = threads.max(1);
    let (sender, receiver) = mpsc::sync_channel(2 * threads);
    let queue = JobQueue {
        receiver: Mutex::new(Some(receiver)),
        progress: Progress::default(),
    };

    std::thread::scope(|scope| {
        let mut pipeline = Pipeline {
            scope,
            queue: &queue,
            handler,
            sender,
            pending: Vec::with_capacity(BATCH_SIZE),
            workers: Vec::new(),
            threads,
        };
        let (output, chunk_threads) = walk(&mut pipeline);
        (output, pipeline.finish(chunk_threads))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(sources: Vec<PathBuf>, dest: Option<PathBuf>) -> Options {
        Options {
            overwrite: Overwrite::Force,
            update: false,
            backup: None,
            preserve: crate::cli::Preserve::all(),
            verbose: false,
            json: false,
            dry_run: false,
            no_target_dir: false,
            target_dir: None,
            threads: 4,
            sources,
            dest,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("fmv_ops_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn rejects_multiple_sources_with_file_target() {
        let dir = temp_dir("multi_file_target");
        let first = dir.join("a");
        let second = dir.join("b");
        let destination = dir.join("c");
        fs::write(&first, b"1").unwrap();
        fs::write(&second, b"2").unwrap();
        fs::write(&destination, b"3").unwrap();

        let options = options(vec![first, second], Some(destination));
        let (items, errors) = resolve_items(&options);
        assert!(items.is_empty());
        assert!(errors[0].contains("not a directory"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_moving_directory_into_itself() {
        let dir = temp_dir("self");
        let source = dir.join("tree");
        fs::create_dir_all(source.join("nested")).unwrap();

        let options = options(vec![source.clone()], Some(source.join("nested")));
        let item = MoveItem {
            source: source.clone(),
            destination: source.join("nested"),
        };
        let error = validate_item(&item, &options, false).unwrap_err();
        assert!(error.contains("subdirectory of itself"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_identical_source_and_destination() {
        let dir = temp_dir("same_path");
        let source = dir.join("a");
        fs::write(&source, b"x").unwrap();

        let options = options(vec![source.clone()], Some(source));
        let (items, errors) = resolve_items(&options);
        assert!(items.is_empty());
        assert!(errors[0].contains("same file"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_clobber_drops_existing_destination() {
        let dir = temp_dir("noclobber");
        let source = dir.join("a");
        let destination = dir.join("b");
        fs::write(&source, b"source").unwrap();
        fs::write(&destination, b"dest").unwrap();

        let mut options = options(vec![source.clone()], Some(destination.clone()));
        options.overwrite = Overwrite::NoClobber;
        assert!(execute(&options).0.is_empty());
        assert_eq!(fs::read(&source).unwrap(), b"source");
        assert_eq!(fs::read(&destination).unwrap(), b"dest");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_hardlink_alias() {
        let dir = temp_dir("hardlink_alias");
        let source = dir.join("a");
        let destination = dir.join("b");
        fs::write(&source, b"x").unwrap();
        fs::hard_link(&source, &destination).unwrap();

        let options = options(vec![source.clone()], Some(destination.clone()));
        let (errors, _) = execute(&options);
        assert!(
            errors.iter().any(|error| error.contains("same file")),
            "expected same-file error, got {errors:?}"
        );
        assert!(source.exists());
        assert!(destination.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_clobber_skips_hardlink_alias() {
        let dir = temp_dir("hardlink_alias_noclobber");
        let source = dir.join("a");
        let destination = dir.join("b");
        fs::write(&source, b"x").unwrap();
        fs::hard_link(&source, &destination).unwrap();

        let mut options = options(vec![source.clone()], Some(destination.clone()));
        options.overwrite = Overwrite::NoClobber;
        assert!(execute(&options).0.is_empty());
        assert!(source.exists());
        assert!(destination.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn moves_multiple_sources_into_directory() {
        let dir = temp_dir("multi");
        let destination = dir.join("dest");
        fs::create_dir(&destination).unwrap();
        let first = dir.join("a");
        let second = dir.join("b");
        fs::write(&first, b"1").unwrap();
        fs::write(&second, b"2").unwrap();

        let options = options(
            vec![first.clone(), second.clone()],
            Some(destination.clone()),
        );
        assert!(execute(&options).0.is_empty());
        assert!(destination.join("a").is_file());
        assert!(destination.join("b").is_file());
        assert!(!first.exists());
        assert!(!second.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pipeline_runs_every_job_and_sorts_errors() {
        let done = std::sync::atomic::AtomicUsize::new(0);
        let handler = |job: &usize, _chunk_threads: usize| {
            done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if job.is_multiple_of(7) {
                Err(*job)
            } else {
                Ok(())
            }
        };
        let (drained, errors) = run_pipeline(4, &handler, |pipeline| {
            for job in 0..5_000 {
                assert!(pipeline.submit((job, job), job));
            }
            assert!(pipeline.drain());
            let drained = done.load(std::sync::atomic::Ordering::SeqCst);
            for job in 5_000..10_000 {
                assert!(pipeline.submit((job, job), job));
            }
            (drained, 1)
        });
        assert_eq!(drained, 5_000);
        assert_eq!(done.into_inner(), 10_000);
        let failed: Vec<usize> = errors.iter().map(|(_, job)| *job).collect();
        let expected: Vec<usize> = (0..10_000usize)
            .filter(|job| job.is_multiple_of(7))
            .collect();
        assert_eq!(failed, expected);
    }

    #[test]
    fn pipeline_orders_errors_by_group_then_sequence() {
        let handler = |job: &usize, _chunk_threads: usize| Err::<(), usize>(*job);
        let ((), errors) = run_pipeline(3, &handler, |pipeline| {
            pipeline.submit((0, 0), 0);
            pipeline.submit((1, 1), 1);
            pipeline.submit((0, 2), 2);
            ((), 1)
        });
        let order: Vec<usize> = errors.iter().map(|(_, job)| *job).collect();
        assert_eq!(order, vec![0, 2, 1]);
    }

    #[test]
    fn pipeline_passes_final_chunk_threads() {
        let seen = Mutex::new(Vec::new());
        let handler = |_job: &usize, chunk_threads: usize| {
            seen.lock().unwrap().push(chunk_threads);
            Ok::<(), ()>(())
        };
        run_pipeline(4, &handler, |pipeline| {
            pipeline.submit((0, 0), 0);
            ((), 4)
        });
        assert_eq!(seen.into_inner().unwrap(), vec![4]);
    }

    #[test]
    fn pipeline_propagates_worker_panic_without_hanging() {
        for threads in [1, 2, 8] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let handler = |job: &usize, _chunk_threads: usize| {
                    assert_ne!(*job, 40, "worker failure");
                    Ok::<(), ()>(())
                };
                run_pipeline(threads, &handler, |pipeline| {
                    for job in 0..1_000_000 {
                        if !pipeline.submit((job, job), job) {
                            break;
                        }
                        if job % 1_000 == 999 && !pipeline.drain() {
                            break;
                        }
                    }
                    ((), 1)
                })
            }));
            assert!(
                result.is_err(),
                "panic was swallowed with {threads} threads"
            );
        }
    }

    #[test]
    fn pipeline_without_jobs_spawns_nothing() {
        let handler = |_job: &usize, _chunk_threads: usize| Err::<(), ()>(());
        let (output, errors) = run_pipeline(8, &handler, |_pipeline| (7, 1));
        assert_eq!(output, 7);
        assert!(errors.is_empty());
    }
}
