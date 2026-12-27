use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use crate::fsops::{self, RenameOutcome};
use crate::types::{Preserve, SparseMode};

const CHUNK_MIN_SIZE: u64 = 64 * 1024 * 1024;
const CHUNK_ALIGN: u64 = 1024 * 1024;
const COPY_BUFFER_SIZE: usize = 1024 * 1024;
const MAX_COPY_WORKERS: usize = 64;
const SPARSE_BLOCK_SIZE: u64 = 4096;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub enum CopyOutcome {
    Copied,
    Skipped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transfer {
    CopyRange,
    WriteAll,
    SkipHoles,
    SkipZeros,
}

fn temp_path(destination: &Path) -> io::Result<PathBuf> {
    let parent = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!(
                "destination directory '{}' does not exist",
                parent.display()
            ),
        ));
    }
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!(".fmv-tmp-{}-{id}", std::process::id());
    Ok(parent.join(name))
}

fn copy_needs_fallback(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EXDEV)
            | Some(libc::EOPNOTSUPP)
            | Some(libc::ENOSYS)
            | Some(libc::EINVAL)
            | Some(libc::EBADF)
    )
}

fn write_all_at(fd: libc::c_int, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    while !data.is_empty() {
        let written =
            unsafe { libc::pwrite(fd, data.as_ptr().cast(), data.len(), offset as libc::off_t) };
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "pwrite made no progress",
            ));
        }
        let written = written as usize;
        data = &data[written..];
        offset += written as u64;
    }
    Ok(())
}

fn is_zero_block(data: &[u8]) -> bool {
    data.iter().all(|&byte| byte == 0)
}

fn write_nonzero_blocks(fd: libc::c_int, data: &[u8], offset: u64) -> io::Result<()> {
    let mut index = 0usize;
    let mut run_start = None;
    while index < data.len() {
        let position = offset + index as u64;
        let block_end = (position / SPARSE_BLOCK_SIZE + 1) * SPARSE_BLOCK_SIZE;
        let next = index + ((block_end - position) as usize).min(data.len() - index);
        if is_zero_block(&data[index..next]) {
            if let Some(start) = run_start.take() {
                write_all_at(fd, &data[start..index], offset + start as u64)?;
            }
        } else if run_start.is_none() {
            run_start = Some(index);
        }
        index = next;
    }
    if let Some(start) = run_start {
        write_all_at(fd, &data[start..], offset + start as u64)?;
    }
    Ok(())
}

fn copy_span(
    source_fd: libc::c_int,
    destination_fd: libc::c_int,
    offset: u64,
    end: u64,
    buffer: &mut [u8],
    skip_zeros: bool,
) -> io::Result<()> {
    let mut position = offset;
    while position < end {
        let wanted = (end - position).min(buffer.len() as u64) as usize;
        let read = unsafe {
            libc::pread(
                source_fd,
                buffer.as_mut_ptr().cast(),
                wanted,
                position as libc::off_t,
            )
        };
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source file ended before its recorded size",
            ));
        }
        let read = read as usize;
        if skip_zeros {
            write_nonzero_blocks(destination_fd, &buffer[..read], position)?;
        } else {
            write_all_at(destination_fd, &buffer[..read], position)?;
        }
        position += read as u64;
    }
    Ok(())
}

enum Extent {
    Data { start: u64, end: u64 },
    Unsupported,
    End,
}

fn seek_data(source_fd: libc::c_int, offset: u64, end: u64) -> io::Result<Extent> {
    let data = unsafe { libc::lseek(source_fd, offset as libc::off_t, libc::SEEK_DATA) };
    if data < 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENXIO) => Ok(Extent::End),
            Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::ENOSYS) => {
                Ok(Extent::Unsupported)
            }
            _ => Err(error),
        };
    }
    let start = data as u64;
    if start >= end {
        return Ok(Extent::End);
    }

    let hole = unsafe { libc::lseek(source_fd, start as libc::off_t, libc::SEEK_HOLE) };
    if hole < 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENXIO) => Ok(Extent::Data { start, end }),
            Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::ENOSYS) => {
                Ok(Extent::Unsupported)
            }
            _ => Err(error),
        };
    }
    let finish = (hole as u64).min(end);
    if finish <= start {
        return Ok(Extent::Unsupported);
    }
    Ok(Extent::Data { start, end: finish })
}

fn copy_fallback(
    source_fd: libc::c_int,
    destination_fd: libc::c_int,
    offset: u64,
    end: u64,
    transfer: Transfer,
) -> io::Result<()> {
    let buffer_size = ((end - offset).min(COPY_BUFFER_SIZE as u64)).max(1) as usize;
    let mut buffer = vec![0u8; buffer_size];
    let skip_zeros = transfer == Transfer::SkipZeros;

    if matches!(transfer, Transfer::CopyRange | Transfer::WriteAll) {
        return copy_span(source_fd, destination_fd, offset, end, &mut buffer, false);
    }

    let mut position = offset;
    while position < end {
        match seek_data(source_fd, position, end)? {
            Extent::Data { start, end: finish } => {
                copy_span(
                    source_fd,
                    destination_fd,
                    start,
                    finish,
                    &mut buffer,
                    skip_zeros,
                )?;
                position = finish;
            }
            Extent::Unsupported => {
                return copy_span(
                    source_fd,
                    destination_fd,
                    position,
                    end,
                    &mut buffer,
                    skip_zeros,
                );
            }
            Extent::End => return Ok(()),
        }
    }
    Ok(())
}

fn copy_range(
    source_fd: libc::c_int,
    destination_fd: libc::c_int,
    offset: u64,
    length: u64,
    transfer: Transfer,
) -> io::Result<()> {
    let end = offset + length;
    if transfer != Transfer::CopyRange {
        return copy_fallback(source_fd, destination_fd, offset, end, transfer);
    }

    let mut position = offset;
    while position < end {
        let mut source_offset = position as libc::off_t;
        let mut destination_offset = position as libc::off_t;
        let remaining = (end - position) as usize;
        let copied = unsafe {
            libc::copy_file_range(
                source_fd,
                &mut source_offset,
                destination_fd,
                &mut destination_offset,
                remaining,
                0,
            )
        };
        if copied > 0 {
            position += copied as u64;
            continue;
        }
        if copied == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "copy_file_range made no progress",
            ));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if copy_needs_fallback(&error) {
            return copy_fallback(source_fd, destination_fd, position, end, transfer);
        }
        return Err(error);
    }
    Ok(())
}

fn copy_chunks(
    source_fd: libc::c_int,
    destination_fd: libc::c_int,
    size: u64,
    threads: usize,
    transfer: Transfer,
) -> io::Result<()> {
    let workers = (threads as u64)
        .min((size / CHUNK_MIN_SIZE).max(1))
        .min(MAX_COPY_WORKERS as u64) as usize;
    if workers <= 1 {
        return copy_range(source_fd, destination_fd, 0, size, transfer);
    }

    let rough = size.div_ceil(workers as u64);
    let chunk = rough.div_ceil(CHUNK_ALIGN) * CHUNK_ALIGN;

    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        let mut start = 0u64;
        while start < size {
            let length = chunk.min(size - start);
            handles.push(
                scope.spawn(move || copy_range(source_fd, destination_fd, start, length, transfer)),
            );
            start += chunk;
        }

        let mut first_error = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                Err(_) => {
                    first_error
                        .get_or_insert_with(|| io::Error::other("copy worker thread panicked"));
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    })
}

fn copy_contents(
    source: &File,
    destination: &File,
    meta: &Metadata,
    chunk_threads: usize,
    sparse: SparseMode,
) -> io::Result<()> {
    let size = meta.len();
    let source_sparse = meta.blocks().saturating_mul(512) < size;
    let transfer = match (sparse, source_sparse) {
        (SparseMode::Always, _) => Transfer::SkipZeros,
        (SparseMode::Auto, true) => Transfer::SkipHoles,
        (SparseMode::Never, true) => Transfer::WriteAll,
        (SparseMode::Auto | SparseMode::Never, false) => Transfer::CopyRange,
    };
    copy_chunks(
        source.as_raw_fd(),
        destination.as_raw_fd(),
        size,
        chunk_threads,
        transfer,
    )?;
    destination.set_len(size)
}

fn finish_temp(temp: &Path, destination: &Path, no_clobber: bool) -> io::Result<CopyOutcome> {
    match fsops::rename_entry(temp, destination, no_clobber) {
        Ok(RenameOutcome::Renamed) => Ok(CopyOutcome::Copied),
        Ok(RenameOutcome::Skipped) => {
            fs::remove_file(temp)?;
            Ok(CopyOutcome::Skipped)
        }
        Err(error) => {
            let _ = fs::remove_file(temp);
            Err(error)
        }
    }
}

fn copy_into(
    source_file: &File,
    destination_file: &File,
    meta: &Metadata,
    chunk_threads: usize,
    preserve: Preserve,
    sparse: SparseMode,
) -> io::Result<()> {
    copy_contents(source_file, destination_file, meta, chunk_threads, sparse)
        .and_then(|()| fsops::apply_fd_meta(destination_file, source_file, meta, preserve))
}

pub fn copy_file(
    source: &Path,
    destination: &Path,
    no_clobber: bool,
    chunk_threads: usize,
    preserve: Preserve,
) -> io::Result<CopyOutcome> {
    copy_file_with_sparse(
        source,
        destination,
        no_clobber,
        chunk_threads,
        preserve,
        SparseMode::Auto,
    )
}

pub fn copy_file_with_sparse(
    source: &Path,
    destination: &Path,
    no_clobber: bool,
    chunk_threads: usize,
    preserve: Preserve,
    sparse: SparseMode,
) -> io::Result<CopyOutcome> {
    let source_file = File::open(source)?;
    let meta = source_file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{}' is not a regular file", source.display()),
        ));
    }

    let create_mode = if preserve.mode { 0o600 } else { 0o666 };
    let new_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(create_mode)
        .open(destination);

    match new_file {
        Ok(destination_file) => {
            if let Err(error) = copy_into(
                &source_file,
                &destination_file,
                &meta,
                chunk_threads,
                preserve,
                sparse,
            ) {
                drop(destination_file);
                let _ = fs::remove_file(destination);
                return Err(error);
            }
            return Ok(CopyOutcome::Copied);
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if no_clobber {
                return Ok(CopyOutcome::Skipped);
            }
        }
        Err(error) => return Err(error),
    }

    let (temp, destination_file) = loop {
        let candidate = temp_path(destination)?;
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    if let Err(error) = copy_into(
        &source_file,
        &destination_file,
        &meta,
        chunk_threads,
        preserve,
        sparse,
    ) {
        drop(destination_file);
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if !preserve.mode
        && let Err(error) = fsops::set_default_fd_mode(&destination_file)
    {
        drop(destination_file);
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    drop(destination_file);

    finish_temp(&temp, destination, no_clobber)
}

pub fn copy_symlink(
    source: &Path,
    destination: &Path,
    no_clobber: bool,
    preserve: Preserve,
) -> io::Result<CopyOutcome> {
    if no_clobber && fs::symlink_metadata(destination).is_ok() {
        return Ok(CopyOutcome::Skipped);
    }

    let meta = fs::symlink_metadata(source)?;
    let target = fs::read_link(source)?;

    let temp = loop {
        let candidate = temp_path(destination)?;
        match create_symlink(target.as_os_str().as_bytes(), &candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    if let Err(error) = fsops::apply_symlink_meta(source, &temp, &meta, preserve) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }

    finish_temp(&temp, destination, no_clobber)
}

fn create_symlink(target: &[u8], link_path: &Path) -> io::Result<()> {
    let target = std::ffi::CString::new(target).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "symlink target contains a null byte",
        )
    })?;
    let link_path = std::ffi::CString::new(link_path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a null byte"))?;
    let result = unsafe { libc::symlink(target.as_ptr(), link_path.as_ptr()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::symlink;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("fmv_copy_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn populate(path: &Path, size: usize) -> Vec<u8> {
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        fs::write(path, &data).unwrap();
        data
    }

    #[test]
    fn copies_small_file_with_metadata() {
        let dir = temp_dir("small");
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        let data = populate(&source, 8192);
        let meta = fs::metadata(&source).unwrap();

        assert!(matches!(
            copy_file(&source, &destination, false, 1, Preserve::all()).unwrap(),
            CopyOutcome::Copied
        ));
        assert_eq!(fs::read(&destination).unwrap(), data);
        let copied = fs::metadata(&destination).unwrap();
        assert_eq!(copied.mode() & 0o7777, meta.mode() & 0o7777);
        assert_eq!(copied.mtime(), meta.mtime());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copies_large_file_in_parallel_chunks() {
        let dir = temp_dir("chunks");
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        let data = populate(&source, CHUNK_MIN_SIZE as usize + 3 * 1024 * 1024);

        assert!(matches!(
            copy_file(&source, &destination, false, 8, Preserve::all()).unwrap(),
            CopyOutcome::Copied
        ));
        assert_eq!(fs::read(&destination).unwrap(), data);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_clobber_keeps_destination() {
        let dir = temp_dir("noclobber");
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        fs::write(&source, b"source").unwrap();
        fs::write(&destination, b"destination").unwrap();

        assert!(matches!(
            copy_file(&source, &destination, true, 1, Preserve::all()).unwrap(),
            CopyOutcome::Skipped
        ));
        assert_eq!(fs::read(&destination).unwrap(), b"destination");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copies_symlink_target() {
        let dir = temp_dir("symlink");
        let target = dir.join("target");
        let link = dir.join("link");
        let copied = dir.join("copied");
        fs::write(&target, b"x").unwrap();
        symlink("target", &link).unwrap();

        assert!(matches!(
            copy_symlink(&link, &copied, false, Preserve::all()).unwrap(),
            CopyOutcome::Copied
        ));
        assert_eq!(fs::read_link(&copied).unwrap(), PathBuf::from("target"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replaces_symlink_destination_without_touching_target() {
        let dir = temp_dir("symlink_dest");
        let source = dir.join("source.bin");
        let victim = dir.join("victim.bin");
        let destination = dir.join("destination.bin");
        fs::write(&source, b"source").unwrap();
        fs::write(&victim, b"victim").unwrap();
        symlink("victim.bin", &destination).unwrap();

        assert!(matches!(
            copy_file(&source, &destination, false, 1, Preserve::all()).unwrap(),
            CopyOutcome::Copied
        ));
        assert!(!fs::symlink_metadata(&destination).unwrap().is_symlink());
        assert_eq!(fs::read(&destination).unwrap(), b"source");
        assert_eq!(fs::read(&victim).unwrap(), b"victim");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replaces_hardlink_destination_without_touching_other_link() {
        let dir = temp_dir("hardlink_dest");
        let source = dir.join("source.bin");
        let other = dir.join("other.bin");
        let destination = dir.join("destination.bin");
        fs::write(&source, b"source").unwrap();
        fs::write(&other, b"old").unwrap();
        fs::hard_link(&other, &destination).unwrap();

        assert!(matches!(
            copy_file(&source, &destination, false, 1, Preserve::all()).unwrap(),
            CopyOutcome::Copied
        ));
        assert_eq!(fs::read(&destination).unwrap(), b"source");
        assert_eq!(fs::read(&other).unwrap(), b"old");
        assert_ne!(
            fs::metadata(&destination).unwrap().ino(),
            fs::metadata(&other).unwrap().ino()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_clobber_preserves_symlink_destination() {
        let dir = temp_dir("symlink_noclobber");
        let source = dir.join("source.bin");
        let victim = dir.join("victim.bin");
        let destination = dir.join("destination.bin");
        fs::write(&source, b"source").unwrap();
        fs::write(&victim, b"victim").unwrap();
        symlink("victim.bin", &destination).unwrap();

        assert!(matches!(
            copy_file(&source, &destination, true, 1, Preserve::all()).unwrap(),
            CopyOutcome::Skipped
        ));
        assert!(fs::symlink_metadata(&destination).unwrap().is_symlink());
        assert_eq!(fs::read(&victim).unwrap(), b"victim");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_copy_leaves_no_temp_file_or_partial_destination() {
        let dir = temp_dir("temp_cleanup");
        let source = dir.join("source.bin");
        let destination = dir.join("destination");
        fs::write(&source, b"data").unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep"), b"x").unwrap();

        assert!(copy_file(&source, &destination, false, 1, Preserve::all()).is_err());
        assert!(destination.is_dir());
        assert_eq!(fs::read(destination.join("keep")).unwrap(), b"x");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".fmv-tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preserves_sparse_layout() {
        use std::io::{Read, Seek, SeekFrom, Write};

        let dir = temp_dir("sparse");
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        let size = 16 * 1024 * 1024;

        let file = File::create(&source).unwrap();
        file.set_len(size).unwrap();
        drop(file);
        let mut file = OpenOptions::new().write(true).open(&source).unwrap();
        file.seek(SeekFrom::Start(4096)).unwrap();
        file.write_all(b"hello").unwrap();
        drop(file);

        if fs::metadata(&source).unwrap().blocks() * 512 >= size {
            fs::remove_dir_all(dir).unwrap();
            return;
        }

        assert!(matches!(
            copy_file(&source, &destination, false, 4, Preserve::all()).unwrap(),
            CopyOutcome::Copied
        ));
        let meta = fs::metadata(&destination).unwrap();
        assert_eq!(meta.len(), size);
        assert!(
            meta.blocks() * 512 < size,
            "destination lost its sparse layout: {} blocks",
            meta.blocks()
        );
        let mut copied = File::open(&destination).unwrap();
        copied.seek(SeekFrom::Start(4096)).unwrap();
        let mut data = [0u8; 5];
        copied.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"hello");
        fs::remove_dir_all(dir).unwrap();
    }

    fn supports_holes(dir: &Path) -> bool {
        let probe = dir.join("probe.bin");
        let file = File::create(&probe).unwrap();
        file.set_len(16 * 1024 * 1024).unwrap();
        drop(file);
        let sparse = fs::metadata(&probe).unwrap().blocks() * 512 < 16 * 1024 * 1024;
        fs::remove_file(&probe).unwrap();
        sparse
    }

    fn write_dense_with_islands(path: &Path, size: usize) -> Vec<u8> {
        use std::io::Write;

        let mut data = vec![0u8; size];
        for (offset, pattern) in [
            (0usize, b"head".as_slice()),
            (5 * 1024 * 1024 + 17, b"middle island"),
            (size - 4096 - 3, b"tail-crossing-block"),
        ] {
            data[offset..offset + pattern.len()].copy_from_slice(pattern);
        }
        let mut file = File::create(path).unwrap();
        file.write_all(&data).unwrap();
        file.sync_all().unwrap();
        data
    }

    fn assert_always_creates_holes(name: &str, size: usize, threads: usize) {
        let dir = temp_dir(name);
        if !supports_holes(&dir) {
            fs::remove_dir_all(dir).unwrap();
            return;
        }
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        let data = write_dense_with_islands(&source, size);
        let source_meta = fs::metadata(&source).unwrap();
        if source_meta.blocks() * 512 < size as u64 {
            fs::remove_dir_all(dir).unwrap();
            return;
        }

        assert!(matches!(
            copy_file_with_sparse(
                &source,
                &destination,
                false,
                threads,
                Preserve::all(),
                SparseMode::Always
            )
            .unwrap(),
            CopyOutcome::Copied
        ));
        let meta = fs::metadata(&destination).unwrap();
        assert_eq!(meta.len(), size as u64);
        assert!(
            meta.blocks() * 512 < size as u64,
            "sparse=always left destination dense: {} blocks",
            meta.blocks()
        );
        assert_eq!(fs::read(&destination).unwrap(), data);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sparse_always_punches_zero_runs_in_dense_source() {
        assert_always_creates_holes("sparse_always", 16 * 1024 * 1024, 1);
    }

    #[test]
    fn sparse_always_punches_zero_runs_with_parallel_chunks() {
        assert_always_creates_holes(
            "sparse_always_chunks",
            CHUNK_MIN_SIZE as usize + 3 * 1024 * 1024,
            4,
        );
    }

    #[test]
    fn sparse_always_overwrite_creates_holes() {
        let dir = temp_dir("sparse_always_overwrite");
        if !supports_holes(&dir) {
            fs::remove_dir_all(dir).unwrap();
            return;
        }
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        let size = 8 * 1024 * 1024;
        let data = write_dense_with_islands(&source, size);
        fs::write(&destination, vec![0xffu8; size]).unwrap();

        assert!(matches!(
            copy_file_with_sparse(
                &source,
                &destination,
                false,
                1,
                Preserve::all(),
                SparseMode::Always
            )
            .unwrap(),
            CopyOutcome::Copied
        ));
        let meta = fs::metadata(&destination).unwrap();
        assert!(meta.blocks() * 512 < size as u64);
        assert_eq!(fs::read(&destination).unwrap(), data);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sparse_never_fills_holes() {
        use std::io::{Seek, SeekFrom, Write};

        let dir = temp_dir("sparse_never");
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        let size = 16 * 1024 * 1024;

        let mut file = File::create(&source).unwrap();
        file.set_len(size).unwrap();
        file.seek(SeekFrom::Start(4096)).unwrap();
        file.write_all(b"hello").unwrap();
        file.seek(SeekFrom::Start(size - 100)).unwrap();
        file.write_all(b"tail").unwrap();
        drop(file);

        if fs::metadata(&source).unwrap().blocks() * 512 >= size {
            fs::remove_dir_all(dir).unwrap();
            return;
        }

        assert!(matches!(
            copy_file_with_sparse(
                &source,
                &destination,
                false,
                4,
                Preserve::all(),
                SparseMode::Never
            )
            .unwrap(),
            CopyOutcome::Copied
        ));
        let meta = fs::metadata(&destination).unwrap();
        assert_eq!(meta.len(), size);
        assert!(
            meta.blocks() * 512 >= size,
            "sparse=never left holes: {} blocks",
            meta.blocks()
        );
        assert_eq!(fs::read(&destination).unwrap(), fs::read(&source).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn write_nonzero_blocks_skips_only_aligned_zero_blocks() {
        let dir = temp_dir("nonzero_blocks");
        let path = dir.join("target.bin");
        let block = SPARSE_BLOCK_SIZE as usize;
        let offset = 100usize;
        let total = offset + 3 * block;
        fs::write(&path, vec![0xffu8; total]).unwrap();
        let file = OpenOptions::new().write(true).open(&path).unwrap();

        let mut data = vec![0u8; 3 * block];
        data[10] = 1;
        data[2 * block] = 2;
        write_nonzero_blocks(file.as_raw_fd(), &data, offset as u64).unwrap();
        drop(file);

        let written = fs::read(&path).unwrap();
        let untouched = |range: std::ops::Range<usize>| written[range].iter().all(|&b| b == 0xff);
        assert!(untouched(0..offset));
        assert_eq!(&written[offset..block], &data[..block - offset]);
        assert!(untouched(block..2 * block), "zero block was written");
        assert_eq!(
            &written[2 * block..3 * block],
            &data[2 * block - offset..3 * block - offset]
        );
        assert!(untouched(3 * block..total), "zero tail was written");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn leaves_no_destination_after_failure() {
        let dir = temp_dir("failure");
        let source = dir.join("missing.bin");
        let destination = dir.join("destination.bin");
        assert!(copy_file(&source, &destination, false, 1, Preserve::all()).is_err());
        assert!(!destination.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    fn set_xattr(path: &Path, name: &str, value: &[u8]) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let name = CString::new(name).unwrap();
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }

    fn get_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let name = CString::new(name).unwrap();
        let length =
            unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if length < 0 {
            return None;
        }
        let mut value = vec![0u8; length as usize];
        if length > 0 {
            let got = unsafe {
                libc::getxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            assert_eq!(got, length);
        }
        Some(value)
    }

    #[test]
    fn preserves_extended_attributes() {
        let dir = temp_dir("xattr");
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        populate(&source, 128);
        set_xattr(&source, "user.fmv_test", b"value");
        set_xattr(&source, "user.fmv_second", b"other");

        assert!(matches!(
            copy_file(&source, &destination, false, 1, Preserve::all()).unwrap(),
            CopyOutcome::Copied
        ));
        assert_eq!(
            get_xattr(&destination, "user.fmv_test"),
            Some(b"value".to_vec())
        );
        assert_eq!(
            get_xattr(&destination, "user.fmv_second"),
            Some(b"other".to_vec())
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_extended_attributes_when_not_preserved() {
        let dir = temp_dir("no_xattr");
        let source = dir.join("source.bin");
        let destination = dir.join("destination.bin");
        populate(&source, 128);
        set_xattr(&source, "user.fmv_test", b"value");
        let preserve = Preserve {
            xattrs: false,
            context: false,
            ..Preserve::all()
        };

        assert!(matches!(
            copy_file(&source, &destination, false, 1, preserve).unwrap(),
            CopyOutcome::Copied
        ));
        assert_eq!(get_xattr(&destination, "user.fmv_test"), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
