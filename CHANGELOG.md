# Changelog

This changelog records the current implementation. `Cargo.toml` declares version `0.1.0`, but the repository has no release tags, so every change is listed under **Unreleased**.

## Unreleased

### Changed

- Marked `AUDIT.md` as a historical superseded record, added `build.rs` and `src/import.rs` to `docs/development.md`, and corrected the progress-bar count note in `docs/user-guide.md`.
- CI now runs `cargo clippy --locked --workspace --all-targets -- -D warnings` on Windows, macOS, and Linux instead of Linux only.
- Renamed the app from ConvertCraft to Convertly: Cargo package and executable `convertly`, `CONVERTLY_*` environment variables, macOS bundle, and all docs.
- README: tested Linux setup commands for Debian/Ubuntu, Fedora, Arch, openSUSE, and Alpine. The previous Debian/Ubuntu list lacked `libxcursor1`, `libxrandr2`, and `libxi6`, so the app failed to start on minimal Ubuntu 22.04 systems; it no longer lists unneeded `-dev` packages. Notes cover Fedora's and openSUSE's FFmpeg lacking H.264 and Alpine's dynamic-linking flag.
- README: CI, platform, and license badges, a screenshot of a finished batch, and separate Windows, macOS, and Linux setup sections.
- README: note that ConvertCraft is one of Pierruno's open-source desktop apps, linking to https://pierruno.dev/.
- README: Linux file pickers need an XDG desktop portal or `zenity`; without either, **Add files…** and **Add folder…** do nothing.
- README: OGG output needs Homebrew's `ffmpeg-full` on macOS, because the `ffmpeg` formula has no Vorbis encoder.
- Repository moved to https://github.com/PierrunoYT/ConvertCraft; Cargo metadata and README links point there.
- Renamed the Cargo package and executable from `transmute` to `convertcraft`.
- Replaced the logo with an orange-and-blue conversion-arrow mark, shared by the window icon, app header, empty queue, and README.
- Separated branding from queue controls and rewrote the README with setup, workflow, supported formats, and conversion limitations.
- Redesigned the interface with a light theme: white header with an ffmpeg status badge, an orange **Add files…** button and color-coded category chips for **Convert all**, a card-style queue with category icons and status badges, an **Output options** side panel, and a bottom bar with progress, **Clear finished**, **Clear all**, **Cancel**, and **Convert**.

### Added

- AVIF image input, decoded through FFmpeg (transparency is not kept).
- Animated WebP output from video.
- OGV (Theora/Vorbis) video output.
- WMV video output.
- FLV video output.
- MPEG-TS (`.ts`) video output.
- M4V video output.
- AC3 audio output, also as an audio-extraction target for video.
- WMA audio output, also as an audio-extraction target for video.
- AIFF audio output, also as an audio-extraction target for video.
- AAC (raw ADTS) audio output, also as an audio-extraction target for video.
- Video files can extract audio to FLAC, OGG, and Opus, not only MP3, WAV, and M4A.
- YUV4MPEG (`.y4m`) video input.
- RealMedia (`.rm`, `.rmvb`) video input.
- MXF video input.
- DV video input.
- OGV (Ogg video) input.
- 3GP/3G2 video input.
- MTS/M2TS (AVCHD, Blu-ray transport stream) video input.
- VOB (DVD video) input.
- M2V (raw MPEG-2 video) input.
- F4V video input.
- ASF video input.
- DivX (`.divx`, AVI container) video input.
- Sun AU (`.au`) audio input.
- TTA (True Audio) input.
- WavPack (`.wv`) audio input.
- CAF (Core Audio Format) input.
- MKA (Matroska audio) input.
- DTS audio input.
- E-AC3 (Dolby Digital Plus) audio input.
- AC3 (Dolby Digital) audio input.
- AIFC audio input.
- M4B audiobook input.
- OGA (Ogg audio) input.
- Sony Wave64 (`.w64`) audio input.
- MP2 audio input.
- AVIF image output via the pure-Rust rav1e encoder. The **JPEG quality** slider is now **JPEG/AVIF quality** and applies to both.
- DDS image input (main surface only).
- Farbfeld image input and output (16-bit RGBA).
- OpenEXR image input and output (32-bit float RGB or RGBA).
- Radiance HDR image input and output. Float images become 16-bit when saved as PNG and are clipped without tone mapping in 8- and 16-bit formats.
- `.jfif`, `.pam`, and `.apng` image inputs; APNG converts its first frame.
- PNM image output, written as PAM (`P7`) and keeping 16-bit depth.
- `scripts/bundle-macos.sh` builds a double-clickable `ConvertCraft.app` with the logo as its icon. On macOS, FFmpeg is also looked up in Homebrew's `/opt/homebrew/bin` and `/usr/local/bin`, so an app opened from Finder or the Dock finds a Homebrew FFmpeg despite launchd's minimal `PATH`.
- **Cancel** button for running batches; FFmpeg jobs stop immediately (#22, #23).
- CI workflow: rustfmt, Clippy with `-D warnings`, tests on Linux/Windows/macOS with FFmpeg, and `cargo deny check` with a committed `deny.toml` policy (#20).
- `#![forbid(unsafe_code)]` at the crate root.
- `CONVERTCRAFT_REQUIRE_FFMPEG` / `CONVERTCRAFT_REQUIRE_SYMLINKS` test switches that turn skipped media/symlink tests into failures.
- ConvertCraft desktop interface built with egui/eframe.
- GPL-3.0 license.
- Supplied logo embedded as the window icon and displayed in the README.
- Logo embedded as the Windows executable icon (Explorer, taskbar, shortcuts) via `build.rs`.
- EXIF orientation is applied when converting images, so rotated phone photos come out upright.
- JPG output composites transparent pixels over white instead of exposing the hidden (often black) color underneath.
- Image outputs keep the input's channel layout (no alpha added to opaque images), and TIFF keeps 16-bit depth.
- **Shrink images to fit** option: scales images down to a maximum width and height, keeping the aspect ratio.
- ICO output contains 48, 32, and 16 pixel versions alongside the largest size.
- File selection, recursive folder import, drag-and-drop, and duplicate-path filtering.
- Image conversion to PNG, JPG, WebP, BMP, GIF, TIFF, ICO, TGA, and QOI, including JPEG quality control and ICO resizing.
- JSON, YAML, TOML, and CSV conversion, including CSV scalar inference and TOML wrapping for non-object roots.
- FFmpeg-backed audio/video conversion, video-to-GIF conversion, and audio extraction from video.
- Per-file and category-wide output format selection.
- Output beside sources or in a selected folder, optional overwriting, and batch output-path reservation with numbered collision suffixes.
- Background conversion with up to four workers, per-file errors, and completed-job progress.
- Completed-file reveal through Explorer, Finder, or `xdg-open`.
- Tests for image targets, structured data round trips, output-path collisions, and FFmpeg media conversions.
- README and user, format, and development documentation.

### Fixed

- After a cancelled or interrupted batch, the footer counts the rows marked `cancelled` (or `conversion did not finish`) as finished, so it reads "N of N files" like the queue.
- Queue rows no longer jump while scrolling: the virtualized list now measures rows with the same 4-point spacing it draws them with.
- TOML output and CSV cells with nested values are now charged to the data memory limit before they are built in memory, instead of only being capped at 1 GiB once written.
- Large queues repaint faster: the toolbar and bottom bar share one pass over the queue per frame instead of a scan per control (with no per-row string allocation for the AVIF check), and import events are handled in batches of 2,048 per frame.
- Folder import counts entries while reading each folder, so a folder with more entries than the 500,000 limit is no longer listed and sorted in full first, and sends events through a bounded channel instead of an unbounded one.
- Editing a source after pressing **Convert** is now detected on Windows (via the last write time) and for edits made before a row is planned (identities are captured when the batch starts). Sources read by FFmpeg (audio, video, AVIF) are checked again after conversion, before the output is published.
- **Cancel** now also interrupts batch planning (protecting queued sources and probing output names), so a large queue on a slow share no longer stays locked until planning finishes.
- The 5-minute FFmpeg stall timeout now requires advancing frames, output time, or output size; a job that keeps printing the same progress values is stopped instead of running forever. The GIF palette pass and animated WebP output, which report nothing until they end, are exempt so long videos are not stopped by mistake.
- On Unix, cancelling an FFmpeg job now also stops processes FFmpeg started (FFmpeg runs in its own process group), so a wrapper script can no longer leave the encoder running and the worker blocked. An error while waiting for FFmpeg now also stops it and cleans up.
- A hanging `ffmpeg` on `PATH` no longer leaves the header at **checking ffmpeg…** and **Convert** disabled: each `-version` probe is stopped after 10 seconds and the search moves on to the next candidate.
- Shrinking images with transparency (including ICO's smaller sizes) no longer leaves dark or colored halos at transparent edges: resizing now uses premultiplied alpha.
- TOML dates and times now convert to their RFC 3339 text (`2026-12-18`) instead of an object holding the `toml` library's private `$__toml_private_datetime` key.
- JSON integers beyond the 64-bit range now fail the conversion instead of being silently rounded through floating point.
- TOML `nan` and `inf` values now fail the conversion with a clear error instead of silently becoming null.
- CSV output fails with a clear error when **Safe CSV for spreadsheets** would turn two keys into the same header (such as `=total` and `'=total`), instead of writing duplicate columns that cannot be read back.
- Grayscale images with transparency converted to BMP keep their alpha channel (written as RGBA); they were written as opaque grayscale.
- Structured-data memory limits now match real allocations: objects and CSV rows are charged for their map storage, the TOML parser's own document is charged (about 96 bytes per input byte), CSV records with more than 16,384 fields are rejected before the `csv` reader stores them, and all data jobs share one 1.5 GiB budget instead of 768 MiB each.
- Video-to-GIF conversion now runs palette generation and palette use as two FFmpeg passes. The single-pass filter graph buffered every frame until the palette was ready, so memory grew with video length (about 1 GiB for a two-minute 640×480 clip; two passes peak near 110 MiB).
- AVIF inputs are now checked against the 100-megapixel limit from their declared dimensions before FFmpeg decodes them, FFmpeg gets `-max_pixels`, and the decode takes its share of the shared image memory budget, so large or concurrent AVIF jobs cannot exhaust memory.
- Media conversions no longer publish empty, header-only, or heavily damaged output as successful: FFmpeg now fails when more than 10% of frames fail to decode or an output stream receives nothing, and the backend also rejects empty staged files. An existing destination is left untouched.
- On Unix the `.convertly-*` staging directory is now created owner-only (0700), as documented; it previously got 0777 minus the umask (usually 0755), so other local users could read partial output in a shared folder.
- Retrying failed rows no longer replaces the output of a completed row in the same queue when overwriting is enabled; completed outputs are protected by name and file identity like sources.
- Reap spawned `open` / `xdg-open` child processes on a background thread on Unix so revealing converted files does not accumulate zombie processes.
- Starting a new import clears any previous "import stopped" limit banner so it does not persist across subsequent clean imports.
- Completed rows now disable their target dropdown and are skipped by **Convert all**, so a finished row's displayed target always matches its converted output.
- **Convert** no longer waits for the startup FFmpeg check when the pending queue contains only pure-Rust image and data jobs.
- The drag-and-drop overlay is no longer shown while an import or conversion batch is running and drops are ignored.
- Virtualized the file queue table with `ScrollArea::show_rows` (with a fixed header and truncated long names) so large batches stay responsive.
- Folder import now bounds total visited entries (500,000) so scanning huge non-media trees cannot flood the UI channel, and checks cancellation while reading directory entries.
- Image jobs now honor cancellation while waiting for the memory budget and between decode, resize, and encode; JPEG flattening avoids per-pixel dynamic dispatch and redundant copies, and opaque grayscale AVIF output encodes RGB without an extra alpha plane.
- Structured-data inputs now strip a leading UTF-8 BOM (such as Excel-exported CSVs) instead of failing to parse or prefixing the first column name with `\u{feff}`.
- `run_ffmpeg` now joins its stdout/stderr reader threads on cancel or timeout and reads progress stdout as raw bytes instead of UTF-8 lines.
- H.264 video targets (`mp4`, `mov`, `m4v`, `mkv`, `ts`, `flv`) now pad odd widths/heights by 1 pixel so `yuv420p` encoding succeeds on odd-dimension inputs, and `mkv` now uses `yuv420p` and `medium` preset like the other H.264 targets.
- FFmpeg lookup now continues searching later `PATH` entries (and macOS Homebrew fallbacks) if an earlier `ffmpeg` file is non-executable or fails `-version`.
- `convertly-file-id` on Windows now requires `AsHandle` instead of `AsRawHandle` to enforce Rust I/O safety, and adds a Linux `generation()` unit test.
- Protected batch source identities now match by volume and file ID without Unix `ctime`, so `ctime` bumps (such as creating a hard link or changing permissions) cannot drop a source from hard-link protection.
- Updated `serde_json` (1.0.157), `url` (2.5.9), `serde`/`serde_core`/`serde_derive` (1.0.230), and `pin-project-lite` (0.2.19) in `Cargo.lock` to resolve RustSec advisories and yanked crates flagged by `cargo deny check`.
- The footer no longer keeps showing the previous batch's "N of M files" after files are added, removed, or cleared; it returns to the queue size.
- CSV output writes one row per item when the root is an object with a single key holding an array of objects, so TOML `[[items]]` tables (including ConvertCraft's own TOML output) no longer collapse into one JSON cell.
- Output planning runs on a background thread, so a slow network share or an output folder crowded with numbered names no longer freezes the window (#24).
- Windows file identity uses the 128-bit file ID (`FILE_ID_INFO`) instead of the 64-bit index, which is not unique on ReFS; volumes that cannot report it get an unknown identity and existing files there are never replaced (#26).
- Upgraded eframe to 0.37, which drops the `quick-xml 0.30` advisories (RUSTSEC-2026-0194/-0195) and the unmaintained `paste` and `ttf-parser`, and replaced `serde_yaml`/`unsafe-libyaml` with the maintained pure-Rust `serde-saphyr` (#20).
- A panic during a conversion fails only that row, and rows left unfinished by exiting workers are marked failed instead of staying "Converting…" forever. Closing the window stops FFmpeg and waits briefly for workers to clean up their staging files (#22).
- FFmpeg runs with a demuxer whitelist (no HLS/ffconcat playlists), `-protocol_whitelist file`, and `-nostdin`; a job with no progress for 5 minutes is stopped; stderr capture is capped at 64 KiB (#23).
- FFmpeg is located only in absolute `PATH` entries, and Explorer is launched by absolute path, so executables placed next to ConvertCraft are not run (#19).
- Output paths are shown and passed to Explorer without the `\\?\` prefix, and the Explorer argument is quoted so names containing commas select the right file (#25).
- The FFmpeg availability check runs on a background thread instead of blocking startup (#24).
- Batches no longer keep two open handles per queued job: source and destination identities are stored as keys, so large batches no longer run into the Unix open-file limit (#17).
- A missing, unreadable, or non-regular source fails only its own row instead of the whole batch; completed rows whose sources were deleted no longer block new conversions (#16).
- On Linux and macOS, converted files get ordinary permissions (0666 minus the umask, usually 0644) instead of owner-only 0600, so other users and services can read them.
- Updated the yanked `async-executor` 1.14.0 and `clipboard-win` 5.4.1 to 1.14.1 and 5.4.3, so `cargo deny check` passes again.
- On Linux, a source or existing destination deleted and recreated right after planning is now detected. ext4 reuses the inode number and, on kernels without fine-grained timestamps (such as Linux 6.1), often the change time, so the file key now includes the inode generation. The two identity tests failed about half the time on such kernels.
- File systems that report no file ID are detected, and overwrite then uses a numbered name instead of replacing a file it cannot re-identify (#26).
- Sources are opened once and re-identified before conversion, so a file or FIFO swapped in after planning is rejected instead of converted or blocking a worker (#27).
- Images over 100 megapixels are rejected before decoding, and concurrent image jobs share a 1.5 GiB memory budget; a 260 KB PNG could previously drive one conversion to 1.35 GB of memory and a 1 GiB output (#14).
- Only the advertised image input formats are decoded. The `image` crate is built without its EXR, HDR, DDS, farbfeld, and AVIF support, and files sniffed as other formats are rejected (#21).
- Data conversion is bounded: 64 MiB input limit, a 768 MiB estimated memory budget enforced while parsing (stops YAML alias and wide-CSV-header expansion), output streamed to disk with a 1 GiB limit, and at most 16,384 CSV columns. The CSV header union is no longer quadratic (#13).
- CSV output neutralizes spreadsheet formulas by default (**Safe CSV for spreadsheets** option) (#15).
- Duplicate JSON/YAML keys and CSV headers are rejected instead of silently keeping the last value; CSV integers with leading zeros or beyond 64 bits stay exact text instead of becoming rounded numbers (#28).
- Folder import no longer follows links inside folders, runs on a background thread with a Cancel button, and is bounded by depth, file, and folder limits; a folder with links back to itself used to hang the app (#18).
- Import errors (unreadable folders or entries, special files) are now shown in the top bar instead of being silently dropped (#29).
- Enforce no-clobber when publishing new outputs, including files created after planning and case-only name collisions.
- Preserve existing destinations when image/data encoding or FFmpeg fails; publish successful conversions from owned staging files.
- Protect all queued source paths and file identities from overwrite-enabled batch outputs.
- Report JPEG buffered-write failures before marking a job successful.
- Isolate conversion test fixtures in unique temporary directories and surface output-directory creation errors.

### Known limitations

- No persistent settings, saved queue, or conversion command-line interface.
- Media conversions require an external FFmpeg installation with the required codecs.
- Image conversion uses a single decoded image rather than preserving animation.
- Structured data conversion does not preserve comments, formatting, or every source-format type.
- Output publication is pathname-based; hostile ancestor-directory replacement in the final check-to-rename interval is not fully isolated.
- **Cancel** stops FFmpeg jobs immediately, but image and data jobs already running finish first.
