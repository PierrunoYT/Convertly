# Development and architecture

## Build and run

The Cargo package is `convertly`, version `0.1.0`, using Rust edition 2024. Use a current stable Rust toolchain and native platform build tools. A graphical desktop is needed to run the application. FFmpeg is an optional runtime dependency, not a bundled Cargo dependency.

```sh
cargo run --release --locked
cargo build --release --locked
cargo test --locked --workspace
```

Build artifacts are written to `target/`, which is ignored by Git. Release executables are `target/release/convertly` or `target/release/convertly.exe`. Windows release builds use the Windows GUI subsystem, so no console window is opened for the main application.

The source includes Windows, macOS, and Unix file-manager integration. The README lists each platform's build dependencies, and CI tests on Windows, macOS, and Linux (see [Continuous integration](#continuous-integration)).

## Source layout

- `Cargo.toml`: package metadata, dependencies, and the workspace.
- `Cargo.lock`: resolved dependency versions.
- `build.rs`: embeds `assets/logos/logo.png` as the Windows executable icon.
- `src/main.rs`: native window layout (header, toolbar, queue card, **Output options** panel, bottom bar), queue state, file import, worker scheduling, progress, and file-manager integration.
- `src/theme.rs`: the light visual style: color palette, global egui style, card frames, and the tinted/primary button and pill helpers. Use its colors instead of hard-coding new ones.
- `src/import.rs`: bounded, link-safe iterative folder traversal for background file and folder import.
- `src/converter.rs`: extension/category detection, target defaults, image/data/media backends, and unit tests.
- `src/output.rs`: batch input identity protection, destination planning, staged output publication, and filesystem regression tests.
- `crates/file-id/`: `convertly-file-id`, a small crate that safely wraps the two file-identity calls std does not expose: `GetFileInformationByHandleEx` with `FileIdInfo` on Windows and the `FS_IOC_GETVERSION` ioctl on Linux. It holds the project's only `unsafe` code, so the application crate can forbid it.
- `scripts/bundle-macos.sh`: builds `target/release/Convertly.app` on macOS: the release binary, an `.icns` icon generated from `logo.png` with `sips` and `iconutil`, and `Info.plist` (version from `Cargo.toml`), ad-hoc signed with `codesign`. It needs only the tools that ship with macOS.
- `assets/screenshots/`: the README screenshot (`main-window.png`, captured at 2× from a real batch). It is not embedded in the application.
- `assets/logos/`: transparent logo (`logo.png`) and light/dark previews (`logo-light.png`, `logo-dark.png`). Only `logo.png` is embedded and shared by the window icon, app header, empty queue, and README. The UI texture is uploaded once at startup and retained by `App`.
- `docs/`: user-facing behavior and developer reference.

The project is a binary crate with internal `converter`, `import`, `output`, and `theme` modules, plus the `convertly-file-id` helper crate in the same workspace. It does not expose a library API, HTTP server, or conversion CLI.

## Dependencies

- `eframe`/`egui`: native desktop UI and rendering.
- `rfd`: native file and folder dialogs.
- `image`: image decoding, normalization, resizing, and encoding.
- `serde_json`, `serde-saphyr`, `toml`, `csv`: structured data parsing and serialization.
- `anyhow`: backend errors with context.
- `tempfile`: owned staging files/directories. `convertly-file-id` (Windows and Linux) and `libc` (Unix): file identity keys and non-blocking source opens.
- Standard-library threads, channels, locks, and subprocesses: job execution and FFmpeg integration.

## Conversion lifecycle

### Import and state

`App` holds queued `FileItem`s, output directory, conversion `Options`, worker message receiver, batch cancel flag and batch thread handle, counters, the running import (if any), and the import summary. A `FileItem` contains its path, detected `Category`, target, and `Status`.

`App::add_paths` starts `import::scan` on a background thread and receives its events over a channel; `poll_import` handles up to 2,048 of them per frame and requests another frame for the rest. Each frame, `QueueSummary` gathers the pending count, the categories present among pending rows, and whether any pending row needs FFmpeg in one pass over the queue (whether a row needs FFmpeg is decided once, when it is added), for the toolbar and bottom bar. The scan (`src/import.rs`) is an iterative depth-first walk in sorted order. Picked roots are followed even when they are links; links found inside folders (`FileType::is_symlink`, which on Windows covers symlinks and junctions but not cloud-file placeholders) are reported and skipped. `import::Limits` bounds depth (64), queued files (100,000), folders (20,000), and total entries (500,000). Entries are counted as each directory is read, including unreadable ones, so a folder with millions of entries is never listed or sorted in full; entries read before the limit are still processed, then the scan reports the limit. Events reach the UI through a bounded channel (4,096 events), so the scan waits for the UI instead of buffering without limit. Unsupported extensions, skipped links, too-deep folders, read errors, and special files are reported as events and shown in the top-bar summary. Exact-path duplicates are dropped with a `HashSet`; paths are not canonicalized.

### Planning

`App::start` snapshots the queue into a `Batch` and runs it on a background thread, so slow network shares or crowded output folders never freeze the window; the queue stays locked from that point. The batch first constructs an `OutputPlanner` protecting all queued inputs, including completed rows, and the outputs of completed rows (by name and, when readable, file identity), so retrying failed rows never replaces an earlier result. It ignores completed rows for conversion and fails media rows when FFmpeg was not found; rows that cannot be planned finish immediately with their error. FFmpeg is located once on a background thread at startup (`converter::ffmpeg_path`); **Convert** waits for that check only when pending rows need FFmpeg (audio, video, or AVIF input). For each remaining row, the planner chooses a source-adjacent or custom-directory path, adding numbered suffixes when needed, up to 10,000 attempts per job.

The planner resolves parent directories, conservatively case-folds reserved names, and records each source's `FileKey` (device, inode, and inode change time on Unix, plus the inode generation on Linux; volume serial and 128-bit file ID on Windows). Keys are read and the file closed immediately, so a batch holds no open file per queued job. It protects input paths and hard-link identities, skips destination links/reparse points and special files, and records the key of any existing file selected for replacement.

`OutputPlanner::new` returns per-input errors instead of failing the batch: a source that cannot be inspected fails only its own row, and is ignored if that row is already done. Its names are still reserved so no output can take them.

Linux file systems such as ext4 give a deleted file's inode number to the next new file, and kernels without fine-grained timestamps often give it the same change time, so a file deleted and recreated right after planning would otherwise match the old key. The inode generation (`FS_IOC_GETVERSION`, read in `crates/file-id` because the main crate forbids unsafe code) differs and is stored in the key's high 64 bits. It needs an open handle, so `FileKey::of_path` opens only regular files and directories, non-blocking; where the file cannot be opened or the file system has no generation, it is 0 and the key falls back to device, inode, and change time.

Windows identities use the 128-bit `FILE_ID_INFO` ID rather than the 64-bit `nFileIndex`, which is not unique on ReFS. SMB shares backed by NTFS pass the same 128-bit ID through. A file system that cannot report a 128-bit ID, or reports 0 (some network and FAT redirectors), gives an unknown identity. Checks then fail safe: an existing destination with unknown identity is never replaced (a numbered name is used instead), and an existing file of unknown identity is treated as a possible source.

Before converting, `OutputPlan::open_source` opens the source once (non-blocking on Unix, so a FIFO cannot hang the worker), checks it is still a regular file with the planned identity, and the image/data backends read from that handle. FFmpeg reopens the path itself immediately after the same check, so `StagedOutput::check_source` repeats it once conversion finishes and before publication (for every backend). Source keys are captured once when the batch starts and reused when each row is planned; on Windows the key's change field is the last write time, so in-place edits are detected there too. Directory creation failures are also reported.

### Workers and UI updates

Once planning finishes, the batch thread starts scoped workers and joins them. Jobs are reversed into a `Mutex<Vec<Job>>` so workers popping from the end begin in list order. The pool size is available parallelism capped at four, with a fallback of two if querying parallelism fails.

Each worker sends `Started(index)` and `Finished(index, result)` through an MPSC channel and requests an egui repaint. `App::poll` consumes messages without blocking, updates row status, and counts finished jobs. Channel disconnection ends the running state. Job completion order is not guaranteed.

`Status` transitions are normally `Pending` → `Running` → `Done(output)` or `Failed(error)`. Failed rows can be rescheduled; completed rows are locked against target changes and excluded from subsequent runs. Queue mutations are disabled during execution so message indices remain valid.

Each batch has a cancel flag. **Cancel** sets it: planning stops between inputs and between output-name probes (a partly protected batch plans nothing), workers stop taking jobs, running FFmpeg processes are killed within about 100 ms, image jobs stop while waiting for the memory budget and after decoding and resizing, and data jobs stop while waiting for the memory budget; work past those checkpoints finishes. Rows that never finished are marked `cancelled` (or `conversion did not finish` if workers exited for another reason) when the channel disconnects. A panic inside a conversion is caught with `catch_unwind` and reported as that row's `internal error`. Closing the window cancels the batch and waits up to 5 seconds for workers, so FFmpeg is stopped and staging files are cleaned up; an image or data job still running after that may leave a staging directory behind. There are no per-file progress callbacks.

### Backend dispatch

`convert` consumes an `OutputPlan`, creates an owned staging directory on the output filesystem, and dispatches by category:

- Images decode into `DynamicImage` and encode to the open staging file, with checked buffer flushing (including JPEG). AVIF sources are first decoded by FFmpeg (`decode_avif`, sharing `run_ffmpeg` with the media backend) to a PNG in the staging directory.
- Data passes through a `serde_json::Value` intermediate representation and writes to the open staging file.
- Audio/video invokes FFmpeg with fixed target-specific arguments and a staged filename retaining the target extension.

The planner captures overwrite policy in the plan; the backend cannot publish to an arbitrary destination path. Successful conversion returns the committed output path. All backends synchronize the staged file before publication. On Unix the staged file is created with mode 0666 minus the process umask (usually 0644), like any newly created file, rather than tempfile's owner-only 0600; FFmpeg writes into that file, so media outputs get the same mode. The staging directory is created with mode 0700, so the staged file stays private to the owner until publication. A replaced destination takes the new file's mode, not the old one's. Failed conversion or publication drops staging files/directories and leaves previously published output intact.

Publication uses `persist_noclobber` when no existing destination was selected, even if overwriting was enabled. If a file appears after planning, the job fails safely; retrying replans the name. Existing destinations selected for replacement are identity-checked again, then replaced atomically. Batch publication is serialized so aliases missed by case folding are rechecked after preceding commits. Output directory identity is checked before staging and publication.

These pathname-based checks are not a capability sandbox: an attacker able to replace ancestor directories in the final check-to-rename interval can still race resolution. Existing-destination identity checking and replacement are not an OS-level compare-and-swap. Use trusted output directories; descriptor-relative publication for hostile directories remains follow-up hardening. File synchronization does not promise crash-durable directory entries on every filesystem, and forced termination may leave staging directories behind.

## Tests

Tests live in `src/converter.rs`, `src/output.rs`, `src/import.rs` (folder walking, links, limits, cancellation), `src/main.rs` (panic reporting, queue summary, Windows display paths), and `crates/file-id`:

- `image_to_every_target`: generates a 300×200 RGBA image, converts it to every image target, and reopens each result (AVIF output, which has no built-in decoder, is checked by its `ftypavif` brand only).
- `data_round_trips`: converts representative JSON rows to every data target and back, checking selected numeric/boolean values and accounting for the TOML `items` wrapper.
- Filesystem regression tests cover late destination creation, competing publishers, batch source protection, case aliases, hard links, destination/directory replacement, staging cleanup, symbolic links, and aliased parent directories.
- `media_via_ffmpeg`: generates a one-second video/audio fixture, converts every video target, then converts extracted WAV audio to every audio target.
- Backend regressions verify sentinel preservation on malformed data/media and unsupported JPEG dimensions, successful replacement, cross-format batches, and propagation of buffered JPEG write errors.

The media tests return early if FFmpeg is unavailable, so a passing `cargo test` alone does not prove media conversions ran. Set `CONVERTLY_REQUIRE_FFMPEG=1` to make them fail instead of skipping. When FFmpeg is available, its build must include the required encoders and `lavfi` test sources.

Each test owns a unique temporary directory that is cleaned up on completion. There are no automated UI tests, exhaustive malformed-input tests, or exhaustive data-fidelity checks. Platform behavior must be tested on the respective operating systems. On Windows, symlink tests print a skip diagnostic if Developer Mode/symlink privilege is unavailable; set `CONVERTLY_REQUIRE_SYMLINKS=1` to make that a failure.

## Continuous integration

`.github/workflows/ci.yml` runs on pushes to `master` and on pull requests:

- `cargo fmt --check` on Linux.
- `cargo clippy --locked --workspace --all-targets -- -D warnings` and `cargo test --locked --workspace` on Linux, Windows, and macOS with FFmpeg installed and both `CONVERTLY_REQUIRE_*` variables set, so platform-specific code is linted and media/symlink tests cannot skip silently. The macOS job also builds `Convertly.app` with `scripts/bundle-macos.sh` and verifies its signature.
- `cargo deny check` using [`deny.toml`](../deny.toml): RustSec advisories, license allowlist, crates.io-only sources. Each ignored advisory names its reason.

The application crate root declares `#![forbid(unsafe_code)]`; the only `unsafe` code is the documented Win32 call and Linux ioctl in `crates/file-id`.

## Extending the converter

For a new recognized input extension, update `detect` and, if needed, `normalize_ext`. For a new output format, update `Category::targets` and the relevant image/data conversion branch or FFmpeg preset. Ensure the decoder/encoder is actually available rather than merely exposing a new menu entry.

Add tests for conversion and expected losses or failure cases, then update [formats.md](formats.md), the [README](../README.md), and [CHANGELOG.md](../CHANGELOG.md). Keep display branding consistent with `main.rs` and package naming consistent with `Cargo.toml`.

Further reliability work includes descriptor-relative operations in hostile directories.
