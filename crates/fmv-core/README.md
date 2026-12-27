# fmv-core

Shared copy, metadata, backup, and worker-pool engine for
[`fmv`](https://github.com/f-toolbox/fmv) and
[`fcp`](https://github.com/f-toolbox/fcp).

Modules:

- `copy` — parallel copy engine with `copy_file_range(2)`, `pread`/`pwrite`
  fallback, sparse-file support, atomic overwrites, and metadata application.
- `fsops` — `renameat2` wrappers, directory creation, ownership/mode/timestamp
  helpers, and umask defaults.
- `xattr` — extended attribute, POSIX ACL, and SELinux label copying.
- `backup` — GNU-compatible `simple`, `numbered`, and `existing` backup naming.
- `types` — shared option types (`Overwrite`, `BackupOptions`, `Preserve`,
  `SparseMode`) and parsers.

## Sparse files

`copy::copy_file_with_sparse` takes a `SparseMode`, parsed from
`auto|always|never` by `types::parse_sparse`:

- `Auto` (default, used by `copy::copy_file`): when the source occupies fewer
  blocks than its size, only its data extents are copied
  (`SEEK_DATA`/`SEEK_HOLE`) and holes stay holes; dense sources use
  `copy_file_range(2)`.
- `Always`: data extents are read and aligned 4 KiB blocks of zero bytes are
  not written, so the destination gets holes even for a dense source.
- `Never`: holes in a sparse source are written as zeros with
  `pread`/`pwrite`, so the destination is fully allocated.

Linux only; no async runtime and no external dependencies beyond `libc`.

## License

MIT
