# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions use
[Semantic Versioning](https://semver.org/).

## [0.4.4] - 2026-12-27

### Added

- `fmv-core` 0.1.2 (2026-12-27): GNU-style sparse policy. New
  `types::SparseMode` (`Auto`, `Always`, `Never`), `types::parse_sparse`, and
  `copy::copy_file_with_sparse`. `Always` turns aligned 4 KiB runs of zero
  bytes into holes even in dense sources; `Never` writes holes out as allocated
  zeros. `copy::copy_file` keeps its signature and `Auto` behavior.

### Changed

- Cross-device directory moves stream file jobs to the worker pool through a
  bounded queue while the tree is walked, instead of planning the whole tree
  first. Destination directories are created before their children are queued,
  each directory is read and closed before descending, and copy errors keep
  walk order. Hard links, last-operand-wins for duplicate basenames, directory
  metadata, JSON events, and source removal behave as before.
- Peak memory for a 100,000-file tree (1000 dirs x 100 files, tmpfs to btrfs)
  dropped from 64.1 MiB to 4.1 MiB; wall time is unchanged there because the
  destination filesystem is the bottleneck. On a 30,000-file tree (300 dirs x
  100 files, 30 interleaved runs per binary) the median wall time went from
  752 ms to 710 ms, while kernel CPU time rose from 1145 ms to 1224 ms. The 100 dirs x 20 files benchmark
  went from 25-28 ms to 19-20 ms on the same machine.
- `bench/bench.sh` has an opt-in `LARGE_TREE_DIRS`/`LARGE_TREE_FILES` scenario;
  `scripts/stress.sh` adds a `DEPTH` chain (default 300) moved under its
  256-descriptor limit.

### Fixed

- Moving a directory tree deeper than the open file limit across filesystems
  failed with `Too many open files`; the walk no longer keeps one directory
  handle open per level.
- A 100,000-file cross-device tree move aborted with a failed allocation under
  the stress script's 256 MiB virtual memory limit.

## [0.4.3] - 2026-12-19

### Added

- `cargo binstall` metadata for prebuilt GNU and musl x86_64 Linux archives.
- Release workflow verifies per-archive checksums and attaches a combined
  `SHA256SUMS` manifest.

### Changed

- Moved `fcp` (`fcp-rs`), its benchmark, AUR packaging, and stress script to
  the separate [f-toolbox/fcp](https://github.com/f-toolbox/fcp) repository.
  `fmv-core` remains in this workspace and `fcp` depends on the published
  crate.
- Tightened dependency requirements in `fmv-rs` and `fmv-core` to current
  stable releases.

## [0.4.2] - 2026-12-16

### Changed

- Updated dependencies and repository metadata for the `f-toolbox`
  organization.
- `fmv-core` 0.1.1 updates its published repository metadata alongside the
  workspace dependency refresh.

## [0.4.1] - 2026-12-16

### Added

- `fcp` (`fcp-rs` 0.1.0), a fast multi-threaded recursive copier built on the
  shared `fmv-core` engine, with `-r/-R`, `-a`, `-p`/`--preserve`, backups,
  JSON events, dry runs, completions, and a man page.
- `fmv-core` (`0.1.0`) workspace crate containing the copy, metadata, xattr,
  backup, and worker-pool engine shared by `fmv` and `fcp`.
- `bench/bench-copy.sh` for reproducible `cp` vs `fcp` benchmarks.

### Fixed

- Cross-filesystem `fmv` skips caused by `-n`, `-u`, or a declined `-i`
  prompt no longer emit a spurious `moved` event or increment `moved`.

## [0.4.0] - 2026-12-16

### Added

- `scripts/stress.sh` for repeated cross-device tree moves under memory and
  file-descriptor limits, with temporary-file checks.
- `-b`/`--backup[=CONTROL]` and `-S`/`--suffix` with GNU-compatible `simple`,
  `numbered`, and `existing` backup naming, including `VERSION_CONTROL` and
  `SIMPLE_BACKUP_SUFFIX`.
- Extended attributes, POSIX ACLs, and SELinux labels are preserved on
  cross-filesystem copies.
- `--preserve[=ATTR_LIST]` to select which attributes are preserved on
  cross-filesystem copies.
- Differential tests for backup naming across devices and integration tests
  for xattr, ACL, and selective-preservation behavior.

## [0.3.0] - 2026-12-08

### Added

- `-i`/`--interactive` prompts before overwriting and exits with status 1 when
  the overwrite is declined, matching GNU `mv`.
- `-u`/`--update` moves only when the source is strictly newer than the
  destination.
- `--json` skip events now include `not newer` and `declined` reasons.
- Hard links inside a cross-filesystem moved tree are recreated with `link(2)`
  instead of being copied as independent files.
- Shell completion generation for bash, zsh, and fish.
- A `fmv(1)` man page, installed by the AUR package and shipped in releases.
- A GNU `mv` differential test suite covering same-device and cross-device
  moves, update/interactive modes, symlinks, and hard links.
- A nightly AddressSanitizer/LeakSanitizer CI job that performs a real
  cross-device tree move.

## [0.2.0] - 2026-12-07

### Added

- `--json` for machine-readable per-operation events and a final summary.
- `--dry-run` for validating operands and reporting planned actions without
  modifying the filesystem.
- GitHub Actions CI with formatting, clippy, tests, a release build, and an
  MSRV check. CI mounts a tmpfs so the cross-device tests always run.
- GitHub Actions release workflow for x86_64 gnu/musl tarballs with checksums.
- Arch Linux packaging under `packaging/aur`.
- Cross-device tests can be made mandatory with `FMV_REQUIRE_CROSS_DEVICE=1`.
- `bench/bench-large.sh` for sustained 10 GiB+ file and tree moves, with
  per-run throughput, variance, and checksum verification.

### Fixed

- Overwriting an existing destination across filesystems now replaces symlinks
  and hard links instead of following the link or truncating the shared inode.
- Copies to the same destination are serialized in command-line order, so
  sources with identical names no longer interleave their bytes.
- Directories are created writable while their contents are copied, then
  restored to the source mode, so read-only source trees can be moved.
- `-f` specified after `-n` now restores overwrite behavior.
- Moving two names for the same inode now fails with "same file" instead of
  silently succeeding.
- Duplicate directory destinations are rejected instead of being merged, and
  file-versus-directory conflicts are reported in argument order.
- `-t` combined with `-T` is rejected instead of silently ignoring `-T`.

### Changed

- Fresh destinations are still written directly; existing destinations are
  overwritten through a temporary file and an atomic rename, so a failed
  overwrite keeps the previous file intact.

## [0.1.0] - 2026-12-07

### Added

- `fmv` with cross-filesystem moves, parallel copy workers, and a stat-free
  same-filesystem rename fast path.
- `-f`, `-n`, `-v`, `-t`, `-T`, and `-j/--threads` options.
- Recursive cross-device directory moves with mode and timestamp preservation.
- Symlink moves that preserve the link itself.
- `copy_file_range(2)` with `pread`/`pwrite` fallback and chunked parallel copy
  for large single files.
- `bench/bench.sh` to reproduce the numbers in the README.
