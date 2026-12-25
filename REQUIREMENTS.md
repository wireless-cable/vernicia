# vernicia — Requirements Specification

vernicia is a photo and video organizer for Linux. It keeps a library folder of originals. It finds each item fast in a
database. It shows the items in a grid, on a map and in event stories. It never changes an original file.

| | |
|---|---|
| **Language** | Rust (see REQ-ARC-001) |
| **Licence** | GPL-3.0-or-later |
| **Repository** | `github.com/wireless-cable/vernicia` (REQ-PKG-010) |
| **Platforms** | Linux 6.12 or later, with Landlock turned on (Landlock ABI 6, owner decision). Windows is not planned. The core stays portable. |
| **Keywords** | MUST / MUST NOT / SHOULD / MAY per RFC 2119 |

## Contents

<!-- TOC -->
- [1. How to read this document](#1-how-to-read-this-document)
  - [1.1 Requirement format](#11-requirement-format)
  - [1.2 Areas](#12-areas)
- [2. Product goal](#2-product-goal)
  - [2.1 Scope of the first release](#21-scope-of-the-first-release)
  - [2.2 Non-goals of the first release](#22-non-goals-of-the-first-release)
- [3. Architecture and platform](#3-architecture-and-platform)
  - [3.1 Platform and licence](#31-platform-and-licence)
  - [3.2 Sandbox and trust boundaries](#32-sandbox-and-trust-boundaries)
  - [3.3 Network](#33-network)
  - [3.4 Background work](#34-background-work)
  - [3.5 GPU](#35-gpu)
- [4. Library, database and originals](#4-library-database-and-originals)
  - [4.1 Library folder and database](#41-library-folder-and-database)
  - [4.2 Albums](#42-albums)
  - [4.3 Sidecar and history](#43-sidecar-and-history)
  - [4.4 Originals are never changed](#44-originals-are-never-changed)
  - [4.5 Version stack](#45-version-stack)
- [5. Import](#5-import)
  - [5.1 Sources](#51-sources)
  - [5.2 Move without loss](#52-move-without-loss)
  - [5.3 Shotwell](#53-shotwell)
  - [5.4 Phone and camera](#54-phone-and-camera)
  - [5.5 Progress](#55-progress)
- [6. Formats and decoding](#6-formats-and-decoding)
  - [6.1 Photo formats](#61-photo-formats)
  - [6.2 RAW and DNG](#62-raw-and-dng)
  - [6.3 HEIC and video](#63-heic-and-video)
- [7. Grid, viewer and thumbnails](#7-grid-viewer-and-thumbnails)
  - [7.1 Grid](#71-grid)
  - [7.2 Thumbnails](#72-thumbnails)
  - [7.3 Viewer](#73-viewer)
  - [7.4 Zoom](#74-zoom)
- [8. External editors](#8-external-editors)
  - [8.1 Open and round trip](#81-open-and-round-trip)
- [9. Map](#9-map)
  - [9.1 Map view](#91-map-view)
  - [9.2 Tiles](#92-tiles)
- [10. Search](#10-search)
  - [10.1 Search and filter](#101-search-and-filter)
  - [10.2 Place](#102-place)
  - [10.3 Semantic search](#103-semantic-search)
- [11. Faces and people](#11-faces-and-people)
  - [11.1 Faces](#111-faces)
- [12. Events and stories](#12-events-and-stories)
  - [12.1 Events](#121-events)
  - [12.2 Trips](#122-trips)
  - [12.3 Stories](#123-stories)
- [13. Classification](#13-classification)
  - [13.1 Content classes](#131-content-classes)
  - [13.2 Not a photo](#132-not-a-photo)
  - [13.3 Tags and corrections](#133-tags-and-corrections)
  - [13.4 Tests with the sample set](#134-tests-with-the-sample-set)
- [14. Local AI models](#14-local-ai-models)
  - [14.1 Models](#141-models)
  - [14.2 Download](#142-download)
- [15. Settings](#15-settings)
  - [15.1 Settings](#151-settings)
- [16. User interface](#16-user-interface)
  - [16.1 Windows](#161-windows)
- [17. Performance](#17-performance)
  - [17.1 Reference library](#171-reference-library)
- [18. Languages](#18-languages)
  - [18.1 Translation](#181-translation)
- [19. Packaging](#19-packaging)
  - [19.1 Build](#191-build)
  - [19.2 Public repository](#192-public-repository)
- [20. Test strategy](#20-test-strategy)
  - [20.1 Tiers and gate](#201-tiers-and-gate)
  - [20.2 Devices](#202-devices)
  - [20.3 Test data](#203-test-data)
- [21. Locked pictures](#21-locked-pictures)
  - [21.1 Lock and unlock](#211-lock-and-unlock)
  - [21.2 Passwords](#212-passwords)
  - [21.3 Locked view](#213-locked-view)
  - [21.4 Backups of the database](#214-backups-of-the-database)
  - [21.5 Protection and its limits](#215-protection-and-its-limits)
<!-- /TOC -->

## 1. How to read this document

### 1.1 Requirement format

Each requirement has a stable identifier `REQ-<AREA>-<NNN>`. An identifier is never reused or renumbered.
Section numbers can change. Requirement identifiers do not change.

> **REQ-XXX-000 (MUST)** — Short title.
> **Requirement:** what vernicia must do.
> **Acceptance:** the observable criteria that decide pass or fail.
> **Tests:** the test identifiers. A test that does not exist yet has the prefix `(planned)`.

Every MUST and MUST NOT has an Acceptance line. A block can also have a `**Rationale:**` line.

Numbers come in blocks of ten for each sub-topic. A withdrawn requirement keeps its number and gets the mark
`withdrawn`, with the reason.

Test identifiers:

| Form | Meaning |
|---|---|
| `UT-<AREA>-<NNN>` | Unit test, no network |
| `IT-<AREA>-<NNN>` | Integration test against fakes on the same machine |
| `DT-<AREA>-<NNN>` | Device test on a real device. Each run needs the owner's approval. |
| `MV-<AREA>-<NNN>` | Manual check, with the date and the person who did it |

### 1.2 Areas

| Prefix | Area |
|---|---|
| `ARC` | Architecture and platform |
| `LIB` | Library folder, database, version stack, originals |
| `IMP` | Import: drag and drop, folder, Shotwell, camera and phone |
| `MED` | Formats and decoding: photo, RAW, DNG, HEIC, video |
| `VIEW` | Grid, viewer, thumbnails |
| `EDT` | External editors and round trip |
| `MAP` | Map |
| `SRC` | Search |
| `PPL` | Faces and people |
| `EVT` | Events and stories |
| `CLS` | Classification of items |
| `AI` | Local models and their download |
| `SET` | Settings |
| `UI` | Windows and accessibility basics |
| `PERF` | Performance at 500,000 photos |
| `L10N` | Languages |
| `PKG` | Packaging |
| `TST` | Test strategy |
| `VLT` | Locked pictures (approved, the store is built) |


## 2. Product goal

vernicia lets one person keep a very large collection of photos and videos on a Linux desktop. The person can import, find, view, map and group the items. The person can also edit them in other programs. The first goal is to replace Shotwell for the owner, for a library of up to 500,000 photos. The second goal is that vernicia never damages or loses an original file.


### 2.1 Scope of the first release

Release 1 has these functions:

- A library folder with a database, and a version stack for each photo (LIB).
- Import by drag and drop, from a folder, from a Shotwell library, and from a phone or camera over USB (IMP).
- Photo, RAW, DNG, HEIC and video files (MED), including the Expert RAW DNG files of the Samsung Galaxy S23 Ultra.
- A thumbnail grid and a viewer (VIEW).
- Edit in external programs, with a round trip (EDT).
- A map (MAP), a search with place, albums and free text (SRC), faces and people (PPL), events, trips and stories (EVT).
- Classification of each item, for example camera photo or screenshot (CLS).
- Local AI models, only after the owner agrees to a download (AI).
- English and a second UI language (L10N).
- Planned with VLT: locked pictures in an encrypted store with a password (VLT).


### 2.2 Non-goals of the first release

Release 1 does not have these functions:

- Cloud services: Google Photos, Google Drive, OneDrive, Nextcloud, Proton Drive, iCloud Photos. A later release can add them. Each one is a new trust boundary.
- Windows. The core code stays portable. The project makes no Windows build.
- Story editing, story export and slideshow. A story is only a view in release 1.
- Editing of pixels in vernicia. Other programs do the editing.
- Writing to a phone or camera, or deleting files on it.


## 3. Architecture and platform


### 3.1 Platform and licence

> **REQ-ARC-001 (MUST)** — Language and toolkit.
> **Requirement:** The application MUST be written in Rust. The UI MUST use GTK 4 and libadwaita.
> **Acceptance:** `cargo build --workspace` exits 0. The UI crate depends on the crates `gtk4` and `libadwaita`.
> **Tests:** UT-ARC-001: `check_finds_the_toolkit_in_the_app` (crates/vernicia-viewmodel/tests/deps.rs). The gate runs `cargo build --workspace`.

> **REQ-ARC-002 (MUST)** — Licence.
> **Requirement:** The source MUST use the licence GPL-3.0-or-later. Each dependency MUST have a licence that GPL-3.0-or-later can include.
> **Acceptance:** `cargo deny check licenses` exits 0.
> **Tests:** UT-ARC-002: the gate command `cargo deny check licenses` (DEVELOPING.md, section *Checks*).

> **REQ-ARC-003 (MUST)** — Portable core.
> **Requirement:** The core crates (library, database, import, decode, search) MUST NOT depend on GTK or on a Linux-only API. Only the UI crate and a named platform crate can do so.
> **Acceptance:** `cargo tree -p <core crate>` shows no `gtk4`, `libadwaita` or `libshumate` crate for each core crate.
> **Tests:** UT-ARC-003: `core_crates_have_no_toolkit_dependency` (crates/vernicia-viewmodel/tests/deps.rs)


### 3.2 Sandbox and trust boundaries

> **REQ-ARC-010 (MUST)** — Sandboxed decoder.
> **Requirement:** vernicia MUST decode the content of photo, RAW and video files in a helper process. The helper MUST have no network access. The helper MUST NOT write outside its own output channel.
> **Acceptance:** A test starts the helper in a network namespace with no route. A connect call fails. A write call to a path outside the output channel fails.
> **Tests:** IT-ARC-010: `it_arc_010_connect`, `it_arc_010_open_write`, `it_arc_010_execve`, `it_arc_010_file_write`, `it_arc_010_hello_layers` (crates/vernicia-platform/tests/platform.rs). With the real helper (crates/vernicia-helper/tests/helper.rs, feature `it`): `it_arc_010_connect`, `it_arc_010_write_path`, `it_arc_010_write_fd`

> **REQ-ARC-011 (MUST)** — Helper crash.
> **Requirement:** When the helper crashes or does not answer before the deadline, the main process MUST stay alive. It MUST mark the file as failed. It MUST go on with the next file. The deadline of a request is 30 seconds. The deadline of a decode MUST grow with the pixel count of the image, from 30 seconds to at most 120 seconds.
> **Acceptance:** A crafted file that crashes the helper gives a failed mark on that file. The main process keeps running. The next file decodes.
> **Tests:** IT-ARC-011: `it_arc_011_deadline_kill`, `it_arc_011_closed_socket` (crates/vernicia-platform/tests/platform.rs). With the real helper (crates/vernicia-helper/tests/helper.rs, feature `it`): `it_arc_011_hang`, `it_arc_011_hang_signal`, `it_arc_011_crash`, `stop_with_inflight_stderr_fd`, `a_signal_to_the_helper_is_no_crash`, `a_helper_that_signals_itself_is_a_crash`, `a_signal_keeps_the_backoff`, `a_stop_ends_the_request_that_runs`, `a_helper_that_hangs_ends_with_the_app`, `a_helper_outlives_the_thread_that_started_it`. After a panic: `a_panic_of_a_start_does_not_stop_the_next_start` (crates/vernicia-platform/src/channel.rs), `a_panic_of_a_job_clears_its_stop` (crates/vernicia-platform/src/helper.rs). The deadline of a decode: `the_decode_deadline_grows_with_the_pixels` (crates/vernicia-platform/src/helper.rs), `the_deadline_of_a_decode_grows` (crates/vernicia-helper/tests/helper.rs)

> **REQ-ARC-012 (MUST)** — Untrusted input.
> **Requirement:** vernicia MUST treat these inputs as hostile. The inputs are file content (B1) and network data (B2). They are also USB devices (B3) and files that an editor writes back (B4). They are also a Shotwell database (B5) and data that other programs drop on vernicia (B6). They are also the files in the library that other programs write, for example sidecars (B7). Planned with VLT: the files of the store of locked pictures are hostile too (B9, VLT-040).
> **Acceptance:** For each boundary from B1 to B7, a test sends a crafted input. vernicia does not crash, does not write outside the library, and shows an error for the input.
> **Tests:** (planned) IT-ARC-012


### 3.3 Network

> **REQ-ARC-020 (MUST)** — Network use.
> **Requirement:** By default, vernicia MUST open network connections only to the configured tile server, and only for map tiles within MAP-011 to MAP-013. vernicia MUST NOT open any other connection. The download of an AI model MUST wait until the owner agrees (AI-010). The owner MUST be able to turn map tiles off in the settings. With tiles off, no request goes out.
> **Acceptance:** A test run with default settings and a local logging server sees only tile requests. These requests start after the map page opens. With the tile setting off, the server sees no request. The server sees no model request before the owner agrees.
> **Tests:** (planned) IT-ARC-020
> **Rationale:** The owner decided that the OpenStreetMap standard tile server is the default.
> **REQ-ARC-021 (MUST NOT)** — No upload.
> **Requirement:** vernicia MUST NOT send a photo, a video, a thumbnail, a face or its metadata to any other computer.
> **Acceptance:** The two network uses of ARC-020 send only tile requests and model download requests. A test with a local logging server finds no photo data in any request.
> **Tests:** (planned) IT-ARC-021

### 3.4 Background work

> **REQ-ARC-030 (MUST)** — One worker limit.
> **Requirement:** All background image work together MUST use at most N busy workers, with N = max(1, floor(logical CPUs / 4)). This covers import decode and hashing, thumbnails of items that are not on the screen, stored previews, preload and AI. One shared pool applies the limit. Foreground work for what the owner looks at now is outside this limit. It is the open of a photo, the zoom tiles and the decode of cached thumbnails during a scroll. It MUST use at most 3 helpers (see ARCHITECTURE.md, section *Worker pool*). It is not a limit for each job. A worker is a helper process or a thread of the main process. A helper counts as one worker, also when its decoder uses more than one thread. The count of logical CPUs comes from the CPU limit of the process (affinity and cgroup). Planned with VLT: the tries of a password on the slot files are foreground work and are not in these limits (VLT-011).
> **Acceptance:** A test runs import, thumbnail, preview and preload jobs at the same time. It samples the busy workers every 100 milliseconds. With 8 logical CPUs (a machine or a cgroup), the count is never above 2. With 3 CPUs it is never above 1. With 16 CPUs it is never above 4. During the same run, the foreground helpers are never more than 3.
> **Tests:** IT-ARC-030: `busy_workers_never_exceed_n_for_3_8_16_cpus`, `busy_workers_never_exceed_n_for_the_real_cpu_count` (crates/vernicia-core/tests/pool.rs)
> **Rationale:** The limit leaves most of the CPU to the owner's other work.

### 3.5 GPU

> **REQ-ARC-040 (SHOULD)** — Use the GPU.
> **Requirement:** vernicia SHOULD use the GPU when one is available. It SHOULD use it for image scaling, for drawing to the screen (GTK and GSK rendering) and for local AI models.
> **Acceptance:** A device test on the owner's machine runs the scaling of 100 fixture images and one AI run. The driver counters show GPU work for each. The start log has one line that names the backend for each function.
> **Tests:** (planned) DT-ARC-040

> **REQ-ARC-041 (MUST)** — Same result on the CPU.
> **Requirement:** Each function MUST work on the CPU alone. The result MUST be the same as with the GPU, within the limits of the test. For image scaling, the mean absolute difference is less than 0.5 percent of the full range. For AI models, the class of at least 99 percent of the fixture items is the same.
> **Acceptance:** An integration test runs each function with the GPU off. It compares the results with a stored reference from a GPU run. The results are within the limits.
> **Tests:** (planned) IT-ARC-041, DT-ARC-041
> **Rationale:** AI-002 stays: each AI function works on the CPU.

> **REQ-ARC-042 (MUST)** — GPU failure falls back to the CPU.
> **Requirement:** When the GPU fails, vernicia MUST fall back to the CPU. A failure is no driver, no memory or a lost device. vernicia MUST NOT crash and MUST NOT lose work. vernicia MUST write one log line for each failure.
> **Acceptance:** A test with a fake GPU backend fails at the start and in the middle of a job. The job ends with the right result on the CPU. The process keeps running. The log has one line for each failure.
> **Tests:** (planned) IT-ARC-042

> **REQ-ARC-043 (MUST)** — GPU work has limits.
> **Requirement:** GPU work MUST count against the worker limit of ARC-030. GPU work MUST NOT make the scroll miss the frame limits of PERF-001.
> **Acceptance:** A device test scrolls the reference library while GPU scaling and AI work run. The busy workers stay within ARC-030. The frame times meet PERF-001.
> **Tests:** (planned) DT-ARC-043


## 4. Library, database and originals


### 4.1 Library folder and database

> **REQ-LIB-001 (MUST)** — Library folder.
> **Requirement:** vernicia MUST keep all imported originals in one library folder. The owner chooses the folder at first start. The default is `~/Pictures/vernicia`. The owner can select a library folder that has photos in dated folders and no `.vernicia` folder, or an empty one. Then vernicia MUST add these photos at once, with no question. vernicia MUST NOT copy, move or change the files. It MUST show the progress, a cancel and a report. Planned with VLT: a locked picture is in the library folder too, but only as an encrypted file in `.vernicia/vault` (VLT-001).
> **Acceptance:** At first start the dialog proposes `~/Pictures/vernicia` and accepts another folder. The folder can be empty or can hold a dated tree (IMP-050). After an import, each original is a file below the chosen folder. A test selects a folder with a dated tree. No dialog asks. The progress and the report show, and the database has one record for each supported file of the tree. The hash of each file stays the same, also after a cancel and after a kill at each step. In control runs, the folder is empty, or its dated folders have only a text file or a PDF file. No report shows, also not at the next start.
> **Tests:** IT-LIB-001: `the_first_start_proposes_the_default_folder`, `the_keyboard_chooses_a_folder_imports_and_views` (crates/vernicia/tests/ui.rs), `start_with_and_without_a_saved_folder` (crates/vernicia-viewmodel/src/library.rs). The dated tree: `adopt_in_place`, `a_new_library_in_a_dated_folder_needs_an_adopt`, `a_new_library_with_an_unreadable_dated_folder_tells_it`, `a_crash_in_the_first_adopt_gives_the_offer` (crates/vernicia-core/tests/import.rs), `a_stop_in_the_first_write_of_a_database_is_no_dead_end` (crates/vernicia-core/tests/db.rs), `the_look_at_a_new_library_agrees_with_the_probe` (crates/vernicia-helper/tests/formats.rs), `the_first_open_of_a_dated_folder_asks_for_the_adopt` (crates/vernicia-viewmodel/tests/library.rs), `a_cancel_keeps_the_adopt_of_a_new_library` (crates/vernicia-viewmodel/src/import.rs), `the_first_start_adds_the_photos_in_dated_folders` (crates/vernicia/tests/ui.rs). (planned) MV-LIB-001
> **Rationale:** This value is a default.

> **REQ-LIB-002 (MUST)** — Library layout.
> **Requirement:** vernicia MUST store each original that it imports in a folder `YYYY/MM/DD` that comes from its capture date. When the capture date is not known, vernicia MUST use the folder `undated`. A file that vernicia adopts in place (IMP-050) stays where it is.
> **Acceptance:** After import of a fixture with known capture dates, each file is in the folder for its day. A fixture with no date is in `undated`.
> **Tests:** IT-LIB-002: `copy_imports_a_tree` (crates/vernicia-core/tests/import.rs)
> **Rationale:** The owner decided the layout `YYYY/MM/DD`.

> **REQ-LIB-003 (MUST)** — Database.
> **Requirement:** vernicia MUST keep the metadata in one SQLite database in the library folder. The database MUST NOT hold the only copy of any original. Planned with VLT: the metadata of a locked picture is in the store and not in the database (VLT-002).
> **Acceptance:** If a test deletes the database file, all original files are still in the library folder. No original changes.
> **Tests:** IT-LIB-003: `a_deleted_database_loses_no_original` (crates/vernicia-core/tests/import.rs). After the delete, the next open refuses the library as lost (LIB-048) and changes no file. The test moves `.vernicia` away. Then the folder opens as a new library, and an adopt in place records each file.
> **Rationale:** This value is a default.

> **REQ-LIB-048 (MUST)** — Lost or damaged database (M1).
> **Requirement:** When the database of a library is lost, vernicia MUST show a message. vernicia MUST offer to make the database again from the files in the library folder. vernicia MUST NOT delete the old `.vernicia` folder. The photos in the trash of the old folder stay there. vernicia MUST tell the user where they are. Ratings, tags, titles and events that were only in the database are lost. The new database follows the rules of adopt in place (IMP-050), also for the folder `undated`. The same offer MUST come for a damaged database: the file exists, but SQLite cannot read it correctly. vernicia MUST put the damaged file aside in `.vernicia` and MUST NOT delete it. The message MUST first say what is lost and that a copy of `vernicia.db` is better. Planned with VLT: the store of locked pictures stays as it is, and its passwords still work.
> **Acceptance:** A test makes a library with photos, a rating, a tag, a title and a photo in the trash. The test deletes the database file and starts vernicia. vernicia shows the message and the offer. When the test accepts the offer, the new database has one record for each supported file of the folder. The rating, the tag and the title are not in it. The old `.vernicia` folder still exists, and the file in its trash has the same hash and path as before. The message names the folder of the trash. No original changes (LIB-010). In a control run, the test declines the offer. The folder and the files stay the same, and vernicia makes no database. A second test damages the database file. The offer comes with the message for a damaged database. After the test accepts it, the damaged file is in `.vernicia` with the same hash, and the new database has one record for each supported file. In control runs, the database is locked, cannot be read, comes from a newer version or is a SQLite database of another program. In one more control run, the drive gives a read error for a good database. No offer comes, and no file moves.
> **Tests:** IT-LIB-048: `only_a_missing_database_is_lost`, `only_a_damaged_file_is_set_aside`, `an_open_removes_the_copy_of_a_killed_check`, `a_planted_journal_does_not_drop_the_rows_of_the_wal`, `backup_needs_free_space` (crates/vernicia-core/tests/db.rs), `only_damage_is_corrupt`, `a_failed_read_is_no_damage`, `two_checks_at_once_give_the_same_verdict`, `a_file_that_changed_after_the_check_goes_back`, `a_migration_next_to_the_check_gives_no_error` (crates/vernicia-core/src/db.rs), `a_lost_database_is_made_again`, `a_damaged_database_is_made_again`, `a_damaged_database_replaces_no_older_one`, `a_rebuild_that_did_not_end_gives_the_offer_again`, `an_unreadable_folder_keeps_the_rebuild_open`, `an_unreadable_folder_outside_the_layout_ends_the_rebuild`, `a_rebuild_with_no_photo_ends`, `a_rebuild_with_each_file_recorded_ends`, `a_rebuild_with_a_changed_file_ends`, `a_photo_with_no_answer_keeps_the_rebuild_open`, `a_rebuild_needs_the_library_alone`, `a_rebuild_makes_no_library_in_another_folder`, `a_crash_in_the_rebuild_gives_the_offer_again` (crates/vernicia-core/tests/import.rs), `only_a_lost_database_gives_the_offer`, `a_damaged_database_gives_the_offer`, `the_restore_text_names_the_old_files` (crates/vernicia-viewmodel/tests/library.rs), `a_lost_database_is_offered_again`, `a_damaged_database_is_offered_again`, `a_rebuild_opens_without_an_unreadable_folder` (crates/vernicia/tests/ui.rs).
> **Rationale:** The owner decided this. The metadata in the database has no other copy until the backup of LIB-049 exists.

> **REQ-LIB-049 (MUST)** — Backup of the database (M2).
> **Requirement:** vernicia MUST make one backup of the database each day. The last 7 backups stay. When the database is lost or damaged (LIB-048), vernicia MUST offer the newest backup first. Planned with VLT: after the clean ended, the backups do not hold locked pictures (VLT-030). After a restore, these pictures are still in the store.
> **Acceptance:** A test runs vernicia on 9 different days. After the last day, 7 backups exist, and they are the newest 7. A test deletes the database and starts vernicia. The offer names the newest backup first. When the test accepts it, the database has the data of that backup, and a rating that the backup holds is back. A second test damages the database, and the offer names the newest backup first too. In a control run, no backup exists, and vernicia offers to make the database again from the files (LIB-048).
> **Tests:** (planned) IT-LIB-049
> **Rationale:** The owner decided this.

> **REQ-LIB-004 (MUST)** — Schema versions.
> **Requirement:** The database MUST have a schema version. A new vernicia version MUST migrate an older database. Before a migration, vernicia MUST make a backup copy of the database. Planned with VLT: the clean of VLT-030 can delete the rows of locked pictures from a backup later.
> **Acceptance:** A test opens a database of each earlier schema version. The migration ends with the new version. The backup file exists. A migration that fails leaves the backup unchanged and the old database in use.
> **Tests:** UT-LIB-004: `migration_from_empty`, `migration_makes_a_backup_that_opens`, `backup_of_a_sparse_database_is_small`, `v3_library_migrates`, `v4_library_migrates`, `migration_6_stops_at_a_row_of_the_journal`, `a_second_open_keeps_the_backup_of_the_first` (crates/vernicia-core/tests/db.rs), `v1_library_migrates`, `v2_library_migrates` (crates/vernicia-core/tests/import.rs). IT-LIB-004: `failed_migration_keeps_version_and_data`, `crash_in_the_migration_keeps_the_library` (crates/vernicia-core/tests/db.rs), `v1_library_migrates`, `v2_library_migrates` (crates/vernicia-core/tests/import.rs), `the_opening_page_tells_about_a_migration` (crates/vernicia/tests/ui.rs)

> **REQ-LIB-005 (MUST)** — Consistent database.
> **Requirement:** Each change of the database MUST be one transaction. A crash MUST NOT leave a database that fails `PRAGMA integrity_check`.
> **Acceptance:** A test kills the process at random points during import and edit, 200 times. After each restart, `PRAGMA integrity_check` returns `ok`.
> **Tests:** IT-LIB-005: `apply_edit_kill_gives_none_or_all`, `edits_survive_a_kill_at_random_points` (crates/vernicia-core/tests/db.rs), `kill_at_random_points`, `crash_at_each_step` (crates/vernicia-core/tests/import.rs). The two tests at random points kill the process 25 times in the gate, and 200 times with the variable `VERNICIA_RANDOM_POINTS` (IMP-011). They check `PRAGMA integrity_check` after each kill. `the_close_button_closes_the_library`, `ctrl_q_closes_the_library`, `the_quit_action_closes_the_library`, `a_close_that_hangs_ends_at_the_limit`, `a_start_during_the_close_opens_the_library_again`, `a_signal_closes_the_library`, `a_second_signal_ends_the_close`, `a_quit_ends_the_helpers_that_hang` and `after_a_sigterm_the_next_open_is_correct` (crates/vernicia/tests/ui.rs) check the close at the end of the program.

> **REQ-LIB-006 (MUST)** — Metadata of a photo.
> **Requirement:** vernicia MUST store the title, rating (0 to 5), tags, favourite mark, hidden mark and event of each photo in the database. It MUST also write them to the sidecar of the file (LIB-040).
> **Acceptance:** A test sets each value, restarts vernicia, and reads each value back unchanged from the database and from the sidecar.
> **Tests:** (partial) UT-LIB-006: `apply_edit_writes_four_rows` (crates/vernicia-core/tests/db.rs). IT-LIB-006: `each_edit_survives_a_restart` (crates/vernicia-core/tests/db.rs). The test sets the title, the rating, the tags, the favourite mark and the hidden mark, and reads them after a restart. No code sets the event of a photo yet (M3), and no code writes the sidecar (LIB-040, M2).

> **REQ-LIB-007 (MUST)** — Missing library folder.
> **Requirement:** When the library folder is not available, vernicia MUST show a clear message. An unmounted disk is an example. vernicia MUST NOT create a new empty library at that path.
> **Acceptance:** With the folder absent, the start shows the message. No new file appears at that path.
> **Tests:** IT-LIB-007: `missing_library_creates_nothing` (crates/vernicia-core/tests/db.rs), `a_saved_folder_opens_only_with_a_library` (crates/vernicia-viewmodel/tests/library.rs), `a_bad_setting_and_a_missing_library_show_messages` (crates/vernicia/tests/ui.rs)

### 4.2 Albums

> **REQ-LIB-030 (MUST)** — Albums.
> **Requirement:** The owner MUST be able to make, rename and delete an album. Delete of an album MUST NOT delete any photo or file.
> **Acceptance:** A test makes an album with 3 items, renames it, and deletes it. The 3 items and their files are still in the library. Their hashes stay the same.
> **Tests:** (planned) IT-LIB-030

> **REQ-LIB-031 (MUST)** — Items in albums.
> **Requirement:** The owner MUST be able to add items to an album and take them out of it. One item MUST be in as many albums as the owner wants. An album holds a reference to an item, not a copy of its file.
> **Acceptance:** A test puts one item in two albums and takes it out of one. It stays in the other. The library has one file for the item.
> **Tests:** (planned) IT-LIB-031, MV-LIB-031

> **REQ-LIB-032 (MUST)** — Albums are in the database.
> **Requirement:** vernicia MUST keep albums and their items in the database. A restart MUST keep them.
> **Acceptance:** A test makes an album, restarts vernicia, and finds the same album with the same items.
> **Tests:** (planned) IT-LIB-032

### 4.3 Sidecar and history

> **REQ-LIB-040 (MUST)** — Metadata in a sidecar.
> **Requirement:** vernicia MUST write the metadata that the owner edits to an XMP sidecar next to the file. The metadata is rating, tags, title, description, names of people and class. The sidecar is `<file>.xmp`, the name that darktable uses (IMP-017). vernicia MUST also keep the metadata in the database. vernicia MUST NOT change the original file. Planned with VLT: a lock moves the sidecar into the store with its file (VLT-001).
> **Acceptance:** A test sets each of the six values. The sidecar next to the file has each value. The database has each value. The hash of the original stays the same. A second test deletes the database. vernicia reads the values back from the sidecars.
> **Tests:** (planned) IT-LIB-040
> **Rationale:** The sidecar keeps the metadata with the file, so no data gets lost.

> **REQ-LIB-041 (MUST)** — Keep what vernicia does not own.
> **Requirement:** When a sidecar exists, vernicia MUST keep every namespace and every value that it does not own. An example is the history of darktable. vernicia MUST change only its own fields.
> **Acceptance:** A test uses a sidecar made by darktable. vernicia changes a rating. The bytes of every element that vernicia does not own are the same as before. Only the rating element differs.
> **Tests:** (planned) IT-LIB-041

> **REQ-LIB-042 (MUST)** — Atomic sidecar write.
> **Requirement:** vernicia MUST write a sidecar in four steps. First it writes a temporary file in the same folder. Then it flushes the file to disk. Then it renames the temporary file to the sidecar name. A failed write MUST leave the old sidecar complete.
> **Acceptance:** A test stops vernicia at each step, 200 times in total. After each stop, the sidecar is the old complete file or the new complete file. No temporary file stays after the next start.
> **Tests:** (planned) IT-LIB-042

> **REQ-LIB-043 (MUST)** — Conflict between sidecar and database.
> **Requirement:** When the value in a sidecar differs from the database, vernicia MUST NOT overwrite either value in silence. The value with the newer modification time wins. vernicia MUST put the older value in the history (LIB-044).
> **Acceptance:** A test changes a sidecar with another program, then starts vernicia. The newer value is in the database. The older value is in the history. The reverse case gives the reverse result.
> **Tests:** (planned) IT-LIB-043
> **Rationale:** vernicia checks for a conflict at the start and when a file watcher sees a change of a sidecar.

> **REQ-LIB-044 (MUST)** — History of all edits.
> **Requirement:** vernicia MUST keep a history of all edits. This covers each change of metadata, each new version of a stack, and each revert. Each entry has the time, the item, the field, the old value and the new value. A revert MUST NOT delete any history. Planned with VLT: a lock moves the history of the item into the store, and an unlock for good brings it back (VLT-004).
> **Acceptance:** A test makes 5 metadata changes, an editor round trip and a revert. The history has 7 entries with all five parts. After the revert, the history still has all entries.
> **Tests:** (partial) IT-LIB-044: `history_is_append_only`, `apply_edit_writes_four_rows` (crates/vernicia-core/tests/db.rs). The tests check that the history cannot change and that each edit writes its rows. No test makes 5 changes, an editor round trip and a revert.

> **REQ-LIB-045 (MUST)** — View and restore.
> **Requirement:** The owner MUST be able to view the history of an item. The owner MUST be able to restore an older value of a field. A restore is a new edit and goes into the history.
> **Acceptance:** A test restores the value of a field from 3 steps before. The field has the old value. The sidecar and the database show it. The history has a new entry for the restore.
> **Tests:** (planned) IT-LIB-045, MV-LIB-045


### 4.4 Originals are never changed

> **REQ-LIB-010 (MUST NOT)** — No write to an original.
> **Requirement:** vernicia MUST NOT write to, truncate or change the metadata of an original file after it is in the library. This includes EXIF, XMP inside the file, file times and file permissions. A sidecar is a separate file, and LIB-040 allows vernicia to write it. vernicia MAY move the whole file when the owner asks (LIB-012, CLS-013). The move follows the safety rules of IMP-010. Planned with VLT: a lock (VLT-001) and an unlock for good (VLT-004) also move the whole file when the owner asks. They follow the safety rules of VLT-003 and VLT-004.
> **Acceptance:** A fixture library has a SHA-256 hash, size, modification time and permission for each file. After each operation of the test suite (view, thumbnail, edit round trip, rating, tag, search, map, faces), all values are the same.
> **Tests:** (partial) IT-LIB-010: `no_operation_changes_an_original` (crates/vernicia-helper/tests/originals.rs), `v1_library_migrates`, `v2_library_migrates` (crates/vernicia-core/tests/import.rs). The operations are the open with the recoveries, the migration, the grid, the thumbnail and the view. They are also each edit of the database, the import in each mode, the trash and the restore. The tests compare the bytes or the SHA-256 hash of each file, its size, modification time and permission. The edit round trip, the sidecar writer, the search, the map and the faces do not exist yet.

> **REQ-LIB-011 (MUST NOT)** — No change to the source.
> **Requirement:** In copy mode, vernicia MUST NOT change a source file. In any mode, vernicia MUST NOT change files of a Shotwell library or of a phone. Move mode can delete a source file under the rules of IMP-010.
> **Acceptance:** A test compares the hash and times of each source file before and after import in copy mode. All are equal.
> **Tests:** IT-LIB-011: `copy_imports_a_tree` (crates/vernicia-core/tests/import.rs). The test compares the path, the hash, the size, the modification time and the mode of each source before and after the copy import.

> **REQ-LIB-012 (MUST)** — Delete goes to a trash.
> **Requirement:** When the owner deletes a photo, vernicia MUST move the file to a trash folder in the library (`.vernicia/trash`). vernicia MUST NOT delete it for good. The owner can restore it. Only the command *Empty trash* deletes files for good, after the owner agrees. Planned with VLT: a lock (VLT-001) deletes the plain file with no trash, but only after the store has a checked copy (VLT-003).
> **Acceptance:** After delete, the file is in the trash and not in the grid. After restore, the file is at its first path with the same hash. Without the command, vernicia deletes no file for good.
> **Tests:** IT-LIB-012: `trash_and_restore_move_each_file`, `a_name_collision_in_the_trash_keeps_both_files`, `hostile_paths_are_refused`, `a_crash_between_the_steps_loses_no_file`, `the_trash_of_a_burst_cover_keeps_the_set`, `each_trash_has_its_own_folder`, `an_error_after_the_link_leaves_one_name`, `a_file_of_another_item_is_not_moved`, `a_long_path_is_not_loaded`, `the_recovery_undoes_a_stopped_trash`, `a_crafted_version_moves_no_live_file`, `an_undo_that_fails_puts_its_files_back`, `an_unreadable_folder_keeps_the_mark` (crates/vernicia-core/tests/trash.rs), `one_trash_at_a_time_and_a_failed_one_keeps_the_undo` (crates/vernicia-viewmodel/src/grid.rs), `delete_moves_a_photo_to_the_trash_and_undo_brings_it_back`, `a_second_delete_takes_only_chosen_photos`, `delete_works_only_on_what_the_window_shows` and `undo_restores_the_photos_of_its_message` (crates/vernicia/tests/ui.rs). A later item adds the command *Empty trash*.
> **Rationale:** This value is a default.

> **REQ-LIB-013 (MUST)** — Name collision.
> **Requirement:** When a file with the same name is already at the target path, vernicia MUST keep both files. It MUST add a number to the name of the new file and MUST NOT overwrite.
> **Acceptance:** A test imports two different files with the same name. Both exist in the library with different names. Their hashes equal their sources.
> **Tests:** IT-LIB-013: `name_collisions` (crates/vernicia-core/tests/import.rs)

> **REQ-LIB-014 (MUST)** — Duplicate detection.
> **Requirement:** vernicia MUST find a file whose content equals a file in the library (same hash) and MUST NOT make a second copy of it.
> **Acceptance:** A test imports the same file twice. The library has one copy. The report lists the second file as a duplicate.
> **Tests:** IT-LIB-014: `exact_duplicates`, `equal_pair_across_the_batch_boundary`, `a_new_import_sees_a_file_that_waits` (crates/vernicia-core/tests/import.rs)

> **REQ-LIB-015 (MUST)** — Same photo with other bytes.
> **Requirement:** vernicia MUST find a file that shows the same picture as a library item, but has other bytes. Examples are a recompression, a resize or a change of metadata. Such a file is a duplicate. The check MUST use a perceptual hash of the picture and the same capture time, to the second. A file without a capture time MUST be imported. If its perceptual hash is near the hash of a library item, the report MUST mark it as a *possible duplicate* of that item (LIB-017). The owner then checks it. A library item without a capture time can only be the match of a possible duplicate. It never makes the import skip a file. The check compares with the original of each version stack only. A frame of the same burst series (LIB-046) is never a duplicate of another frame of that series.
> **Acceptance:** A fixture photo is in the library. A test imports six other files. Three are duplicates: a recompressed copy, a resized copy, and a copy with changed XMP and EXIF metadata. The changed copy keeps the same capture time. The fourth is a control: a different photo with the same capture time, to the second. The fifth is a copy with no capture time. The sixth is a control: a different photo with no capture time. The report lists the three copies as duplicates of the item. The first control becomes a new item. The copy with no capture time becomes a new item, and the report lists it as a possible duplicate of the item. The second control becomes a new item, and the report does not list it.
> **Tests:** IT-LIB-015: `near_copies_through_the_real_helper` (crates/vernicia/src/import.rs) imports the six files of the acceptance through the real helper. Also `perceptual_duplicates` (crates/vernicia-core/tests/import.rs), `it_lib_015_thumb_phash` (crates/vernicia-helper/tests/formats.rs), `the_import_probes_through_the_pool_helpers` (crates/vernicia/src/import.rs). The test in vernicia-core uses a fake perceptual hash.

> **REQ-LIB-016 (MUST)** — Deleted photos stay out.
> **Requirement:** vernicia MUST keep a list of the content hashes that it imported. A delete, a trash and *Empty trash* MUST NOT delete a hash from the list. An import MUST NOT import a file whose hash is on the list and no longer in the library. An example is the same photo again from a phone or a card. The owner can clear the list with the command *Forget deleted imports* in the settings, after the owner agrees in a confirmation dialog. The owner can also import one such file with the action *Import anyway* in the report (LIB-017). Planned with VLT: the hash of a locked picture stays on the list, and the report shows "deleted before" for it (VLT-006).
> **Acceptance:** A test imports two fixture photos, deletes them and empties the trash. A new import has the same two files and a third file that vernicia never imported. It imports the third file only. The report lists the first two files as "deleted before". *Import anyway* on the first entry imports only the first file. The test starts *Forget deleted imports* and cancels the dialog. The list stays the same, and a new import of the second file imports nothing. Then the test starts *Forget deleted imports* and agrees in the dialog. The same import now imports the second file.
> **Tests:** IT-LIB-016: `deleted_before_and_import_anyway` (crates/vernicia-core/tests/import.rs)

> **REQ-LIB-017 (MUST)** — Action for a duplicate.
> **Requirement:** The import MUST skip each duplicate of LIB-014, LIB-015 and LIB-016. Two files of one import can be duplicates of each other. Then the import adds the first file, and the second file is a duplicate of it. The report MUST list each skipped file with the library item that it matches, or with "deleted before". Each "deleted before" entry MUST have the action *Import anyway*, which imports that one file. The report MUST also list each *possible duplicate* of LIB-015 with the library item that it looks like. When library items have no perceptual hash yet, the report MUST say so in one line. In move mode, each file that the import skips MUST stay at the source.
> **Acceptance:** The library holds fixture photo A. The test imported fixture photo B, deleted it and emptied the trash. Then the test imports five source files. File 1 is a copy of A with the same bytes (LIB-014). File 2 is a recompressed copy of A with the same capture time (LIB-015). File 3 is the file of B (LIB-016). File 4 is a copy of A with no capture time. File 5 is a control: a new photo that is not a duplicate. The import skips files 1, 2 and 3, and the report lists them with A, A and "deleted before". The entry of file 3 has the action *Import anyway*, which imports file 3 and no other file. The import adds file 4, and the report lists it as a possible duplicate of A. The import adds file 5, and the report does not list it. In move mode, the same run moves files 4 and 5, and their sources are gone. Files 1, 2 and 3 stay at the source with the same bytes.
> **Tests:** IT-LIB-017: `perceptual_duplicates`, `deleted_before_and_import_anyway`, `exact_duplicates` (crates/vernicia-core/tests/import.rs), `an_import_shows_the_report_and_the_new_cells` (crates/vernicia/tests/ui.rs)
> **Rationale:** The bytes of a LIB-015 duplicate are not in the library. A move of it would lose them. A "deleted before" file (LIB-016) and a file with the same bytes (LIB-014) also stay, so the owner keeps the choice. This agrees with IMP-014.

> **REQ-LIB-046 (MUST)** — Burst series at import (M1).
> **Requirement:** The import MUST find the frames of one burst series and MUST store them as one library item. Each frame stays a file in the library. All views show one entry for the series, with its cover frame. The views are the grid, a selection, search results, the map, and events and stories. A search that matches any frame of the series shows the series. The first frame of the series is the cover until the owner chooses another frame (VIEW-032). vernicia MUST find a series in this order. First, use the burst tags that the camera writes (for example a burst identifier or a sequence number). Frames of the same camera with the same burst identifier are one series. Second, for frames with no burst tag, use the capture time. The capture time includes the sub-second part when the file has it (EXIF SubSecTimeOriginal). Frames of the same camera are one series when each frame is less than 1 second after the frame before it. This is one chain. The first and the last frame of a series can be more than 1 second apart. A frame with no sub-second part and no sequence number is not joined by time to another frame in the same second. Such frames can be a duplicate (LIB-015). A burst tag MUST NOT join a frame to a series by time. A burst tag with no other frame gives a normal item. A series has two frames or more. A later import can bring more frames of a series that is already in the library. The frame MUST join that series in two cases. It has the same burst identifier. Or it is of the same camera and in the time chain of a frame in the library. A frame that is already in the library is still a duplicate (LIB-014). A frame of a series is never a duplicate of another frame of that series (LIB-015). Two frames with the same bytes are still a duplicate (LIB-014).
> **Acceptance:** A test imports a fixture library source with six groups of files. Group 1 has four frames with the same burst identifier and near equal pictures. Group 2 has four frames of one camera with no burst tag, at 0.0, 0.6, 1.2 and 1.8 seconds, with sub-second parts. Group 3 is a control. It is one frame of the camera of group 2, with no burst tag, exactly 1.0 second after the last frame of group 2. Group 4 is a control. It is one frame of another camera, with no burst tag, 0.3 seconds after a frame of group 2. Group 5 is a near copy control. It is a recompressed copy of a photo that is already in the library, outside any burst, with the same capture time. Group 6 is a control. It is one file with a burst identifier that no other file has. The import makes one item with four files for group 1, and one item with four files for group 2. The cover of each item is its first frame. Group 3, group 4 and group 6 are each their own item with one file. The import skips the file of group 5 as a duplicate (LIB-015), and the report lists it. The views show one entry for each of the new items. A search for a tag of one frame of group 1 shows one entry for group 1. No frame of group 1 or group 2 is in the report as a duplicate or a possible duplicate. After the import, the library holds each file of groups 1 to 4 with the same hash as its source. A second import has the four frames of group 1 and one new frame with the same burst identifier. The import skips the four frames as duplicates (LIB-014). The new frame joins the series. The series is one item with five files. A control: two files of one camera with no sub-second part, no sequence number and the same second are not one series. The import does not join them by time.
> **Tests:** (partial) IT-LIB-046: `bursts_by_tag_and_by_time`, `burst_over_a_batch_boundary`, `burst_frames_are_not_duplicates`, `partial_reimport_joins_the_set`, `later_frames_join_a_library_set` (crates/vernicia-core/tests/import.rs), `the_grid_shows_the_library_with_thumbnails` (crates/vernicia/tests/ui.rs). `bursts_by_tag_and_by_time` has the control file with a burst identifier that no other file has (group 6). No test searches for a tag of one frame (SRC-001).
> **Rationale:** The owner decided: burst pictures are one item. A burst of 20 frames would fill the grid with near equal pictures. vernicia keeps all frames, so the owner can choose the best frame later. The camera tags are more exact than the time, so they come first. The time rule is for cameras that write no tag. A series is not a duplicate group, because each frame is a different picture.

> **REQ-LIB-047 (MUST)** — Live picture at import (M1, M2).
> **Requirement:** The import MUST find the two parts of a live picture and MUST store them as one library item. A live picture has a still image and a short video. Each part stays a file in the library, and no original changes (LIB-010). M1 covers the motion photo in a JPEG file (Samsung, Google). M2 covers the motion photo in a HEIC file and the Apple Live Photo. The HEIC decoder (MED-020) and the video role come in M2. In a motion photo, the video is inside the still file. The item has one file, and vernicia reads the video from a byte range of that file. In an Apple Live Photo, a HEIC or JPEG file and a MOV file have the same content identifier. The item has two files. The MOV file is a part of the item. It is not a sidecar (IMP-017) and not a video item of its own. All views show one entry for the item (LIB-046 lists the views). A delete, a trash and a restore (LIB-012) act on both files together. A MOV file is the partner of a still file only when the content identifiers are equal. The file name does not decide this. A sidecar `<stem>.xmp` belongs to the still file. The MOV part has only the sidecar `<file>.xmp` of its own name (IMP-017). A still file with no partner MUST import as a normal photo. A MOV file with an identifier and no still file imports as a normal video. In M1, the import reads the XMP directory of the video part. It checks the byte range and the container header. It does this only in the sandboxed helper (ARC-010), and it does not decode the video. The decode comes in M2 (MED-030). A video part is *damaged* when its byte range is not inside the file, or its container has no valid header or no valid index. A damaged video part MUST NOT stop the import or fail the still image. The item imports as a normal photo, and the report lists the part. The failed mark of ARC-011 and MED-004 applies to the video part only. The still file has no failed mark and no placeholder. LIB-014 and LIB-016 apply to the item through its still file. LIB-015 applies to the still file only. The MOV part follows the outcome of its still file. When the import skips the still file, it also skips the MOV part. In move mode, both stay at the source (LIB-017). A later import can bring the missing MOV part of an Apple Live Photo that is already in the library. The part MUST then join that item (M2).
> **Acceptance:** A test imports a fixture source with these groups. Group 1 (M1) is a motion photo JPEG with a video part. Group 2 (M2) is a HEIC file, a MOV file and a sidecar `<stem>.xmp` with the same stem. The HEIC and the MOV file have the same content identifier. Group 3 (M1) is a control: a normal JPEG. Group 4 (M1) is a control: a motion photo JPEG with a video part that is cut off, so its MP4 has no `moov` box. Group 5 (M2) is a control: an Apple HEIC file with an identifier and no MOV file. Group 6 (M2) is a control: a MOV file with a different identifier. Its name equals the name of the HEIC file of group 2, apart from the extension. Group 7 (M1) is a control: a motion photo JPEG with a byte range that is not inside the file. The import makes one item with one file for group 1, and one item with two files for group 2. The sidecar of group 2 is next to the HEIC file and is not a sidecar of the MOV file. Groups 3, 4, 5 and 7 are each a normal photo with one file. The still files of groups 4 and 7 have no failed mark and no placeholder. The report lists the damaged video part of groups 4 and 7. Group 6 is a separate video item. The views show one entry for each item. A delete of the item of group 2 moves both files to the trash, and a restore brings both back (LIB-012). A second import of the files of group 2 skips both files. In move mode, both stay at the source. A second import brings the MOV file of group 5 (M2). It joins the photo of group 5, and the result is one item with two files. A crafted video part that crashes the helper gives a normal photo and a report entry, and the next file imports. After the import, each file has the same hash, size and modification time as its source (LIB-010).
> **Tests:** (partial) UT-LIB-047: `motion_photo_range`, `cut_off_video_is_damaged`, `each_cut_of_a_good_file`, `range_outside_the_file_is_damaged`, `the_part_ends_in_the_video_item` (crates/vernicia-decode/src/motion.rs), `motion_columns_refuse_bad_ranges` (crates/vernicia-core/tests/db.rs), `ut_motion_reply`, `ut_motion_role` (crates/vernicia-proto/tests/proto.rs), `motion_bounds_agree` (crates/vernicia-helper/src/main.rs). IT-LIB-047: `it_lib_047_motion_op`, `a_damaged_part_keeps_the_helper`, `the_size_of_the_main_process_decides`, `a_hostile_motion_reply_is_a_damaged_part`, `a_crash_or_a_hang_is_a_damaged_part`, `a_usage_error_is_not_a_damaged_part`, `a_bad_hello_is_not_a_damaged_part`, `a_helper_that_cannot_work_is_not_a_damaged_part` (crates/vernicia-helper/tests/motion.rs). The import: `it_lib_047_motion_photo`, `forged_motion_range_is_dropped`, `a_file_with_no_motion_answer_stays_at_its_source`, `motion_photo_is_recorded_by_the_recovery`, `a_damaged_part_after_a_record_error_is_in_the_report`, `motion_photo_goes_to_the_trash_and_back`, `a_motion_photo_can_be_a_burst_frame` (crates/vernicia-core/tests/import.rs), `a_part_that_crashes_the_helper_gives_a_normal_photo`, `a_part_that_is_not_done_is_no_verdict` (crates/vernicia/src/import.rs), `a_damaged_part_has_a_report_line` (crates/vernicia-viewmodel/src/import.rs). The tests cover groups 1, 3, 4 and 7, and the part that crashes the helper. Open: groups 2, 5 and 6 (M2).
> **Rationale:** The owner decided: a live picture is one item, like a burst (LIB-046). The two parts must not appear twice in the grid. The video part comes from an untrusted file, so a damaged part must never cost the owner the photo. The facts for the Samsung Galaxy S23 Ultra come from one sample JPEG file. Its XMP data has the Google Container directory. The directory gives a length for the video part, counted from the end of the file. The video is an MP4 with HEVC pictures and AAC sound. Samsung data follows the video, so the length also covers that data. The other formats are **Unverified**, because no sample file is available. They are HEIC motion photos, files of Google phones, the older MicroVideo tags and Apple Live Photos. Apple writes a content identifier in the MakerNote of the HEIC file and in the metadata of the MOV file. The work item for each format reads a real sample file first and corrects this text.


### 4.5 Version stack

> **REQ-LIB-020 (MUST)** — Version stack.
> **Requirement:** Each photo MUST have a version stack. The stack has the original and zero or more edited versions. An edited version is a new file. The original MUST stay the first version of the stack.
> **Acceptance:** After an edit round trip (EDT-002), the stack has two versions. The original hash stays the same.
> **Tests:** (planned) IT-LIB-020

> **REQ-LIB-021 (MUST)** — Current version.
> **Requirement:** The owner MUST be able to choose the current version of a stack. The grid and the viewer show the current version. A choice of the original is the way to undo an edit.
> **Acceptance:** A test with a stack of three versions chooses each in turn. The grid and viewer show it. No file changes.
> **Tests:** (planned) IT-LIB-021, MV-LIB-021

> **REQ-LIB-022 (SHOULD)** — Edited versions in the library.
> **Requirement:** vernicia SHOULD store each edited version in the library folder next to the original, with a name that links it to the original.
> **Acceptance:** After a round trip, the new file is in the same folder as the original.
> **Tests:** (planned) IT-LIB-022


## 5. Import


### 5.1 Sources

> **REQ-IMP-001 (MUST)** — Drag and drop.
> **Requirement:** The owner MUST be able to drop files and folders on the main window to import them. vernicia MUST accept only paths of regular files and folders in the drop data, and MUST ignore all other data.
> **Acceptance:** A test drops a list with one file, one folder and one URL that is not a file. The file and the folder import. vernicia ignores the URL and shows a message.
> **Tests:** (partial) IT-IMP-001: `a_drop_keeps_files_and_folders_only` (crates/vernicia-viewmodel/src/import.rs), `a_file_next_to_the_library_imports` (crates/vernicia-core/tests/import.rs), `an_import_shows_the_report_and_the_new_cells` (crates/vernicia/tests/ui.rs). No test sends a drop event to the window. (planned) MV-IMP-001

> **REQ-IMP-002 (MUST)** — Folder import.
> **Requirement:** The owner MUST be able to choose a folder in a dialog. vernicia imports the supported files of the folder and of all folders below it.
> **Acceptance:** A fixture folder with three levels imports all supported files. The report lists the unsupported files as skipped.
> **Tests:** IT-IMP-002: `copy_imports_a_tree`, `source_in_the_library_is_refused`, `source_that_holds_the_library_is_refused`, `library_by_bind_mount_is_refused` (crates/vernicia-core/tests/import.rs)

> **REQ-IMP-003 (MUST)** — Copy or move.
> **Requirement:** For each import from a folder, the owner MUST choose copy or move. The default is copy.
> **Acceptance:** The dialog shows the two choices. The default is copy. In copy mode, the source stays the same.
> **Tests:** IT-IMP-003: `copy_imports_a_tree`, `move_deletes_imported_sources_only`, `move_keeps_a_source_with_a_new_time_or_inode` (crates/vernicia-core/tests/import.rs), `an_import_shows_the_report_and_the_new_cells` (crates/vernicia/tests/ui.rs)
> **Rationale:** This value is a default.

> **REQ-IMP-050 (MUST)** — Adopt in place.
> **Requirement:** The owner can choose the library folder, or a folder in it, as the source of an import. Then vernicia MUST offer a third choice, *adopt in place*. A folder outside the library folder gets copy and move, also when it uses the layout `YYYY/MM/DD`. Adopt in place writes the records to the database. It does not copy, move or change any file. Adopt in place reads the folder `undated` too, and its photos show as undated. This also holds when vernicia makes the database again (LIB-048). A file outside the layout stays where it is and the report lists it.
> **Acceptance:** A test adopts a fixture tree. The hash, path and times of each file stay the same. The database has one record for each supported file. The report lists the files outside the layout. The fixture has a folder `undated`. Each photo in it is in the database and shows as undated.
> **Tests:** IT-IMP-050: `adopt_in_place`, `adopt_reads_the_folder_undated`, `a_second_adopt_adds_only_the_files_with_no_record`, `adopt_of_one_file_records_it`, `an_adopt_reports_changed_and_trashed_files`, `an_adopt_next_to_a_move_loses_no_file` (crates/vernicia-core/tests/import.rs), `adopt_is_the_mode_for_files_in_the_library`, `an_adopt_names_a_changed_file` (crates/vernicia-viewmodel/src/import.rs), `the_dialog_adopts_the_files_of_the_library_folder` (crates/vernicia/tests/ui.rs). The import dialog offers the third choice for the library folder and for folders and files in it. The first start with a dated folder is in LIB-001.
> **Rationale:** The default is *adopt in place* when the chosen folder is the library folder or is inside it. Otherwise the default is copy.


### 5.2 Move without loss

> **REQ-IMP-010 (MUST NOT)** — Never lose a file in move mode.
> **Requirement:** In move mode, vernicia MUST NOT delete a source file too early. First, the library copy MUST have the same hash as the source. Also, the database MUST hold its record. The order is: copy to a temporary name in the library folder. Flush to disk. Check the hash. Rename to the final name. Write the record. Delete the source.
> **Acceptance:** A test stops the import at each of these steps. At each stop, the source file exists, or the library file exists with a hash equal to the source and a record in the database. A restart finishes or undoes the import. No file is missing.
> **Tests:** IT-IMP-010: `move_deletes_imported_sources_only`, `changed_source_fails_the_check`, `temp_swap_is_refused`, `move_keeps_a_source_written_in_place`, `move_keeps_a_source_with_a_new_time_or_inode`, `crash_at_each_step` (crates/vernicia-core/tests/import.rs)

> **REQ-IMP-011 (MUST)** — Crash safe.
> **Requirement:** After a crash during import, the next start of vernicia MUST delete each temporary file and MUST finish or undo each unfinished import. Exception: a database with a path of more than 4,096 bytes. vernicia then changes nothing, keeps the import open and shows a message.
> **Acceptance:** A test kills vernicia at 200 random points. After restart, there is no temporary file. For each source file, one of the two cases in IMP-010 is true. A test uses a database with a path of 4,097 bytes. vernicia changes no file and no row, the import stays open, and vernicia shows a message. A path of 4,096 bytes is not an exception.
> **Tests:** IT-IMP-011: `crash_at_each_step`, `kill_at_random_points`, `a_crash_with_sidecars_refuses_no_row`, `sidecar_rows_of_an_undone_file`, `an_unreadable_folder_keeps_the_job_open`, `a_sidecar_that_waits_stays_with_its_file`, `a_new_import_records_a_sidecar_that_waits`, `a_lasting_link_error_does_not_wait`, `a_recovery_does_not_touch_a_running_import`, `an_import_does_not_start_during_a_recovery`, `many_unsupported_files_close_the_job`, `record_error_reports_the_database_state` (crates/vernicia-core/tests/import.rs), `recovery_stops_slow_probes`, `a_probe_that_is_not_done_waits`, `a_stopped_probe_ends_the_probes`, `a_file_system_error_is_the_first_cause` (crates/vernicia-core/src/import/journal.rs), `the_close_ends_the_probe_of_the_recovery` (crates/vernicia/src/import.rs, feature `it`), `a_signal_to_the_group_in_a_recovery` (crates/vernicia/tests/ui.rs). `kill_at_random_points` kills the import at random points: 25 in the gate, and 200 with the variable `VERNICIA_RANDOM_POINTS`: `VERNICIA_RANDOM_POINTS=200 cargo test -p vernicia-core --features it --test import at_random_points`. The test prints its seed, and `VERNICIA_RANDOM_SEED` sets it. The exception: `a_library_path_of_4096_bytes_is_the_limit` (paths of 4,096 and of 4,097 bytes) and `long_library_paths_refuse_the_import` (paths of 16 MiB) (crates/vernicia-core/tests/import.rs), `a_long_path_has_its_own_recovery_message` (crates/vernicia-viewmodel/src/import.rs).

> **REQ-IMP-012 (MUST)** — Full disk.
> **Requirement:** When the disk of the library is full, vernicia MUST stop the import and MUST show an error. vernicia MUST NOT delete any source file that has no complete copy.
> **Acceptance:** A test with a small disk image fills the disk during import. The import stops with an error. All source files exist. The library has no partial file.
> **Tests:** IT-IMP-012: `full_disk_stops_cleanly`, `full_inodes_stop_at_the_day_folder` (crates/vernicia-core/tests/import.rs)

> **REQ-IMP-013 (MUST)** — Cancel.
> **Requirement:** The owner MUST be able to cancel an import. After a cancel, vernicia MUST leave no partial file. Files that it already imported stay complete.
> **Acceptance:** A test cancels at random points. The library has no temporary or partial file. For each source file, one of the two cases in IMP-010 is true.
> **Tests:** IT-IMP-013: `cancel_leaves_no_half_state`, `cancel_stops_a_large_file`, `cancel_at_random_points` (crates/vernicia-core/tests/import.rs), `a_cancel_stops_the_import`, `a_quit_stops_the_import_and_closes_the_library`, `a_quit_stops_an_adopt_and_closes_the_library`, `a_signal_to_the_group_in_a_copy_import`, `a_signal_to_the_group_in_a_move_import` (crates/vernicia/tests/ui.rs), `a_cancel_ends_the_probe_that_runs` (crates/vernicia/src/import.rs, feature `it`). `cancel_at_random_points` cancels the import at random points: 25 in the gate, and 200 with the variable of IMP-011.

> **REQ-IMP-014 (MUST)** — Name collision in move mode.
> **Requirement:** When the target name exists, vernicia MUST apply LIB-013. When the content is the same, vernicia MUST NOT delete the source file, and MUST list it as a duplicate.
> **Acceptance:** A test moves a file that is already in the library. The source stays. The report lists it.
> **Tests:** IT-IMP-014: `name_collisions` (crates/vernicia-core/tests/import.rs)
> **Rationale:** This value is a default.

> **REQ-IMP-015 (MUST)** — Source on another disk.
> **Requirement:** When the source is on another file system, vernicia MUST copy and check the hash before it deletes the source.
> **Acceptance:** A test with two file systems moves a file. The library copy has the same hash before vernicia deletes the source.
> **Tests:** IT-IMP-015: `full_disk_stops_cleanly` (crates/vernicia-core/tests/import.rs)

> **REQ-IMP-016 (MUST)** — Skip empty and hidden temporary files.
> **Requirement:** vernicia MUST NOT import a file of zero bytes. It MUST NOT import a hidden file or a file in a hidden folder. A hidden file has a name that starts with a dot. The report MUST list each skipped file with the reason. In move mode, vernicia MUST NOT delete a skipped source file.
> **Acceptance:** A fixture has a zero-byte file and a hidden temporary video file. Neither imports. The report lists both. Both stay at their paths.
> **Tests:** IT-IMP-016: `skips_stay_at_the_source` (crates/vernicia-core/tests/import.rs)

> **REQ-IMP-017 (MUST)** — Sidecar files.
> **Requirement:** An XMP sidecar MUST stay with its file. The sidecar of a file `<file>` is `<file>.xmp`. The name of the file with its extension replaced by `.xmp` is also a sidecar. In copy and move mode, vernicia MUST put the sidecar in the same folder as its file, with the same name. vernicia MUST NOT change a sidecar during import. LIB-040 governs later changes. A sidecar with no file is not a photo. vernicia keeps it and lists it in the report.
> **Acceptance:** A fixture has `X.jpg.xmp` for `X.jpg`, `X_modified.jpg.xmp` for `X_modified.jpg`, and `Y.xmp` for `Y.jpg`. After import, each sidecar is next to its file. Their hashes stay the same. An orphan sidecar is in the report and is not in the grid.
> **Tests:** IT-IMP-017: `sidecars_stay_with_their_file`, `sidecar_temp_swap_keeps_the_sources`, `sidecar_that_grows_is_not_copied`, `crash_between_a_file_and_its_sidecar` (crates/vernicia-core/tests/import.rs)
> **Rationale:** darktable names a sidecar as the full file name plus `.xmp`. The second form is also accepted.
> **REQ-IMP-018 (MUST)** — Edited versions and exports.
> **Requirement:** vernicia MUST put an edited file or an export in the stack of its original. It MUST NOT make a separate photo of it. Rule 1: `X_modified.<ext>` next to `X.<ext>` is a version in the stack of `X`. Rule 2: `darktable_exported/<name>.<ext>` and `darktable_exported/<name>_NN.<ext>` (NN is two digits) are versions in the stack of the file with the stem `<name>`. The file with the stem `<name>` can be a `_modified` version. Then the stack is the stack of its original. The file with the stem `<name>` is in the same day folder, or in the folder that holds `darktable_exported`. Rule 3: a name such as `X_dng_shotwell.jpg` is an original (the JPEG that Shotwell made from a DNG). Its `_modified` file is a version of it. A file that matches no rule imports as its own photo and the report lists it.
> **Acceptance:** A fixture has `X.jpg`, `X_modified.jpg`, `darktable_exported/X_modified.png` and `darktable_exported/X_modified_01.png`. After import, the grid has one item for them. Its stack has four versions, and `X.jpg` is the original. A fixture export with no match is a separate item and is in the report. Each file has the same hash as its source.
> **Tests:** IT-IMP-018: `versions_join_the_stack`, `version_of_an_original_with_no_item`, `export_with_an_unreadable_original_folder`, `a_crafted_version_number_does_not_stop_the_import` (crates/vernicia-core/tests/import.rs)
> **Rationale:** This matching rule is a default.
> **REQ-IMP-019 (MUST)** — Awkward file names.
> **Requirement:** vernicia MUST import files with spaces, `&`, brackets and a suffix like ` (1)` in the name. It MUST NOT read the suffix ` (1)` as a version. Two files that differ in content are two items.
> **Acceptance:** A fixture with these names imports. Each file has the same hash as its source. Files named `x (1).jpg` and `x (2).jpg` with different content are two items.
> **Tests:** IT-IMP-019: `awkward_names` (crates/vernicia-core/tests/import.rs)


### 5.3 Shotwell

> **REQ-IMP-020 (MUST)** — Import from Shotwell.
> **Requirement:** vernicia MUST import a Shotwell library: the photos and videos, the events, the tags, the titles, the ratings and the hidden and favourite marks. vernicia MUST open the Shotwell database read-only.
> **Acceptance:** A read-only copy of a Shotwell library imports. The counts of photos, events and tags in vernicia equal the counts in the copy. The hash of the Shotwell database file is the same after the import.
> **Tests:** (planned) IT-IMP-020, MV-IMP-020

> **REQ-IMP-021 (MUST)** — Shotwell edits.
> **Requirement:** vernicia MUST import the edited versions that Shotwell keeps as the second version of a photo, and put them in the version stack.
> **Acceptance:** A Shotwell fixture with edited photos gives stacks with two versions each.
> **Tests:** (planned) IT-IMP-021

> **REQ-IMP-022 (MUST)** — Shotwell data is hostile input.
> **Requirement:** vernicia MUST handle a damaged or hostile Shotwell database without a crash, and MUST NOT follow a path outside the library of Shotwell.
> **Acceptance:** A crafted database with a path to `/etc/passwd` and a damaged page gives an error. vernicia reads no file outside the fixture.
> **Tests:** (planned) IT-IMP-022

> **REQ-IMP-023 (SHOULD)** — Shotwell faces.
> **Requirement:** vernicia SHOULD import the faces and people of Shotwell.
> **Acceptance:** A fixture with named faces gives the same people in vernicia.
> **Tests:** (planned) IT-IMP-023


### 5.4 Phone and camera

> **REQ-IMP-030 (MUST)** — Import from a phone or camera.
> **Requirement:** vernicia MUST import photos and videos from a phone or camera that connects over USB with MTP or PTP. vernicia MUST NOT write to, or delete files on, the device.
> **Acceptance:** A device test with a phone with Android imports a chosen folder of the phone. The files are in the library. The phone lists the same files as before.
> **Tests:** (planned) DT-IMP-030, IT-IMP-030
> **Rationale:** The import of a device with deletion on the device is a non-goal of release 1.

> **REQ-IMP-031 (MUST)** — Device data is hostile input.
> **Requirement:** vernicia MUST treat the names, sizes and content that a device reports as untrusted (B3).
> **Acceptance:** A fake device that reports a name with `../` imports the file inside the library only.
> **Tests:** (planned) IT-IMP-031


### 5.5 Progress

> **REQ-IMP-040 (MUST)** — Progress and report.
> **Requirement:** During import, vernicia MUST show the number of files done, the number left, and a cancel button. At the end, it MUST show the counts of imported, duplicate, deleted before, skipped and failed files with the reason for each. A possible duplicate (LIB-015) counts as imported. The report also lists it, with its own count. Each "deleted before" entry has the action *Import anyway* (LIB-017).
> **Acceptance:** An import of a fixture with each kind of result shows the counts. The sum of imported, duplicate, deleted before, skipped and failed is the number of source files. The count of possible duplicates is not in the sum, because each possible duplicate is also in the imported count.
> **Tests:** IT-IMP-040: `copy_imports_a_tree`, `record_error_reports_the_database_state`, `unrecorded_files_are_in_the_report` (crates/vernicia-core/tests/import.rs), `a_cancel_stops_the_import` (crates/vernicia/tests/ui.rs). (planned) MV-IMP-040


## 6. Formats and decoding


### 6.1 Photo formats

> **REQ-MED-001 (MUST)** — Common photo formats.
> **Requirement:** vernicia MUST decode JPEG, PNG, WebP, GIF, TIFF and AVIF.
> **Acceptance:** A fixture of each format gives a thumbnail and a full view with the correct size.
> **Tests:** (partial) IT-MED-001: `it_med_001_each_format`, `it_med_001_gif_first_frame`, `it_med_001_later_formats_unsupported`, `it_med_001_tiff_with_one_strip` (crates/vernicia-helper/tests/formats.rs). The first test checks the thumbnail and the full view of JPEG, PNG, WebP, GIF, TIFF and BMP. AVIF is M2.

> **REQ-MED-002 (MUST)** — Orientation.
> **Requirement:** vernicia MUST apply the EXIF orientation in the thumbnail and in the viewer.
> **Acceptance:** A fixture set with the eight orientations shows all photos upright.
> **Tests:** IT-MED-002: `it_med_002_orientations`, `it_med_002_probe_and_thumb_agree`, `it_med_002_webp_exif_length`, `it_med_002_tiff_ifd0_after_8_mib` (crates/vernicia-helper/tests/formats.rs). The first test checks the thumbnail and the full view.

> **REQ-MED-003 (MUST)** — Metadata.
> **Requirement:** vernicia MUST read the capture date, GPS position, camera model, lens, exposure data and size from EXIF and XMP. When there is no capture date, vernicia MUST use the modification time of the file and mark the date as not known.
> **Acceptance:** A fixture with known EXIF gives the same values in the database. A fixture without a date gets the modification time and the mark.
> **Tests:** (partial) UT-MED-003: `it_med_003_probe_fields`, `it_med_003_probe_bad_values_dropped` (crates/vernicia-helper/tests/formats.rs). IT-MED-003: `the_keyboard_chooses_a_folder_imports_and_views` (crates/vernicia/tests/ui.rs), `copy_imports_a_tree` (crates/vernicia-core/tests/import.rs). The UI test compares the values in the database after an import with the real helper. The helper does not read XMP yet (ARCHITECTURE.md, section 3.6).

> **REQ-MED-004 (MUST NOT)** — No crash on a damaged file.
> **Requirement:** A damaged, truncated or hostile file MUST NOT crash vernicia. The file gets a failed mark and a placeholder.
> **Acceptance:** A fuzz run of 100,000 inputs per decoder gives no crash of the main process and no hang longer than the limit of ARC-011.
> **Tests:** (partial) IT-MED-004: `it_med_004_damaged_files`, `it_med_004_png_iccp_bomb`, `it_med_004_gif_frame_over_screen`, `it_med_004_png_chunk_flood`, `it_med_004_png_first_chunk_ihdr` (crates/vernicia-helper/tests/formats.rs), `copy_imports_a_tree` (crates/vernicia-core/tests/import.rs). The first test changes bytes of a good file at random, 40 times for each format in the gate. The variable `VERNICIA_FUZZ_INPUTS` sets another count: `VERNICIA_FUZZ_INPUTS=100000 cargo test --release -p vernicia-helper --test formats damaged_files`. A run of 2,000 for each format gave no crash and no hang. The run of 100,000 is part of M4.


### 6.2 RAW and DNG

> **REQ-MED-010 (MUST)** — RAW files.
> **Requirement:** vernicia MUST decode the RAW formats of the common camera makers, and DNG.
> **Acceptance:** A set of fixture files from at least four makers decodes to a full image with the correct size.
> **Tests:** (planned) IT-MED-010

> **REQ-MED-011 (MUST)** — Samsung Expert RAW, new firmware.
> **Requirement:** vernicia MUST decode the DNG files of the Samsung Galaxy S23 Ultra Expert RAW mode that use DNG 1.7. These files have photometric interpretation 34892 (LinearRaw), 16 bits, 3 channels, compression 52546 (JPEG XL) and one strip.
> **Acceptance:** The sample files of the owner decode to a 16-bit image with the full sensor size. The result has no error. The test skips with a message when the sample files are not available (TST-011).
> **Tests:** (planned) IT-MED-011, MV-MED-011
> **Rationale:** The programs LibRaw, darktable 5.6, RawTherapee 5.13, Shotwell and ffmpeg cannot decode this format. The library rawler 0.8 decodes it according to its source. No run proves this yet.

> **REQ-MED-012 (MUST)** — Samsung RAW, old firmware.
> **Requirement:** vernicia MUST decode the DNG files of the Samsung Galaxy S22 and S23 that use lossless JPEG (compression 7).
> **Acceptance:** The sample files with compression 7 decode to a full image.
> **Tests:** (planned) IT-MED-012

> **REQ-MED-013 (MUST)** — Preview fallback.
> **Requirement:** When vernicia cannot decode the raw data of a DNG file, it MUST show the embedded JPEG preview. It MUST mark the photo as *preview only*. The Samsung files have a preview of 4000 by 3000 pixels.
> **Acceptance:** A fixture DNG with a damaged raw strip shows the preview. The mark is visible in the viewer.
> **Tests:** (planned) IT-MED-013

> **REQ-MED-014 (MUST)** — Colour of linear RAW.
> **Requirement:** For a DNG file with linear data, vernicia MUST apply the colour primaries in the file (P3 for the Samsung files). It MUST apply opcode list 2 (gain map) and the profile gain table map. The brightness MUST match the embedded preview within a tolerance.
> **Acceptance:** For each sample file, the mean encoded luminance of the decoded image differs from the camera JPEG by less than 10 percent. The test scales both images to 512 pixels on the long side. The decoded image gets the sRGB curve and the exposure of the file. The test skips with a message when the sample files are not available.
> **Tests:** (planned) IT-MED-014, MV-MED-014
> **Rationale:** Spike S1 used the sRGB curve. Sample 1 is 0.89 of the camera JPEG (11 percent darker), and is outside the limit of 10 percent. Samples 2 and 3 are in the limit (0.92 and 0.99). A better tone curve is a later item. Until then, sample 1 is a known miss. IT-MED-014 records sample 1 as an expected failure with its ratio. It is not a pass. The test fails when the ratio of sample 1 gets worse than 0.89, or when samples 2 or 3 leave the limit.

> **REQ-MED-015 (MUST)** — Decode time of RAW.
> **Requirement:** A full decode of one Samsung Expert RAW file MUST take less than 1 second on the owner's machine. The decode MAY use threads. The decode of the photo that the owner opens uses up to 4 threads, or more when a measurement shows a gain. The background pool keeps at most N helpers (ARC-030).
> **Acceptance:** The decode of each sample file in the viewer helper takes less than 1 second, measured five times. The longest time counts.
> **Tests:** (planned) IT-MED-015
> **Rationale:** Speed is more important than fewer threads. Spike S1 measured these times. rawler: 1.27 to 1.47 seconds with one thread. libjxl: about 1.2 seconds with one thread (inferred sum). rawler: about 0.56 seconds with many threads (ARCHITECTURE.md, section *Worker pool*).


### 6.3 HEIC and video

> **REQ-MED-020 (MUST)** — HEIC and HEIF.
> **Requirement:** vernicia MUST decode HEIC and HEIF photos when the library `libheif` is on the machine. When it is not on the machine, vernicia MUST show a message that names the missing library.
> **Acceptance:** With the library, a fixture HEIC file decodes. Without it, the file gets a failed mark and the message names `libheif`.
> **Tests:** (planned) IT-MED-020
> **Rationale:** The default is to link to the system library and to ship no HEVC decoder. The HEVC decoder libde265 of libheif uses threads. The ffmpeg decoder of libheif is the fallback (ARCHITECTURE.md, section *Decoding per format*).

> **REQ-MED-030 (MUST)** — Video.
> **Requirement:** vernicia MUST list videos in the grid, make a thumbnail from a frame, and play them in the viewer. The formats are MP4 and MOV (H.264 and H.265 with AAC) and WebM (VP9 and AV1 with Opus). When the system has no decoder for a video, vernicia MUST show a message.
> **Acceptance:** A fixture of each format has a thumbnail and plays with sound. A video with no system decoder shows the message.
> **Tests:** (planned) IT-MED-030, MV-MED-030
> **Rationale:** This value is a default.

> **REQ-MED-031 (MUST)** — Video metadata.
> **Requirement:** vernicia MUST read the capture date, duration, size and GPS position of a video.
> **Acceptance:** A fixture video gives these values in the database.
> **Tests:** (planned) UT-MED-031


## 7. Grid, viewer and thumbnails


### 7.1 Grid

> **REQ-VIEW-001 (MUST)** — Grid by date.
> **Requirement:** The grid MUST show the photos and videos of the library in order of capture date, newest first. The grid MUST create only the widgets for the rows of cells in view. Planned with VLT: the grid does not show locked pictures (VLT-001). In the locked view, it shows only the pictures of the open set (VLT-021).
> **Acceptance:** A library of 500,000 fixture items scrolls from the top to the end. The number of live rows of cells stays below 200. A row of cells counts as one, for each number of columns.
> **Tests:** IT-VIEW-001: `tools/test-perf.sh` (a run by hand, not in the gate) scrolls the reference library to its end and counts the live rows of cells. `entries_are_newest_first_with_the_burst_cover_only` (crates/vernicia-core/tests/grid.rs), `pages_load_around_the_view_only`, `a_list_that_follows_the_signals_has_the_new_order`, `the_view_follows_a_new_order` (crates/vernicia-viewmodel/src/grid.rs), `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, the place of the view after a trash, an undo and an import with 500,000 items), `the_grid_shows_the_library_with_thumbnails`, `delete_moves_a_photo_to_the_trash_and_undo_brings_it_back` (crates/vernicia/tests/ui.rs).

> **REQ-VIEW-002 (MUST)** — Selection.
> **Requirement:** The owner MUST be able to select one or many items with the mouse and the keyboard. The selection accepts rating, tags, delete and *Open in editor*.
> **Acceptance:** A UI test selects 10 items with Shift and arrow keys and gives them a tag. All 10 have the tag.
> **Tests:** (partial) IT-VIEW-002: `the_grid_shows_the_library_with_thumbnails`, `ten_items_selected_with_shift_go_to_the_trash` (crates/vernicia/tests/ui.rs). The second test selects 10 items and deletes them. `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs) keeps the selection and the focus after a new order. `a_second_delete_takes_only_chosen_photos` (crates/vernicia/tests/ui.rs) has the cases with an empty selection after it. `the_grid_widgets_lay_out_and_scroll` also selects with clicks and with a rubber band. A range with Shift after a rubber band starts at the item where the band started. The window has no command for a rating, a tag or *Open in editor* yet (M2).

> **REQ-VIEW-003 (SHOULD)** — Stack mark.
> **Requirement:** The grid SHOULD show a mark on a photo that has more than one version.
> **Acceptance:** A photo with two versions has the mark. A photo with one version does not.
> **Tests:** IT-VIEW-003: `rows_have_the_marks_and_the_file` (crates/vernicia-core/tests/grid.rs), `labels_have_the_marks_and_the_state` (crates/vernicia-viewmodel/src/grid.rs), `the_grid_shows_the_library_with_thumbnails` (crates/vernicia/tests/ui.rs), `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, a live cell shows and loses its marks)

> **REQ-VIEW-004 (MUST)** — Date ruler.
> **Requirement:** A ruler at the start side of the grid MUST show the dates of the rows of pictures. The start side is the left side. In a language that goes from right to left, it is the right side. The ruler MUST show the current year, month and day in bold. Below them, it MUST show the weekday and the time in a normal, dimmed weight. With high contrast, they are not dimmed. During a press (VIEW-007), the ruler shows the time axis in place of all these texts. The label next to it then has the full date and time. The current date is the date of the first picture in the first full row in view. The ruler MUST show a mark at a row where a new day, month or year starts. The labels MUST NOT cover each other. The ruler MUST be as wide as two year numbers and their space. Tags and small pictures can then get a place in it later. The ruler MUST have four styles: *Ruler*, *Calendar*, *Timeline* and *Month Bands*. The default is *Month Bands*. Each style MUST use the colours of the theme of the desktop, also in the dark theme and with high contrast. The pictures MUST NOT show a date.
> **Acceptance:** In a scroll, the bold date is always the date of the first full row in view. In each style, the mark of a month is different from the mark of a day. When two labels have no room, the label of the smaller part of the date goes. In a library of 500,000 items, the ruler reads only the rows near the view.
> **Tests:** (partial) IT-VIEW-004: `a_line_has_its_most_important_date`, `the_current_date_is_the_first_full_row`, `the_labels_and_the_bands_never_overlap`, `a_large_library_gives_the_rows_in_view_only` (crates/vernicia-viewmodel/src/ruler.rs), `the_ruler_follows_the_view`, `a_small_library_has_its_marks_at_its_rows` (crates/vernicia-viewmodel/src/grid.rs), `the_order_follows_the_language` (crates/vernicia/src/ruler.rs). No automatic test looks at the drawn ruler.

> **REQ-VIEW-005 (MUST)** — Smooth scroll.
> **Requirement:** A turn of the mouse wheel MUST move the grid smoothly and MUST NOT jump from one step to the next step. More steps of the wheel MUST join into one motion. A drag with a finger on a touch screen MUST scroll the grid with the finger. After a fast release, the grid MUST move on. With no animations in the settings of the desktop, the wheel moves the grid at once.
> **Acceptance:** After one step of the wheel, the grid shows many positions in one direction and stops at the end of the step. Another scroll stops the motion of the wheel. A drag with one finger scrolls the grid by the length of the drag and selects no picture. A tap selects a picture, and a double tap opens it.
> **Tests:** (partial) IT-VIEW-005: the unit tests of `crates/vernicia/src/glide.rs`, `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, the wheel on X11). No automatic test uses a touch screen.

> **REQ-VIEW-006 (MUST)** — Gaps between the pictures.
> **Requirement:** The gap between two pictures of the grid MUST be small. It MUST be the same in both directions and at each width of the window. When the window gets wider, only the left and the right border MUST grow, until one more picture fits.
> **Acceptance:** In each frame of a resize, each picture keeps its size and each gap is 4 pixels. The two borders differ by at most 1 pixel. With a monitor scale of 125, 150, 175 or 200 percent, each gap has the same number of pixels of the monitor. The two borders then differ by at most 7 pixels. With another scale, the gaps can differ, because a pixel of the layout is not at a full pixel of the monitor.
> **Tests:** IT-VIEW-006: `the_borders_share_the_rest`, `few_columns_stay_in_the_middle`, `a_scale_gives_equal_gaps` (crates/vernicia/src/area.rs), `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, each frame of a resize, and a permanent scrollbar)

> **REQ-VIEW-007 (MUST)** — Date ruler as a scrollbar.
> **Requirement:** The date ruler (VIEW-004) MUST also be a scrollbar for the mouse and for a finger. During a press, it MUST show the time from the newest to the oldest item. A label next to the ruler MUST show the full date and time of the current position. When the library has more rows than the ruler has pixels, the scale MUST be logarithmic from the place of the press. Near it, a small move then passes a few rows. Far away, it passes many rows. A mark MUST show the part of the library that the grid shows after a release. When the library is too long for an exact scroll, the ruler MUST end at a limit and MUST show that more items follow. The next press then starts from the new position. The normal scrollbar MUST always go over the full library.
> **Acceptance:** A press with no move does not scroll the grid. A drag to a label scrolls the grid to the date of the label, and the grid stays there after the release. A time with no item takes no room on the ruler. Each end of the library is on the ruler, or the ruler shows that more items follow.
> **Tests:** (partial) IT-VIEW-007: `the_axis_goes_both_ways`, `the_axis_goes_by_rows`, `crafted_dates_have_an_axis`, `the_labels_follow_the_scale` (crates/vernicia-viewmodel/src/ruler.rs), `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, a press and two drags with the mouse). No automatic test uses a touch screen.


### 7.2 Thumbnails

> **REQ-VIEW-008 (MUST)** — Three views of the grid.
> **Requirement:** The grid MUST have three views. In the view *Continuous*, all rows are full. In the view *Separated by Month*, each month MUST start a new row. Inside a month, all rows are full. In the view *Separated by Date*, each date MUST start a new row. More space MUST be above a row that starts a month or a date in this way. The space MUST be larger at a new month and largest at a new year. The default is *Separated by Date*. The selection, the rubber band, the keys, the date ruler, the scrollbar and the wheel MUST work in all views. A change of the view, of the size of the window or of the library MUST keep the first full row in view. A library of 500,000 items MUST have cells only near the view, in all views.
> **Acceptance:** In each frame of a scroll through 500,000 items, each cell in view is at the place of its month or its date. A key goes to the row above or below in the same column, or to the last item of a shorter row. The rubber band selects only the items that it touches.
> **Tests:** (partial) IT-VIEW-008: `a_date_starts_a_row_after_a_gap`, `each_answer_is_the_one_of_a_full_search`, `the_keys_follow_the_rows`, `a_large_library_answers_from_its_dates` (crates/vernicia-viewmodel/src/layout.rs), `a_view_with_sections_follows_a_new_order` (crates/vernicia-viewmodel/src/grid.rs), `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, each frame of a scroll, a resize and a new order, the keys and the rubber band). No automatic test uses a touch screen.

> **REQ-VIEW-009 (MUST)** — Lines of the dates.
> **Requirement:** The line of a date MUST go from the date ruler through the grid. When a date starts in the middle of a row, the line MUST go below the older pictures of this row. At the first picture of the date, it MUST go up. Then it MUST go above the pictures of the date to the end of the row. When more space is above the row of a date, its line MUST be in the middle of this space, over the full width. In the view *Separated by Month*, a line of a date that reaches this space MUST join the line of the month. The line of a month or a year MUST be different from the line of a day.
> **Acceptance:** At each scroll position, the lines are the same as in a view of the full library. When a row has the start of more than one date, each date has its step.
> **Tests:** (partial) IT-VIEW-009: `a_line_has_a_step_at_the_first_item`, `the_lines_do_not_depend_on_the_view` (crates/vernicia-viewmodel/src/layout.rs). No automatic test looks at the drawn lines.

> **REQ-VIEW-010 (MUST)** — Thumbnail cache.
> **Requirement:** vernicia MUST keep thumbnails in a cache folder outside the library (`~/.cache/vernicia`) and MUST make a missing thumbnail again from the original. A lost cache MUST NOT lose any data. Planned with VLT: the cache holds no thumbnail of a locked picture (VLT-002, VLT-023). The first new picture lock can delete the cache (VLT-010).
> **Acceptance:** A test deletes the cache. The grid shows all photos again after thumbnail generation. No file in the library changes.
> **Tests:** IT-VIEW-010: `the_grid_shows_the_library_with_thumbnails` (crates/vernicia/tests/ui.rs)
> **Rationale:** This value is a default.

> **REQ-VIEW-011 (MUST)** — Thumbnails from the cache while scrolling.
> **Requirement:** During a scroll, the grid MUST show thumbnails from the cache. The UI thread MUST NOT decode an image. A thumbnail that is not in the cache MUST NOT block the scroll. vernicia makes it in the background and the grid shows a placeholder until it is ready. The UI thread MUST NOT block for more than 50 milliseconds at any time.
> **Acceptance:** A scripted scroll over the reference library with a full cache runs at 5,000 and at 20,000 pixels each second. At 5,000 pixels each second, it shows 0 placeholders. At 20,000 pixels each second, at most 1 percent of the frames show a placeholder. Both scrolls have 0 decodes on the UI thread. A scrollbar drag can show placeholders. A scroll with an empty cache and a slow decoder (2 seconds a file) shows placeholders. The longest frame time is below 50 milliseconds in all runs.
> **Tests:** (partial) IT-VIEW-011: `tools/test-perf.sh` (a run by hand, not in the gate) measures the scroll with a full cache. With low load, the built grid showed no placeholder in twelve runs of two window sizes (ARCHITECTURE.md, section 3.4, *Grid with small gaps*). With much other load, 134 of 770 frames of one run had a placeholder. `a_scroll_above_the_decode_rate_fills_its_part_of_the_cells`, `the_end_of_a_fast_scroll_asks_for_the_view`, `a_steady_scroll_asks_one_time_for_each_thumbnail`, `any_order_of_views_and_answers_ends_with_the_view`, `a_busy_redraw_does_not_hold_the_results`, `thumbnails_for_the_view_and_the_prefetch_rows`, `the_requests_follow_the_scroll_position`, `the_scale_factor_asks_for_more_pixels` (crates/vernicia-viewmodel/src/grid.rs), `a_cancelled_hit_gets_no_answer` (crates/vernicia-core/tests/thumbs.rs), `the_grid_shows_the_library_with_thumbnails` (crates/vernicia/tests/ui.rs). No test scrolls with an empty cache and a slow decoder.
> **Rationale:** Spike S2 showed 0 placeholders at 20,000 pixels each second in one run only. That run used GL, a decode of 1 millisecond and 2 grid helpers. With Vulkan and a decode of 5 milliseconds, 36 of 180 fling frames showed placeholders. The limit for slower machines is **Unverified**. ARCHITECTURE.md, section 3.4, *Measured grid*, has the values of the built grid with Vulkan.

> **REQ-VIEW-012 (SHOULD)** — Use the embedded preview.
> **Requirement:** For a RAW file, vernicia SHOULD make the thumbnail from the embedded preview, and not from the raw data.
> **Acceptance:** The thumbnail of a Samsung DNG sample takes less than 100 milliseconds.
> **Tests:** (planned) IT-VIEW-012

> **REQ-VIEW-013 (MUST)** — Preload when the scroll stops.
> **Requirement:** When the scroll stops for 300 milliseconds, vernicia MUST load the larger image of each visible item in the background. A larger image is the stored preview, or the full image when the item is cheap to decode. vernicia scales a preloaded image to the screen size, with at most 3840 pixels on the long side, also on a 5K monitor. The preload MUST use the lowest priority. Its memory budget follows the number of visible items (columns x visible rows) at the screen size. The budget measures the decoded RGBA buffers in system memory, before and during their upload to the GPU. The budget MUST NOT be more than 4 GiB of system memory, or 8 GiB when the setting *Use more memory* is on (SET-006). The preload keeps the next photos as GPU textures. GPU memory is not in the budget. The preload MUST share the worker limit of ARC-030. The preload MUST stop within 50 milliseconds when the scroll starts again. Planned with VLT: the locked view has no preload.
> **Acceptance:** A test stops a scroll. After 300 milliseconds, the preload of the visible items starts. The preload uses at most the budget for the number of visible items. It never uses more than 4 GiB of system memory (8 GiB with SET-006 on). No preloaded image is more than 3840 pixels on the long side. The busy workers of all background work stay within ARC-030. A new scroll event stops all preload work within 50 milliseconds. The frame times in the scroll stay within PERF-001.
> **Tests:** (planned) IT-VIEW-013
> **Rationale:** The value 300 milliseconds and the shared worker limit keep the system load low. A busy machine gets no visible slowdown. A budget for each visible item lets the owner open each photo on the screen at once. Example: 70 cells of 4:3 pictures at 2560 pixels need about 1.3 GiB.

> **REQ-VIEW-014 (MUST)** — Stored preview.
> **Requirement:** vernicia MUST keep a stored preview in the cache for each item that is expensive to decode. An item is expensive in three cases. It is a RAW, HEIC, HEIF, AVIF or TIFF file. Or it is a JPEG, PNG or WebP file of more than 16 megapixels. Or its full decode takes more than 100 milliseconds. The longest edge of the preview equals the longest edge of the largest monitor. The lower limit is 2560 pixels and the upper limit is 3840 pixels. The preview is a JPEG of quality 90. vernicia makes it in the background after import. It makes it again from the original after a cache loss. Planned with VLT: a locked picture has no stored preview.
> **Acceptance:** A fixture set with one item of each kind gets one preview each. Each preview has the right size and is a JPEG. An item that is not expensive gets no preview. A test deletes the cache. The previews return in the background and no file in the library changes.
> **Tests:** (planned) IT-VIEW-014
> **Rationale:** A preview with the size of the screen shows no loss at fit-to-window. A preview of 5120 pixels takes more than 100 milliseconds to decode, which breaks VIEW-021. At 3840 pixels, the sum of the decode and the upload in spike S5 is about 78 to 101 milliseconds. The maximum is more than the 100 milliseconds of VIEW-021. The spike did not measure the two together, so the sum is **Unverified**.


### 7.3 Viewer

> **REQ-VIEW-020 (MUST)** — Viewer.
> **Requirement:** The viewer MUST show one photo or video at a time, with zoom, pan, and next and previous with the arrow keys. The escape key MUST go back to the grid.
> **Acceptance:** A UI test sends the keys. The viewer changes the item, zooms and goes back.
> **Tests:** IT-VIEW-020: `the_viewer_opens_a_photo_and_swaps_in_the_full_image` (crates/vernicia/tests/ui.rs), `next_previous_and_close`, `the_zoom_has_limits_and_resets` (crates/vernicia-viewmodel/src/viewer.rs). (planned) MV-VIEW-020

> **REQ-VIEW-021 (MUST)** — Open a photo at once.
> **Requirement:** When the owner opens a photo that the preload loaded, the viewer MUST show the full image in the next frame. This is 20 milliseconds or less after the command. For this, the preload keeps the next photos as GPU textures that the GPU drew one time (VIEW-013). GPU memory is not in the system memory budget. For any other photo, the viewer MUST show the stored preview in 100 milliseconds or less. The full image then replaces the preview. The viewer MUST NOT block the UI thread while it loads. Planned with VLT: the two time limits do not apply in the locked view, because vernicia decrypts and checks the complete file first (VLT-040).
> **Acceptance:** A test opens 100 preloaded photos. The longest time to the first full image is 20 milliseconds or less. A test opens 100 photos that the preload did not load. The longest time to the first picture is 100 milliseconds or less. The full image replaces the preview in the background.
> **Tests:** (partial) IT-VIEW-021: `the_viewer_opens_a_photo_and_swaps_in_the_full_image` (crates/vernicia/tests/ui.rs), `the_full_image_replaces_the_thumbnail` (crates/vernicia-viewmodel/src/viewer.rs). The tests check the swap. They do not measure the 20 ms and 100 ms limits.

> **REQ-VIEW-023 (MUST)** — No visible change at the swap.
> **Requirement:** At the size that fits the window, the swap from the stored preview to the full image MUST show no visible change. The mean absolute difference between the two images, scaled to the screen size, MUST be less than 1 percent of the full range.
> **Acceptance:** A test takes each fixture item that has a stored preview. It scales the preview and the full image to the screen size of the largest monitor. The mean absolute difference over all pixels and channels is less than 1 percent.
> **Tests:** (planned) IT-VIEW-023
> **Rationale:** The measure is a number that a test can check. A person cannot see a change at this level. The stored preview has at most 3840 pixels (VIEW-014). On a 5K monitor, the difference between a 3840 pixel preview and the full image is **Unverified** against the limit of 1 percent.

> **REQ-VIEW-022 (MUST)** — Metadata panel.
> **Requirement:** The viewer MUST have a panel with the file name, capture date, camera, exposure data, size, position and the versions of the photo.
> **Acceptance:** The panel shows the values of a fixture photo.
> **Tests:** IT-VIEW-022: `the_viewer_opens_a_photo_and_swaps_in_the_full_image` (crates/vernicia/tests/ui.rs), `details_of_an_item` (crates/vernicia-core/tests/grid.rs), `the_panel_has_the_values` (crates/vernicia-viewmodel/src/viewer.rs)

> **REQ-VIEW-024 (MUST)** — Transition at the open and the close of a picture.
> **Requirement:** At an open, the picture MUST move from its cell to its place in the viewer. At a close, it MUST move back to its cell. When the cell is not in view, the grid MUST show it first. When the viewer closes, the grid MUST select only the picture that the viewer showed last. When this is the picture of the open and it was selected, the selection MUST stay. A range with Shift MUST then start at the picture that the viewer showed last. The transition MUST use the image that is already there, and it MUST NOT wait for a decode. The keys and the pointer MUST work during a transition. A new action of the viewer MUST end the transition at once. With no animations in the settings of the desktop, or with the speed *Off* (SET-007), the page MUST change with no transition.
> **Acceptance:** The page changes in the same step as the action. The next frames show the picture between the cell and the viewer, in all views of the grid (VIEW-008). After a close, the cell of the last picture is in view and has the focus. This is also true when the view or the width of the window changed while the viewer was open. The key Delete then moves only the photos of this selection.
> **Tests:** IT-VIEW-024: `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, the place of the picture in each frame, changes behind the viewer, and ranges with Shift), `a_second_delete_takes_only_chosen_photos` (crates/vernicia/tests/ui.rs, the selection after a close)

> **REQ-VIEW-025 (MUST)** — Transition to the next picture.
> **Requirement:** At a change to the next or the previous picture, the new picture MUST slide in while the old one goes. With the setting *Fade* (SET-007), the pictures MUST NOT move. While an arrow key stays down, the pictures MUST change at once, with no transition. The rules of VIEW-024 for the image, the input, the settings of the desktop and the speed also apply here.
> **Acceptance:** The next picture comes from the right side, and the previous one comes from the left side. A second step during a transition shows its picture at once. While the X server repeats an arrow key, no transition runs.
> **Tests:** IT-VIEW-025: `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, both kinds, and a key that stays down)

> **REQ-VIEW-032 (MUST)** — Burst deck in the viewer (M2).
> **Requirement:** When the owner opens an item that is a burst series (LIB-046), the viewer MUST open the whole series like a deck of cards. The owner flips through the frames with the next and previous keys, and the viewer shows the position (for example "3 of 12"). The owner MUST be able to set the best frame. When the owner sets the best frame, vernicia MUST ask at once. The question is whether to delete the other frames. If the owner agrees, vernicia MUST move each other frame to the trash (LIB-012). The owner can restore them. vernicia MUST NOT delete a frame for good. If the owner does not agree, all frames stay. After the choice, the grid and a selection MUST show only the chosen frame, which is the cover. While the series still has other frames, the owner MUST have a menu item to choose a different frame as the cover. This item is not in the menu when the series has one frame only. A change of the cover MUST NOT change or move any file.
> **Acceptance:** A UI test opens a fixture series of four frames. The viewer shows "1 of 4". The next key shows "2 of 4", and the previous key goes back. The test sets frame 3 as the best frame. At once, vernicia asks whether to delete the other frames. The test answers no. The library still holds four files, and the cover is frame 3. The test repeats the choice and answers yes. Frames 1, 2 and 4 are in the trash, and frame 3 is in the library. The grid shows frame 3 only. After restore of frame 2 (LIB-012), the series has the frames 2 and 3, and the menu item to choose another cover shows. A choice of frame 2 as the cover changes the grid to frame 2, and the hash and path of both files stay the same. For a series with one frame, the menu item is absent. In each step, no original changes (LIB-010).
> **Tests:** (planned) IT-VIEW-032, MV-VIEW-032
> **Rationale:** The owner decided the flow. The owner flips through the frames and sets the best one. Then vernicia asks about the others at once. The question protects the frames, because a burst can hold a frame that the owner wants later. The trash makes each delete recoverable, as for any other delete.

> **REQ-VIEW-033 (MUST)** — Live picture in the viewer (M2).
> **Requirement:** When the owner opens a live picture (LIB-047), the viewer MUST play the clip and repeat it, with sound when the clip has sound. The viewer MUST have a control that stops the clip and a control that mutes the sound. The viewer MUST have a slider that selects the *chosen frame* of the item. The slider covers the whole clip. It marks the position of the still image of the camera when the file records one. A Samsung motion photo records it in the XMP data. The other kinds are **Unverified**. The default chosen frame is the still image of the camera when the file provides one. Else it is the first frame of the video. A missing position changes only the mark on the slider. The owner moves the slider and the viewer shows the frame at that position, with the clip stopped. When the owner accepts the frame, vernicia MUST keep the choice in its database and in the sidecar of the still file (LIB-040). The grid and the viewer MUST then show that frame in place of the still image. The choice and the reset are edits of metadata. Each one has a history entry (LIB-044), and the conflict rule of LIB-043 applies. A change of the chosen frame MUST make a new thumbnail and a new stored preview (VIEW-014). vernicia MUST NOT write a new image file for the choice, and MUST NOT change an original (LIB-010). The owner MUST be able to set the chosen frame back to the default. The decode of the clip and of each frame MUST run in the sandboxed helper (ARC-010). Take a video part that passes the import check and that the system cannot decode. The viewer then shows the still image, with a message and no slider. A damaged video part (LIB-047) gives a normal photo. It has no message, no slider and no play. The viewer MUST NOT block the UI thread for more than 50 milliseconds (VIEW-011). When the GTK setting for animations is off, the viewer MUST NOT start the clip by itself. The owner starts it with a control.
> **Acceptance:** A UI test opens a fixture live picture with sound. The clip plays and repeats. The test checks that the pipeline of the viewer has an audio sink that is not muted. The stop control stops the clip. The mute control mutes the audio sink. The check by ear is MV-VIEW-033. The test moves the slider to 2.0 seconds and accepts the frame. The grid thumbnail and the viewer show the frame at 2.0 seconds. The thumbnail and the stored preview are new. After a restart, they still show it. The history has one entry for the choice. No original changes (LIB-010), and the sidecar is the only other file that changes. After the test deletes the database, vernicia reads the choice back from the sidecar. The slider mark is at the position that the fixture records for the camera still. The test sets the frame back to the default. The grid shows the still image of the camera. A fixture that records no position for the still image has the still image as the default, and its slider has no mark. A fixture with no still image of its own has the first frame of the video as the default. Controls: a normal photo has no slider and no play control. A fixture with a cut-off video part is a normal photo after the import, with no message, no slider and no play. A fixture has a video part that passes the import check, and the system cannot decode it. The viewer shows the still image, a message and no slider. An Apple HEIC file with no MOV file is a normal photo. With the GTK setting for animations off, the clip does not start by itself, and it plays after the owner uses the play control. The longest UI block is 50 milliseconds or less.
> **Tests:** (planned) IT-VIEW-033, MV-VIEW-033
> **Rationale:** The owner decided the slider, the database choice and the repeat with sound. The owner decided that the grid shows the chosen frame. The choice is in the database and the sidecar, so vernicia writes no new image file and a lost database does not lose the choice. The owner can export the frame as a photo (VIEW-035). Autoplay with sound or motion can disturb a person.

> **REQ-VIEW-034 (MUST)** — Play in the grid (M2).
> **Requirement:** When the owner selects a live picture in the grid, the grid MUST play its clip and repeat it, without sound. Only one live picture plays at a time. When the owner selects many items, only the item with the focus plays. When the selection moves to another item, or the selection ends, the clip stops and the cell shows the chosen frame (VIEW-033). The grid MUST NOT play a live picture that is not selected. When the GTK setting for animations is off, the grid MUST NOT play. The play MUST NOT make the scroll miss the frame limits of PERF-001. The play MUST NOT use a worker of the background work (ARC-030), and the background work MUST go on during a play. The play ends at once when the selection changes or a scroll starts. The decode MUST run in the sandboxed helper (ARC-010). A clip that cannot play leaves the chosen frame in the cell, with no message.
> **Acceptance:** A UI test selects a fixture live picture. Its clip plays and repeats. The test checks that the grid pipeline has no audio output. The test selects a second live picture. The first stops and shows its chosen frame, and the second plays. At each time, at most one clip plays. A scroll start ends the play at once. The test selects 3 live pictures. Only the item with the focus plays. A normal photo and a normal video do not play by this rule. A fixture with a cut-off video part is a normal photo and stays a still cell. With the GTK setting for animations off, nothing plays. A scripted scroll over the reference library with live pictures in view meets PERF-001. With a worker limit of 1 (ARC-030), a clip plays during an import. The import ends while the clip still plays.
> **Tests:** (planned) IT-VIEW-034, IT-PERF-001 (with live pictures)
> **Rationale:** The owner wrote that the items start to play and repeat when the owner selects them. Many clips at once would load the machine and slow the scroll.

> **REQ-VIEW-035 (MUST)** — Export the chosen frame (M2).
> **Requirement:** The owner MUST be able to export the chosen frame of a live picture (VIEW-033) as a photo. The export is a separate action in the viewer. The owner chooses the target folder and the name. vernicia writes a new JPEG file there and MUST NOT overwrite a file (LIB-013). The new file is not in the library, unless the owner chooses a folder in the library. In that case, vernicia imports it as a normal photo, and it is not a part of the live picture. vernicia MUST NOT change the original files (LIB-010). The decode of the frame and the JPEG encode MUST run in the sandboxed helper (ARC-010). When the chosen frame is the still image of the camera, the export has the size of the still image. The new file has the capture date and the position of the live picture.
> **Acceptance:** A test exports the chosen frame at 2.0 seconds of a fixture. A new JPEG exists at the target path, with the size of the video frame. The mean absolute difference per channel between the JPEG and the frame that the viewer shows is 4 or less out of 255. The capture date and the position equal those of the item. The hash and times of each original are the same as before. A second export with the still image as the chosen frame has the size of the still image. An export to a name that exists keeps both files. A control: the action is not in the viewer for a normal photo.
> **Tests:** (planned) IT-VIEW-035
> **Rationale:** The owner decided that the export is a separate action. The capture date and the position keep the new photo in the correct place in the timeline and on the map.

### 7.4 Zoom

> **REQ-VIEW-030 (MUST)** — Zoom to 50 times.
> **Requirement:** The viewer MUST zoom from fit-to-window up to 50 times (5000 percent). The owner can zoom with the mouse wheel, the keyboard and a pinch gesture. Above 100 percent, the viewer MUST show pixels of the full image and MUST NOT show the stored preview as the final image. At 100 percent, 1 image pixel fills 1 screen pixel.
> **Acceptance:** A test zooms a fixture photo to 50 times. The pixels in the view equal the pixels of a full decode of the same area. While a tile loads, the viewer shows a loading mark and no stored preview as the final image.
> **Tests:** (planned) IT-VIEW-030, MV-VIEW-030

> **REQ-VIEW-031 (MUST)** — Zoom with tiles.
> **Requirement:** Above 100 percent, the viewer MUST load the image in tiles. The memory of the window process for the tiles and the pyramid of smaller levels MUST stay at 256 MiB or less. The helper keeps the full image. Its memory is not in this limit. The viewer MUST NOT block the UI thread for more than 50 milliseconds.
> **Acceptance:** A test zooms and pans a 100 megapixel fixture at 50 times. The resident memory of the window process grows by 256 MiB or less. The longest UI block is 50 milliseconds or less.
> **Tests:** (planned) IT-VIEW-031


## 8. External editors


### 8.1 Open and round trip

> **REQ-EDT-001 (MUST)** — Open in an editor.
> **Requirement:** The owner MUST be able to open the selected photo in an external program. The list of programs comes from the desktop entries of the system that handle the format. The owner can set a default program for each format.
> **Acceptance:** A UI test lists a fixture desktop entry. The chosen program starts with the file.
> **Tests:** (planned) IT-EDT-001

> **REQ-EDT-002 (MUST)** — Round trip as a new version.
> **Requirement:** vernicia MUST give the editor a working copy in a private folder and MUST NOT give the path of the original. When the editor writes a new or changed file in that folder, vernicia MUST add the result to the version stack as a new version.
> **Acceptance:** A fake editor writes a file in the working folder. The stack has the new version. The original hash stays the same.
> **Tests:** (planned) IT-EDT-002

> **REQ-EDT-003 (MUST)** — Watch the folder, not the process.
> **Requirement:** vernicia MUST detect the result by watching the working folder. It MUST NOT depend on the exit of the editor process.
> **Acceptance:** A fake editor that starts a second process and exits at once still gives a new version when the second process writes.
> **Tests:** (planned) IT-EDT-003
> **Rationale:** Some editors start a second process and exit.

> **REQ-EDT-004 (MUST)** — No save, no version.
> **Requirement:** When the editor closes and writes no file, vernicia MUST NOT add a version. It MUST delete the working copy.
> **Acceptance:** A fake editor that does not write gives no new version and no working copy.
> **Tests:** (planned) IT-EDT-004

> **REQ-EDT-005 (MUST)** — Editor output is hostile input.
> **Requirement:** vernicia MUST treat a file that an editor writes back as untrusted (B4). It MUST decode it in the helper (ARC-010) and MUST reject a file that is not a supported image.
> **Acceptance:** A fake editor writes a crafted file. vernicia rejects the file and shows a message. The stack does not change.
> **Tests:** (planned) IT-EDT-005

> **REQ-EDT-006 (MUST)** — RAW that the editor cannot open.
> **Requirement:** When no editor on the system can decode the format of a photo, vernicia MUST offer the embedded JPEG preview as the working copy. vernicia MUST say that it is a preview. An example is the JPEG XL DNG of the Samsung Galaxy S23 Ultra.
> **Acceptance:** With a fake editor that rejects the DNG, the dialog offers the preview. The version that returns is a JPEG that links to the DNG.
> **Tests:** (planned) IT-EDT-006, MV-EDT-006
> **Rationale:** Distro darktable 5.6 and RawTherapee 5.13 cannot decode this format. The offer of the preview is the default.


## 9. Map


### 9.1 Map view

> **REQ-MAP-001 (MUST)** — Photos on a map.
> **Requirement:** The map view MUST show the photos and videos that have a GPS position. Items that are close to each other MUST form a cluster with a count.
> **Acceptance:** A fixture with 1,000 positions shows clusters. A click on a cluster zooms in. A click on a single item opens it.
> **Tests:** (planned) IT-MAP-001, MV-MAP-001

> **REQ-MAP-002 (MUST)** — Items without position.
> **Requirement:** vernicia MUST NOT show an item without a GPS position on the map, and MUST NOT guess a position.
> **Acceptance:** A fixture without GPS data is not on the map.
> **Tests:** (planned) IT-MAP-002

> **REQ-MAP-003 (SHOULD)** — Filter by map area.
> **Requirement:** The owner SHOULD be able to show the grid for the area on the map.
> **Acceptance:** The action *Show in grid* lists the items in the visible area.
> **Tests:** (planned) IT-MAP-003


### 9.2 Tiles

> **REQ-MAP-010 (MUST)** — Tile source.
> **Requirement:** The map MUST get tiles from the tile server in the settings. The default is the OpenStreetMap standard tile server. The tile requests are on by default. The owner can turn them off (ARC-020).
> **Acceptance:** With a fake tile server in the settings, the requests go to that server only. With the tile setting off, there is no request.
> **Tests:** (planned) IT-MAP-010
> **Rationale:** The OpenStreetMap standard tile server has a usage policy. The details of that policy are not checked. MAP-011 to MAP-013 follow the main rules: cache, identifying user agent, no bulk download.

> **REQ-MAP-011 (MUST)** — Identify the program.
> **Requirement:** Each tile request MUST have a `User-Agent` header that names vernicia and its version, for example `vernicia/1.0`. It MUST NOT use the default user agent of a library.
> **Acceptance:** The fake tile server records the header. It names vernicia.
> **Tests:** (planned) IT-MAP-011

> **REQ-MAP-012 (MUST)** — Cache tiles.
> **Requirement:** vernicia MUST keep the tiles it gets on disk and use them again. It MUST obey the cache headers of the server.
> **Acceptance:** The same tile in the same session and after a restart gives one request.
> **Tests:** (planned) IT-MAP-012

> **REQ-MAP-013 (MUST NOT)** — No bulk download.
> **Requirement:** vernicia MUST NOT download tiles that are not in or next to the visible area. It MUST NOT download tiles in advance for a region or for an offline use.
> **Acceptance:** The fake tile server records requests for a pan over three zoom levels. Each request is for a tile in the view or one ring around it.
> **Tests:** (planned) IT-MAP-013

> **REQ-MAP-014 (MUST)** — Offline.
> **Requirement:** When the network is not available, the map MUST show the cached tiles and an empty tile for the others. It MUST NOT show an error dialog for each tile.
> **Acceptance:** With the fake server stopped, the map shows cached tiles. No dialog opens.
> **Tests:** (planned) IT-MAP-014

> **REQ-MAP-015 (MUST)** — Attribution.
> **Requirement:** The map MUST show the attribution text that the tile source requires.
> **Acceptance:** The map view shows `© OpenStreetMap contributors` for the default source.
> **Tests:** (planned) IT-MAP-015


## 10. Search


### 10.1 Search and filter

> **REQ-SRC-001 (MUST)** — Text search.
> **Requirement:** The owner MUST be able to search by text in the file name, title, tags, event name, camera and the names of people. The search ignores case and accents.
> **Acceptance:** A fixture library finds each item by one word of each field. The word `cafe` finds `café`.
> **Tests:** (planned) IT-SRC-001
> **Rationale:** Search by place name needs a lookup service. It is not part of release 1.

> **REQ-SRC-002 (MUST)** — Filters.
> **Requirement:** The owner MUST be able to filter by date range, type, camera, rating, tag, album, person, event, folder and GPS position. The type is photo or video. The owner MUST be able to combine filters. SRC-010 adds the place filter.
> **Acceptance:** A test combines three filters. The result equals the result of a reference query.
> **Tests:** (planned) IT-SRC-002

> **REQ-SRC-003 (MUST)** — Index.
> **Requirement:** vernicia MUST use a full-text index in the database. The index MUST update when metadata changes, and MUST NOT need a rebuild at each start.
> **Acceptance:** After a rating change, the next search shows the new value. The start of vernicia with 500,000 items does not rebuild the index.
> **Tests:** (planned) IT-SRC-003

> **REQ-SRC-004 (SHOULD)** — Search while typing.
> **Requirement:** The search SHOULD show results while the owner types.
> **Acceptance:** The result list changes after a pause of 150 milliseconds in the typing.
> **Tests:** (planned) IT-SRC-004

### 10.2 Place

> **REQ-SRC-010 (MUST)** — Place filter.
> **Requirement:** The owner MUST be able to filter by place. The owner chooses a map area (the visible area or a drawn rectangle) or a point with a radius in kilometres. The filter shows only items that have a GPS position inside the area or the circle.
> **Acceptance:** A fixture with known positions gives the expected items for a rectangle and for a circle. A rule decides each item on the border. An item without GPS is never in the result.
> **Tests:** (planned) UT-SRC-010, IT-SRC-010
> **Rationale:** Place name lookup is not in release 1. It needs a lookup service.

### 10.3 Semantic search

> **REQ-SRC-020 (MUST)** — Free text search with a local model.
> **Requirement:** The owner MUST be able to type a free text, for example `beach at sunset`, and get the photos that match its meaning. A local model MUST do the work on the machine. The function MUST be off until the owner installs the model (AI-010).
> **Acceptance:** With no model installed, the field says that a model is missing. vernicia sends no request to the network. With a fixture model, a query gives the fixture items for that query first.
> **Tests:** (planned) IT-SRC-020, MV-SRC-020

> **REQ-SRC-021 (MUST)** — Index for semantic search.
> **Requirement:** vernicia MUST make the data for semantic search in the background (AI-003) and keep it in the database. A new item MUST get its data without a rebuild of the rest.
> **Acceptance:** After import of 100 new items, only those 100 items get new data. The search finds them. The page shows how many items have data.
> **Tests:** (planned) IT-SRC-021

> **REQ-SRC-022 (SHOULD)** — Speed of semantic search.
> **Requirement:** A semantic search in the reference library SHOULD show the first 100 results in 1 second or less.
> **Acceptance:** A test runs 20 queries on the reference library. The longest takes 1 second or less.
> **Tests:** (planned) IT-SRC-022


## 11. Faces and people


### 11.1 Faces

> **REQ-PPL-001 (MUST)** — Local face detection.
> **Requirement:** vernicia MUST detect faces on the machine with a local model. Face detection MUST be on by default. It runs when the owner installs the model. The first start MUST offer the download of the model (AI-010). The owner MUST be able to turn face detection off in the settings.
> **Acceptance:** At the first start the offer shows. Before the owner agrees to the download, vernicia makes no face data. After the download, a fixture with known faces gives the faces. With the function off, vernicia makes no new face data.
> **Tests:** (planned) IT-PPL-001
> **Rationale:** The owner decided that face detection is on by default when the model runs locally.

> **REQ-PPL-002 (MUST)** — People.
> **Requirement:** vernicia MUST group similar faces. The owner MUST be able to name a person, accept or reject a face, and merge or split persons.
> **Acceptance:** A UI test names a group, rejects one face and merges two groups. The database shows the result.
> **Tests:** (planned) IT-PPL-002, MV-PPL-002

> **REQ-PPL-003 (MUST)** — Private face data.
> **Requirement:** Face data MUST stay in the database on the machine. When the owner deletes a person, vernicia MUST delete the face data of that person.
> **Acceptance:** After deletion, the database has no embedding for that person. The face data is not in any export.
> **Tests:** (planned) IT-PPL-003

> **REQ-PPL-004 (MUST NOT)** — No change to the photo.
> **Requirement:** Face detection MUST NOT write into any original (LIB-010).
> **Acceptance:** The hashes of the fixture files are the same after detection.
> **Tests:** (planned) IT-PPL-004


## 12. Events and stories


### 12.1 Events

> **REQ-EVT-001 (MUST)** — Automatic events.
> **Requirement:** vernicia MUST group items into events. A new event starts when the time between two items is more than 6 hours. EVT-003 adds a place rule. The owner MUST be able to rename, merge and split events.
> **Acceptance:** A fixture with known gaps gives the expected events. A merge and a split change the groups.
> **Tests:** (planned) UT-EVT-001, IT-EVT-001

> **REQ-EVT-002 (MUST)** — Events from Shotwell.
> **Requirement:** The events of an imported Shotwell library MUST stay as they are (IMP-020). The automatic grouping MUST NOT change them.
> **Acceptance:** After import and a new automatic run, the Shotwell events are the same.
> **Tests:** (planned) IT-EVT-002

> **REQ-EVT-003 (MUST)** — Place rule for events.
> **Requirement:** A new event MUST also start when the distance between two consecutive items that both have GPS is more than 50 km. An item without GPS keeps the event of the item before it, when the time rule allows it.
> **Acceptance:** A fixture with two photos 2 hours apart and 80 km apart gives two events. The same photos 10 km apart give one event. An item without GPS joins the event before it.
> **Tests:** (planned) UT-EVT-003
> **Rationale:** A trip to another city starts a new event. A walk in one city does not.

### 12.2 Trips

> **REQ-EVT-020 (MUST)** — Trips.
> **Requirement:** vernicia MUST group consecutive events that happen away from home into one trip. The home place is the centre of the largest group of items with GPS. The owner can set the home place. An event is away from home when its centre is more than 100 km from the home place. A trip lasts at least 2 calendar days. The first event that is not away from home ends the trip.
> **Acceptance:** A fixture library with a home place and a 5 day journey gives one trip with the events of the journey. A day trip of 1 day gives no trip. The owner can rename a trip and change the home place. The trips change.
> **Tests:** (planned) UT-EVT-020, IT-EVT-020
> **Rationale:** The method to find the home place is also a proposal.


### 12.3 Stories

> **REQ-EVT-010 (MUST)** — Story view.
> **Requirement:** vernicia MUST show a story for each event: a page. The page has the title, the date range, a map of the places and a selection of the photos. The story is a view only. EVT-011 adds the route and EVT-012 adds captions. In release 1, the owner cannot edit it, export it or play it as a slideshow.
> **Acceptance:** The story of a fixture event shows these parts. No edit, export or slideshow command exists.
> **Tests:** (planned) IT-EVT-010, MV-EVT-010
> **Rationale:** The default is the photos with the highest rating, then an even spread over the time. This value is a default.

> **REQ-EVT-011 (MUST)** — Route on the map.
> **Requirement:** The story MUST show the route of the event on the map. The route is a line through the GPS positions of the items in time order. When the event has fewer than 2 positions, the story has no route and shows no error.
> **Acceptance:** A fixture event with 10 positions shows a line of 10 points in time order. An event with 1 position shows no line and no error.
> **Tests:** (planned) IT-EVT-011, MV-EVT-011

> **REQ-EVT-012 (SHOULD)** — Captions from a local model.
> **Requirement:** The story SHOULD show a short caption for the event and for each selected photo. A local model makes the captions on the machine. Without the model, the story MUST show no caption and MUST show no error.
> **Acceptance:** With a fixture model, each selected photo has a caption of 20 words or less. Without the model, the story shows no caption and no error. No caption is in any original file.
> **Tests:** (planned) IT-EVT-012

> **REQ-EVT-013 (SHOULD)** — Caption order.
> **Requirement:** When the owner opens a photo that has no caption, vernicia SHOULD make its caption before all other caption jobs that have not started. A caption job that already runs is not stopped. The opened photo gets the next free job. vernicia SHOULD make the captions of the other items in the background pool at low priority (AI-003).
> **Acceptance:** With a fixture model and 100 items in the caption queue, the owner opens a photo with no caption. Its caption job is the next caption job that starts. A caption job that already ran is not stopped. With the pool full of caption jobs, a thumbnail job of an import starts before the next caption job that has not started.
> **Tests:** (planned) IT-EVT-013
> **Rationale:** Spike S3: one Florence-2 caption takes 0.53 s on the GPU and 2.2 s on the CPU. For 500,000 photos, this is about 3 days on the GPU and about 13 days on the CPU.


## 13. Classification

### 13.1 Content classes

> **REQ-CLS-001 (MUST)** — Content class.
> **Requirement:** vernicia MUST give each item a content class and a confidence value from 0 to 1. The classes are: camera photo, screenshot, wallpaper or graphic, document or receipt, meme or messenger image, and other. A local model MUST give the class. The model MUST use English class prompts. The database MUST keep the source of the class (rule, model or owner).
> **Acceptance:** With a fixture model, each fixture item gets one of the six classes with a confidence value. The database shows the source. vernicia sends no data to the network.
> **Tests:** (planned) IT-CLS-001

> **REQ-CLS-002 (MUST)** — First pass with rules.
> **Requirement:** Before the owner installs the model, vernicia MUST give a class with rules on the metadata. A file with no camera EXIF is not a camera photo. A messenger file name gives the class meme or messenger image. This class stays when the model runs (CLS-003). An exact screen size (for example 3840x2169 or 1920x1080) gives the class screenshot or wallpaper. A PNG with no EXIF is not a camera photo. A rule MUST NOT give the class camera photo to a file that has no camera EXIF.
> **Acceptance:** The test on the private sample set (CLS-007) shows these results. Each file with a camera model in its EXIF has the class camera photo. The 3 wallpapers have the class wallpaper or graphic. The messenger files have the class meme or messenger image. The rule pass uses no model.
> **Tests:** (planned) UT-CLS-002, IT-CLS-002

> **REQ-CLS-003 (MUST)** — Model replaces the rules.
> **Requirement:** When the owner installs the model, vernicia MUST classify the items again in the background (AI-003). It MUST NOT change a class that the owner set (CLS-021). It MUST NOT change the class meme or messenger image that the file name rule gave (CLS-002). For such an item, vernicia MUST keep the class of the model as a model tag (item_tag with source model, ARCHITECTURE.md section 3.3).
> **Acceptance:** After the model install, items with the source rule get the source model. An item with the source owner keeps its class. A fixture item with a messenger file name keeps the class meme or messenger image with the source rule. It has the class of the model as a model tag.
> **Tests:** (planned) IT-CLS-003
> **Rationale:** Spike S3: the messenger files of the sample set look like camera photos. The model gives them the class camera photo. vernicia keeps that class as a model tag.

### 13.2 Not a photo

> **REQ-CLS-010 (MUST)** — Hide items that are not photos.
> **Requirement:** The classes screenshot, wallpaper or graphic, document or receipt, and meme or messenger image form the group *not a photo*. The owner MUST be able to hide this group in the grid. The hide uses the class of the item as CLS-003 sets it. A messenger file that the model sees as a camera photo is hidden, because it keeps the rule class. The owner MUST be able to turn the hide off.
> **Acceptance:** A test hides the group. The grid shows only camera photos and other items. After the owner turns the hide off, all items show.
> **Tests:** (planned) IT-CLS-010, MV-CLS-010
> **Rationale:** The default is to show all items.

> **REQ-CLS-011 (MUST)** — Filter by class.
> **Requirement:** The owner MUST be able to filter the grid and the search by one class or by the group *not a photo*.
> **Acceptance:** A test filters by each class. The result equals the items with that class.
> **Tests:** (planned) IT-CLS-011

> **REQ-CLS-012 (MUST NOT)** — No automatic delete.
> **Requirement:** vernicia MUST NOT delete, move or hide an item because of its class without a command from the owner.
> **Acceptance:** A test classifies the sample set. All files are still at their paths. The grid shows all items.
> **Tests:** (planned) IT-CLS-012

> **REQ-CLS-013 (MUST)** — Move items that are not photos.
> **Requirement:** The owner MUST be able to move the items of the group *not a photo* to a folder that the owner chooses. The owner can also move a selection of them. vernicia MUST follow the safety rules of IMP-010 and MUST update the database path.
> **Acceptance:** A test moves 10 fixture items. Each item is in the new folder with the same hash. The database shows the new path. A crash at each step loses no file.
> **Tests:** (planned) IT-CLS-013

### 13.3 Tags and corrections

> **REQ-CLS-020 (SHOULD)** — Content tags.
> **Requirement:** vernicia SHOULD give each photo content tags for the scene and the objects with a local model. The search SHOULD use these tags.
> **Acceptance:** With a fixture model, a fixture photo of a beach has the tag `beach`. A search for `beach` finds it.
> **Tests:** (planned) IT-CLS-020

> **REQ-CLS-021 (MUST)** — Owner corrects a class.
> **Requirement:** The owner MUST be able to correct the class of an item. vernicia MUST keep the correction. A new model or a new rule MUST NOT overwrite a correction.
> **Acceptance:** A test corrects a class and installs a new fixture model. The class of that item stays the owner class.
> **Tests:** (planned) IT-CLS-021

### 13.4 Tests with the sample set

> **REQ-CLS-007 (MUST)** — Class tests use labelled sets.
> **Requirement:** Each acceptance test of a class MUST use two labelled sets. The first set is the private sample set (TST-015) with a label list that the owner keeps outside the repository. The second set is a class set that the team makes from public-domain or self-made images, for example screenshots of vernicia and generated documents. The class set MUST have at least 10 items for each class. It MUST stay outside git, as the other fixtures. For the model, the share of correct classes MUST be at least 95 percent for the class camera photo in each set. It MUST be at least 90 percent for each other class that has 10 or more labelled items in a set.
> **Acceptance:** The test reads the sample set and its label list through the variable of TST-015. It reads the class set and its label list through the variable `VERNICIA_CLASS_SET`. It skips a set with a message when the set is not there. The shares are at or above the limits.
> **Tests:** (planned) IT-CLS-007, MV-CLS-007
> **Rationale:** Spike S3: the 200-item pick of the private sample set has no screenshot, no document and no meme. It has only 3 wallpapers. With English prompts, 189 of 195 camera photos had the right class (96.9 percent). The team labelled these 195 items by eye. The owner's list is not the source. German prompts gave 89.2 percent and zh-TW prompts 67.7 percent. The text search stays multilingual.


## 14. Local AI models


### 14.1 Models

> **REQ-AI-001 (MUST)** — Local only.
> **Requirement:** vernicia MUST run each AI model on the machine. It MUST work with no model installed. Only the functions that need a model are off.
> **Acceptance:** With no model, the grid, viewer, search and map work. The functions that need a model say that a model is missing.
> **Tests:** (planned) IT-AI-001

> **REQ-AI-002 (MUST)** — CPU is enough.
> **Requirement:** Each AI function MUST work on the CPU. A GPU MAY make it faster.
> **Acceptance:** A test run with no GPU finishes the face detection of a fixture.
> **Tests:** (planned) IT-AI-002

> **REQ-AI-003 (MUST)** — Background and cancel.
> **Requirement:** AI work MUST run at low priority in the background, and the owner MUST be able to pause or cancel it.
> **Acceptance:** During a face run, the grid scroll meets VIEW-011. A cancel stops the run in less than 5 seconds.
> **Tests:** (planned) IT-AI-003


### 14.2 Download

> **REQ-AI-010 (MUST)** — Download only after consent.
> **Requirement:** vernicia MUST download a model only after the owner reads its name, size, source and licence and agrees. The download is part of boundary B2.
> **Acceptance:** With a local server, vernicia sends no request before the owner agrees. After the agreement, it sends one request.
> **Tests:** (planned) IT-AI-010

> **REQ-AI-011 (MUST)** — Check the download.
> **Requirement:** vernicia MUST check the SHA-256 hash of a model against a hash that is in the vernicia source. It MUST NOT install a model with a wrong hash.
> **Acceptance:** A local server sends a changed file. The model is not installed. The message says that the check failed.
> **Tests:** (planned) IT-AI-011

> **REQ-AI-012 (MUST)** — Model licence.
> **Requirement:** vernicia MUST NOT include a model in the source repository. vernicia MUST list only models whose licence lets the owner use them for personal use.
> **Acceptance:** The repository has no model file. Each listed model has a licence field and a link.
> **Tests:** (planned) UT-AI-012
> **Rationale:** The default is no model in the first build and one list entry for each function after the owner agrees.

> **REQ-AI-013 (MUST)** — Model storage.
> **Requirement:** vernicia MUST keep models in `~/.local/share/vernicia/models`. The owner MUST be able to delete each model in the settings.
> **Acceptance:** After deletion, the file is gone and the function is off.
> **Tests:** (planned) IT-AI-013
> **Rationale:** This value is a default.

> **REQ-AI-014 (MUST)** — GPU plugin download.
> **Requirement:** vernicia MUST get the GPU plugin of ONNX Runtime as a download, with the rules of a model. It MUST download the plugin only after the owner agrees (AI-010). It MUST check the SHA-256 hash of the downloaded archive against a hash that is in the vernicia source (AI-011). It MUST read the archive only after the hash check passes. It MUST set a size cap for the extracted file. It MUST extract only the one library file from the archive. It MUST write the file to a temp file, rename it, and keep it in the models folder (AI-013). It MUST refuse an archive with an entry name that has `../`. Until vernicia installs the plugin, and when the check fails, each AI function MUST run on the CPU.
> **Acceptance:** A local server sends a changed archive. The plugin is not installed, the message says that the check failed, and the AI functions run on the CPU. This is also true when the changed archive is not valid zip data, because the hash check runs before the zip read. A test archive has the right hash and holds extra entries, an oversized entry and an entry with the name `../x`. vernicia refuses it, and the models folder holds no new file. With no network, the AI functions run on the CPU, and the log has one line. With the right archive, the models folder holds only the one library file.
> **Tests:** (planned) IT-AI-014
> **Rationale:** Spike S3: the WebGPU plugin of ONNX Runtime is one library file in a Python wheel. It is not in the GitHub release and not in a Gentoo package.


## 15. Settings


### 15.1 Settings

> **REQ-SET-001 (MUST)** — Settings dialog.
> **Requirement:** vernicia MUST have a settings dialog (libadwaita preferences). The dialog sets these values: library folder, import mode, external editors, tile server and its switch. It also sets the model download switch, face detection switch, GPU switch, the switch *Use more memory* (SET-006), thumbnail cache size and language.
> **Acceptance:** A UI test finds each control by its accessible name.
> **Tests:** (planned) IT-SET-001

> **REQ-SET-002 (MUST)** — Storage of settings.
> **Requirement:** vernicia MUST keep the settings in a file `~/.config/vernicia/settings.toml`.
> **Acceptance:** After a change and a restart, the value is the same. The file exists at that path.
> **Tests:** IT-SET-002: `save_then_load_gives_the_same_values`, `a_new_folder_is_0700_and_the_file_is_0600` (crates/vernicia-core/tests/settings.rs), `path_uses_xdg_config_home`, `path_falls_back_to_home` (crates/vernicia-core/src/settings.rs)
> **Rationale:** This value is a default.

> **REQ-SET-003 (MUST)** — Bad value.
> **Requirement:** When a setting has a value that is not valid, vernicia MUST use the default and MUST show a message. It MUST NOT crash. Damage or a read error can cause a file that gives no value at all. The next save MUST then keep this file under a new name, and vernicia MUST tell the user the name. When vernicia cannot keep the file, it MUST NOT save. The message MUST then have the path of the file and tell the user what to do.
> **Acceptance:** A test file with a bad value starts vernicia with the default and a message.
> **Tests:** `a_lost_file_stays_beside_the_new_one` (crates/vernicia-core/tests/settings.rs), `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, the message). UT-SET-003: `file_with_a_bad_value_gives_the_default_and_a_message`, `oversized_file_gives_defaults_and_a_message` (crates/vernicia-core/tests/settings.rs). IT-SET-003: `a_bad_setting_and_a_missing_library_show_messages` (crates/vernicia/tests/ui.rs)

> **REQ-SET-004 (MUST)** — Defaults for safety.
> **Requirement:** The defaults MUST be: copy mode, map tiles on, and face detection on. The first start offers the model download, and vernicia downloads nothing before the owner agrees.
> **Acceptance:** A first start with no settings file shows these values. The first start shows the download offer. A local server logs no model request before the owner agrees.
> **Tests:** (partial) UT-SET-004: `defaults_are_safe` (crates/vernicia-core/src/settings.rs). The test checks the values. The download offer and the local server that logs no request are not tested.

> **REQ-SET-005 (MUST)** — GPU switch.
> **Requirement:** The owner MUST be able to turn the use of the GPU off in the settings. The default is on.
> **Acceptance:** A test turns the switch off. The start log shows the CPU for each function. No GPU call happens.
> **Tests:** (planned) IT-SET-005

> **REQ-SET-006 (MUST)** — Use more memory.
> **Requirement:** The settings MUST have a switch *Use more memory*. When it is on, the cap of the preload budget is 8 GiB of system memory in place of 4 GiB (VIEW-013, PERF-006). The default is off.
> **Acceptance:** A first start with no settings file shows the switch off. A test with the switch on and many visible items preloads more than 4 GiB and at most 8 GiB. With the switch off, the same test preloads at most 4 GiB.
> **Tests:** UT-SET-006: `the_preload_budget_follows_use_more_memory` (crates/vernicia-viewmodel/src/viewer.rs), the default in `crates/vernicia-core/src/settings.rs`. The preload of M2 adds IT-SET-006.

> **REQ-SET-007 (MUST)** — Settings of the look.
> **Requirement:** The settings dialog MUST have the style of the date ruler (VIEW-004) and the view of the grid (VIEW-008). The views are *Continuous*, *Separated by Month* and *Separated by Date*, in this order. It MUST also have the transition to the next picture (VIEW-025) and the speed of the transitions. The speeds are 120, 180 and 250 ms, and *Off*. The defaults are *Month Bands*, *Separated by Date*, *Slide* and 180 ms. A change MUST apply at once and MUST stay after a restart. A value in the settings file that is not one of the choices MUST give the default. While the dialog is open, no key and no call on the session bus MUST change the photos or the viewer behind it.
> **Acceptance:** A UI test changes each choice with the keyboard. The grid shows the new view at once. After a restart, the grid and the dialog show the same choices.
> **Tests:** IT-SET-007: `the_look_changes_at_once_and_survives_a_restart`, `delete_works_only_on_what_the_window_shows` (crates/vernicia/tests/ui.rs), `the_dialog_has_each_choice` (crates/vernicia/src/preferences.rs), `each_choice_of_the_look_reads_back` (crates/vernicia-core/src/settings.rs)


## 16. User interface


### 16.1 Windows

> **REQ-UI-001 (MUST)** — Main window.
> **Requirement:** The main window MUST have a navigation for Library, Events, Map, People and Search, and a header bar. The viewer opens in the main window.
> **Acceptance:** A UI test opens each of the five pages from the navigation.
> **Tests:** IT-UI-001: `each_switch_shows_its_page`, `alt_3_shows_the_map_page` (crates/vernicia/tests/ui.rs), `page_ids_are_unique_and_the_five_of_ui_001` (crates/vernicia-viewmodel/src/lib.rs). (planned) MV-UI-001
> **Rationale:** The default is one window. This value is a default.

> **REQ-UI-002 (MUST)** — System style.
> **Requirement:** vernicia MUST follow the light or dark style of the system.
> **Acceptance:** A test with each style shows the matching colours.
> **Tests:** (planned) MV-UI-002

> **REQ-UI-003 (MUST)** — Operate with the keyboard.
> **Requirement:** Each function MUST work with the keyboard only. The focus MUST be visible.
> **Acceptance:** A UI test does the tasks import, select, open in viewer, search and open settings with keyboard events only.
> **Tests:** (partial) IT-UI-003: `the_keyboard_chooses_a_folder_imports_and_views`, `ten_items_selected_with_shift_go_to_the_trash`, `alt_3_shows_the_map_page` (crates/vernicia/tests/ui.rs). The first test does the tasks import, select and open in viewer with key events only. The search and the settings dialog do not exist yet (M2).

> **REQ-UI-004 (MUST)** — Accessible names.
> **Requirement:** Each control MUST have an accessible name and role that the AT-SPI interface shows. An image of a photo MUST have a name that comes from its title or file name.
> **Acceptance:** An AT-SPI test walks the window tree. The test finds no control without a name.
> **Tests:** (partial) IT-UI-004: `each_control_has_a_name`, `a_bad_setting_and_a_missing_library_show_messages`, `the_items_of_the_main_menu_have_names` (crates/vernicia/tests/ui.rs). `the_grid_shows_the_library_with_thumbnails` (crates/vernicia/tests/ui.rs) checks the name, the selection and the focus of each cell of the grid. The other tests check the first window, the error message and the main menu. (planned) MV-UI-004

> **REQ-UI-005 (MUST)** — Text size.
> **Requirement:** The UI MUST stay usable when the system text size is 200 percent. No text is cut off.
> **Acceptance:** A UI test with the scale 2.0 finds each control visible and not clipped.
> **Tests:** (planned) MV-UI-005

> **REQ-UI-006 (MUST)** — Progress and cancel.
> **Requirement:** An operation that takes more than 1 second MUST show progress. An operation that takes more than 10 seconds MUST have a cancel command. Planned with VLT: the clean of the backups (VLT-030) runs with no progress, because the window must not show that a store exists (VLT-020).
> **Acceptance:** Import, thumbnail generation, face detection and model download show progress. The cancel command stops each of them.
> **Tests:** (partial) IT-UI-006: `a_cancel_stops_the_import` (crates/vernicia/tests/ui.rs), `operation_progress_and_cancel` (crates/vernicia-viewmodel/src/lib.rs). Only the import has progress and cancel. Thumbnail generation, face detection and model download are not tested.

> **REQ-UI-007 (MUST)** — Clear errors.
> **Requirement:** An error message MUST say what happened and what the owner can do. It MUST NOT show a code or a stack trace as the only text.
> **Acceptance:** Each error message in the test list has a cause and an action.
> **Tests:** (partial) UT-UI-007: `each_message_has_a_cause_and_an_action`, `a_message_shows_no_control_character` (crates/vernicia-viewmodel/src/lib.rs), `each_open_error_has_a_cause_and_an_action`, `each_path_is_clean` (crates/vernicia-viewmodel/src/library.rs). A long name in the window: `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs, feature `uitest`). The tests cover the messages that exist now. (planned) MV-UI-007


## 17. Performance


### 17.1 Reference library

The numbers in this section apply to the reference library: 500,000 photos, with thumbnails in the cache, on the owner's machine. A tool makes the reference library (TST-012).

> **REQ-PERF-001 (MUST)** — Grid scroll.
> **Requirement:** Scroll of the thumbnail grid in the reference library MUST show 60 frames each second on average. No frame MUST take more than 50 milliseconds. At 5,000 pixels each second, the grid MUST show no placeholder. At 20,000 pixels each second, at most 1 percent of the frames MUST show a placeholder (VIEW-011). With the GL renderer, these limits for missed refreshes also apply, at 5,000 and at 20,000 pixels each second. At a refresh rate of 60 Hz, the scroll MUST miss no refresh. At 144 Hz, it MUST miss at most 1 percent of the refreshes, and no frame MUST come 2 or more refreshes late. The limits for missed refreshes apply on a computer with low load. A refresh rate of 240 Hz is not a goal. These limits do not apply to a scrollbar drag. The first scroll after an install or a driver update, with no shader cache, can have one longer frame.
> **Acceptance:** A scripted scroll over the full library records the frame times. The average is 60 frames each second or more. The longest frame is 50 milliseconds or less. A scroll at 5,000 pixels each second shows 0 placeholders. In a scroll at 20,000 pixels each second, at most 1 percent of the frames show a placeholder. With the GL renderer and low load, the test also counts the missed refreshes of both scrolls. At 60 Hz, the count is 0. At 144 Hz, it is at most 1 percent of the refreshes, and no frame comes 2 or more refreshes late. The test runs with a warm shader cache.
> **Tests:** IT-PERF-001: `tools/test-perf.sh` (a run by hand, not in the gate). It exits with 1 when a limit is broken. `gl_is_the_default_renderer_and_a_set_renderer_stays` (crates/vernicia/tests/ui.rs) tests the renderer. ARCHITECTURE.md, section 3.4, *Missed refreshes*, has the measured values at 60 and 144 Hz. ARCHITECTURE.md, section 3.4, *Grid with small gaps*, has the values of twelve runs with low load. The built grid met all limits in the three runs with 2560x1440 pixels at 60 Hz. With 3840x1600 pixels at 144 Hz, it met them in five of nine runs. The other four runs missed 1.07 to 2.06 percent of the refreshes at 20,000 pixels each second. The longest frame took 16.9 milliseconds. With more load on the machine, a run can show more placeholders or less than 60 frames each second (ARCHITECTURE.md, section 3.4, *Measured grid*).
> **Rationale:** Spike S2 showed 0 placeholders at 20,000 pixels each second in one run only. That run used GL, a decode of 1 millisecond and 2 grid helpers. With Vulkan and a decode of 5 milliseconds, 36 of 180 fling frames showed placeholders. The limit for slower machines is **Unverified**. ARCHITECTURE.md, section 3.4, *Measured grid*, has the values of the built grid with Vulkan. Spike S2 kept 60 frames each second with 500,000 items in all runs.

> **REQ-PERF-002 (MUST)** — First thumbnail after import.
> **Requirement:** After an import starts, the first thumbnail MUST show in the grid within 2 seconds. This applies to a photo with an embedded preview.
> **Acceptance:** A test imports 100 Samsung DNG fixtures. The time from the start to the first thumbnail is 2 seconds or less.
> **Tests:** (partial) IT-PERF-002: `measure_thumbnail_times` (crates/vernicia-helper/tests/thumbs.rs, a run by hand, not in the gate). The test fails when the first thumbnail takes more than 2 seconds. It uses JPEG files with no embedded preview and starts at the request of the thumbnail. DNG files and an import of 100 DNG fixtures come with M2.

> **REQ-PERF-003 (MUST)** — Thumbnail rate.
> **Requirement:** vernicia MUST make at least 20 thumbnails each second from photos with an embedded preview.
> **Acceptance:** The generation of 2,000 fixture thumbnails takes 100 seconds or less.
> **Tests:** IT-PERF-003: `measure_thumbnail_times` (crates/vernicia-helper/tests/thumbs.rs, a run by hand, not in the gate). The test makes 998 thumbnails of JPEG files of 12 megapixels with no embedded preview, and it fails below 20 each second. This is the rate of 2,000 thumbnails in 100 seconds.

> **REQ-PERF-004 (MUST)** — Search time.
> **Requirement:** A text search in the reference library MUST show the first 100 results in 200 milliseconds or less (95th percentile of 100 queries).
> **Acceptance:** A test runs 100 queries. The 95th percentile is 200 milliseconds or less.
> **Tests:** (planned) IT-PERF-004

> **REQ-PERF-005 (MUST)** — Start time.
> **Requirement:** The start with a warm cache MUST show the first rows of the grid in 2 seconds or less. A cold start MUST do so in 5 seconds or less.
> **Acceptance:** A test measures the time from the process start to the first rows of the grid, five times for each case. The longest time counts.
> **Tests:** (partial) IT-PERF-005: `tools/test-perf.sh` (a run by hand, not in the gate). It drops the cached pages of the databases and the programs with no root rights. Thus no test measures a full cold start (ARCHITECTURE.md, section 3.4, *Measured grid*).

> **REQ-PERF-006 (MUST)** — Memory.
> **Requirement:** During a full scroll of the reference library, the resident memory of vernicia without the helper MUST stay below a limit. The limit is 768 MiB plus the preload budget of VIEW-013. With the default cap of the preload budget, the limit is 4.75 GiB. With the setting *Use more memory* on (SET-006), the limit is 8.75 GiB. The busy background workers MUST stay within the limit of ARC-030 at the same time. Planned with VLT: the limit does not count the decrypted file of the locked view, which has at most 1 GiB (VLT-024).
> **Acceptance:** A test records the resident memory and the number of busy background workers every second during PERF-001. The largest memory value is below 768 MiB plus the preload budget of the run, and below 4.75 GiB (8.75 GiB with SET-006 on). On a machine or cgroup with 8 logical CPUs, the number of busy workers is never above 2.
> **Tests:** (partial) IT-PERF-006: `tools/test-perf.sh` (a run by hand, not in the gate), `a_busy_redraw_does_not_hold_the_results`, `the_thumbnail_memory_is_bounded`, `large_thumbnails_keep_the_view_and_the_limit`, `a_live_cell_drops_the_pixels_that_the_store_drops` (crates/vernicia-viewmodel/src/grid.rs). The built grid meets the limit of 768 MiB (ARCHITECTURE.md, section 3.4, *Measured grid*). No run has 8 logical CPUs, a preload or a background job.
> **Rationale:** The old limit was 1 GiB with a preload budget of 256 MiB. Thus 768 MiB is for all other memory. The preload budget now follows the visible items, with a cap of 4 GiB, or 8 GiB with SET-006.

> **REQ-PERF-007 (MUST)** — UI stays alive during import.
> **Requirement:** During an import of 10,000 files, the UI thread MUST NOT block for more than 100 milliseconds.
> **Acceptance:** A test records the longest block of the UI thread during that import. It is 100 milliseconds or less.
> **Tests:** IT-PERF-007: `the_ui_answers_during_an_import_of_ten_thousand_files` (crates/vernicia/tests/ui.rs). It is a run by hand, not in the gate. The comment of the test gives the command. The test fails when the UI thread does not answer within 100 milliseconds. In the gate, `the_grid_widgets_lay_out_and_scroll` (crates/vernicia/src/main.rs) counts the cells that the grid makes when the first photos show. It measures no time. The test `ten_thousand_files` (crates/vernicia-core/tests/import.rs, ignored) prints the longest `progress()` call.

> **REQ-PERF-008 (MUST)** — Map with many items.
> **Requirement:** The map with 100,000 positions MUST show a new frame in 100 milliseconds or less when the owner pans or zooms.
> **Acceptance:** A scripted pan and zoom records the frame times. The longest is 100 milliseconds or less.
> **Tests:** (planned) IT-PERF-008

> **REQ-PERF-009 (MUST)** — Run on the sample library.
> **Requirement:** The project MUST measure one run on the private sample library (TST-015). The run records five values: the import time, the time to the first thumbnail and the time to all thumbnails. It also records the frame times of a scroll and the search time. The target of 500,000 photos stays.
> **Acceptance:** The run writes a report with these five values outside the repository. The values meet PERF-001, PERF-002 and PERF-004. The report is the first real data point.
> **Tests:** (planned) IT-PERF-009
> **Rationale:** The limits of PERF-001, PERF-002 and PERF-004 apply to the sample library too.

> **REQ-PERF-010 (MUST)** — Open time.
> **Requirement:** The time from the open command to the first picture in the viewer MUST be 20 milliseconds or less for a preloaded photo. It MUST be 100 milliseconds or less for any other photo (VIEW-021). This applies to the reference library and to the sample library. Planned with VLT: this does not apply to the locked view (VIEW-021).
> **Acceptance:** A test opens 200 photos of each kind. The 99th percentile is within the limit for each kind.
> **Tests:** (planned) IT-PERF-010

> **REQ-PERF-011 (MUST)** — Load of the preload.
> **Requirement:** During a preload, the grid scroll MUST still meet PERF-001. The preload MUST stay within its budget (VIEW-013). All background image work together MUST stay within the worker limit of ARC-030.
> **Acceptance:** A scripted scroll with start and stop cycles records frame times and busy workers. Import, thumbnails, previews and preload run at the same time. The frame times meet PERF-001. On a machine or cgroup with 8 logical CPUs, no more than 2 workers are busy at any sample.
> **Tests:** (planned) IT-PERF-011


## 18. Languages


### 18.1 Translation

> **REQ-L10N-001 (MUST)** — Translatable text.
> **Requirement:** Each text of the UI MUST be in a translation catalogue (gettext). The code MUST NOT build a sentence from pieces.
> **Acceptance:** A check tool finds no UI text outside the catalogue. A test with a pseudo-language shows only changed text.
> **Tests:** (planned) UT-L10N-001

> **REQ-L10N-002 (MUST)** — UI languages.
> **Requirement:** Release 1 MUST have the UI in English and in Traditional Chinese (zh-TW, Taiwan usage). It MUST NOT use Simplified Chinese.
> **Acceptance:** A start with each locale shows that language. No catalogue holds Simplified characters.
> **Tests:** (planned) IT-L10N-002, MV-L10N-002
> **Rationale:** This value is a default.

> **REQ-L10N-003 (MUST)** — Locale format.
> **Requirement:** vernicia MUST show dates and numbers in the format of the locale.
> **Acceptance:** A test with two locales shows two date formats.
> **Tests:** (planned) UT-L10N-003

> **REQ-L10N-004 (MUST)** — File names.
> **Requirement:** vernicia MUST handle file names with any Unicode character. It MUST also handle names that are not valid UTF-8. It MUST NOT crash and MUST NOT change the file.
> **Acceptance:** A fixture with Chinese names and one name in Latin-1 bytes imports, shows and opens. Hashes are the same.
> **Tests:** (partial) IT-L10N-004: `awkward_names` (crates/vernicia-core/tests/import.rs). The test imports Chinese names and Latin-1 bytes with the same bytes. It does not show or open them.


## 19. Packaging


### 19.1 Build

> **REQ-PKG-001 (SHOULD)** — Build from source.
> **Requirement:** The repository SHOULD list the build tools and libraries in one place, and `cargo build --workspace` SHOULD work on a machine that has them. REQ-PKG-004 sets the systems on which the build MUST work.
> **Acceptance:** The build on a clean machine with the listed packages ends with exit 0.
> **Tests:** (planned) MV-PKG-001

> **REQ-PKG-002 (MUST NOT)** — No root.
> **Requirement:** vernicia MUST NOT need root rights to run.
> **Acceptance:** A test run as a normal user in a clean home folder works.
> **Tests:** IT-PKG-002: `the_first_start_proposes_the_default_folder` (crates/vernicia/tests/ui.rs). `tools/test-ui.sh` runs it as the user, with a new home folder.

> **REQ-PKG-003 (MUST)** — Packages.
> **Requirement:** vernicia MUST have Gentoo ebuilds in the overlay `wireless-overlay`. The repository MUST give what a package needs: the licence text, a `.desktop` file, a scalable icon, AppStream metainfo and `packaging/stage.sh`. This script is the only list of the installed files of a system package. It MUST NOT need a network or a `.git` folder. It MUST put `vernicia` and `vernicia-helper` into one folder. A later release MAY have a Flatpak. Planned with VLT: a Flatpak has no permission for the signals that close the locked view, so the view shows a warning (VLT-022). The decision on this permission comes with the first published Flatpak.
> **Acceptance:** `packaging/test_stage.sh` exits 0: the file list is correct, the helper is next to the program, and `vernicia --help` exits 0 without an X or Wayland server. The ebuild installs vernicia, and the installed vernicia shows a photo.
> **Tests:** IT-PKG-003: the gate command `sh packaging/test_stage.sh` (DEVELOPING.md, section *Checks*). (planned) MV-PKG-003: the ebuild.

> **REQ-PKG-004 (MUST)** — Build outside Gentoo.
> **Requirement:** vernicia MUST build from source and MUST pass the UT and IT test tiers. The systems are Debian 13, Ubuntu 26.04, the current Fedora release, Arch Linux, and a Flatpak with the GNOME runtime. Outside Gentoo, the Rust compiler comes from rustup at the `rust-version` of the workspace. The Flatpak uses the Rust extension of the GNOME SDK. The build needs only system libraries that these systems have at or above the floors in the build notes of `ARCHITECTURE.md`.
> **Acceptance:** `tools/build-distro.sh <target>` exits 0 for each target in rootless Podman, and `flatpak-builder` builds the manifest.
> **Tests:** (planned) IT-PKG-004


### 19.2 Public repository

> **REQ-PKG-010 (MUST)** — Public export.
> **Requirement:** The public repository `wireless-cable/vernicia` MUST get its files only from an export of the development repository. The export MUST copy only files that a list names as public. It MUST stop on a file that is in no list. It MUST stop on a private term in a file, in a path or in the commit message. Each public commit MUST have a signature. The owner MUST approve each push and each tag.
> **Acceptance:** A planted private term, and a tracked file that is in no list, each stop the export with no commit. The build and the UT tier pass in an export.
> **Tests:** IT-PKG-010: the export test in the gate of the development repository. It plants each fault. (planned) MV-PKG-010: the build in the first export.

> **REQ-PKG-011 (MUST)** — Versions and public history.
> **Requirement:** The version MUST stay 0.x until the owner declares 1.0.0. The first version is 0.1.0. A release tag MUST have the form `v<major>.<minor>.<patch>` and the version of `Cargo.toml`. A public tag MUST NOT move, and the public history MUST NOT change: each export adds a commit. `Cargo.lock` MUST be in sync with the manifests in each public commit.
> **Acceptance:** The public branch `main` has each earlier public commit as an ancestor. `cargo metadata --locked` exits 0 on each public commit. Each release tag has the version of its `Cargo.toml`.
> **Tests:** IT-PKG-011: the export test of IT-PKG-010. It checks the added commit and an old `Cargo.lock`. (planned) MV-PKG-011: the first release tag.


## 20. Test strategy


### 20.1 Tiers and gate

> **REQ-TST-001 (MUST)** — Test for each requirement.
> **Requirement:** Each MUST and MUST NOT requirement MUST have at least one test identifier. A test identifier that has no test has the mark `(planned)`.
> **Acceptance:** A script lists each requirement without a Tests line. The list is empty.
> **Tests:** UT-TST-001: `each_requirement_names_tests_that_exist` (crates/vernicia-testkit/tests/requirements.rs). It also checks that each test name of a Tests line is in a file of that line.

> **REQ-TST-002 (MUST)** — Tiers.
> **Requirement:** The tests MUST use the tiers UT, IT, DT and MV as in section 1.1. UT and IT tests MUST NOT use the network except localhost, and MUST NOT use a device. The distro builds of REQ-PKG-004 MUST run the UT and IT tiers before each milestone ends and before each release.
> **Acceptance:** The UT and IT tests run in a network namespace with only the loopback interface. All pass.
> **Tests:** IT-TST-002: `no_route_to_a_public_address` (crates/vernicia/tests/it_no_route.rs)

> **REQ-TST-003 (MUST NOT)** — No real tile server in a test.
> **Requirement:** A test MUST NOT send a request to `tile.openstreetmap.org` or to any other real network host. A test uses a fake tile server on localhost.
> **Acceptance:** The network namespace of TST-002 has no route. The test run has no failed connection.
> **Tests:** IT-TST-003: `no_route_to_a_public_address` (crates/vernicia/tests/it_no_route.rs)

> **REQ-TST-004 (MUST)** — Gate.
> **Requirement:** The gate commands of `DEVELOPING.md`, section *Checks*, MUST pass before each commit on the branch `main`.
> **Acceptance:** Each gate command exits 0.
> **Tests:** IT-TST-004: the commands of `DEVELOPING.md`, section *Checks*. The team runs them before each commit on main.


### 20.2 Devices

> **REQ-TST-010 (MUST)** — Device test rule.
> **Requirement:** A device test (DT) MUST run only with the approval of the owner for that run. Each DT MUST be one script, MUST only read from the device, and MUST NOT run in the automatic gate.
> **Acceptance:** Each DT script starts with a check that asks for the approval. The gate does not call a DT script.
> **Tests:** (planned) IT-TST-010


### 20.3 Test data

> **REQ-TST-011 (MUST)** — Private test data.
> **Requirement:** The sample files of the owner and the copy of the Shotwell library of the owner MUST NOT go into git. A test that needs them MUST read them from a folder that the owner names. It MUST use a copy in a folder outside the repository. It MUST skip with a message when the data is not there. A test MUST NOT open the live Shotwell database.
> **Acceptance:** The command `git ls-files` lists no sample file and no Shotwell file. A test run with no sample data skips the tests and exits 0.
> **Tests:** IT-TST-011: `samples_skip_when_unset` (crates/vernicia-testkit/tests/fixtures.rs). UT-TST-011: `the_repository_has_no_photo_and_no_database` (crates/vernicia-testkit/tests/requirements.rs)

> **REQ-TST-012 (MUST)** — Reference library.
> **Requirement:** The project MUST have a tool that makes the reference library of 500,000 photos with thumbnails from synthetic data, outside the repository. The tool MUST need no private data.
> **Acceptance:** The tool runs on a clean machine and makes a library of 500,000 items that the performance tests use.
> **Tests:** (partial) IT-TST-012: `the_reference_library_opens_with_a_full_cache`, `a_used_folder_and_a_work_tree_are_refused` (crates/vernicia-testkit/tests/reflib.rs). The test makes 2,000 photos. A run by hand makes the 500,000 photos with the same checks. `tools/test-perf.sh` uses that library.

> **REQ-TST-013 (MUST)** — Fixture library and fault injection.
> **Requirement:** The tests of the safety requirements (LIB-010, IMP-010 to IMP-015) MUST use a fixture library outside the work tree. They MUST include a crash, a full disk, a cancel and a name collision. Planned with VLT: this also applies to VLT-003, VLT-004 and VLT-030.
> **Acceptance:** Each of these four cases has a test that checks the hashes of all files.
> **Tests:** IT-TST-013: `crash_at_each_step`, `full_disk_stops_cleanly`, `full_inodes_stop_at_the_day_folder`, `cancel_leaves_no_half_state`, `cancel_stops_a_large_file`, `name_collisions` (crates/vernicia-core/tests/import.rs). Each test calls `check_hashes`, which compares the hash of each source and each library file.

> **REQ-TST-014 (MUST)** — UI tests are private.
> **Requirement:** UI tests MUST run on a private bus and a virtual X server. They MUST NOT reach the screen or the session bus of the owner.
> **Acceptance:** The test script clears the screen and bus variables and sets its own. A test run does not open a window on the owner's screen.
> **Tests:** IT-TST-014: `no_desktop_screen_or_session_bus`, `no_system_bus` (crates/vernicia/tests/sandbox.rs)

> **REQ-TST-015 (MUST)** — Private sample tier.
> **Requirement:** A test that needs the private sample library MUST read its folder from the environment variable `VERNICIA_SAMPLES`. A test that needs the RAW sample folder MUST read it from the environment variable `VERNICIA_SAMPLES_RAW`, with the same rules. It MUST skip with a clear message when the variable is not set. It MUST NOT write to that folder. The hashes of all files in it MUST stay the same after a test run. A file name of the sample set MUST NOT appear in the repository.
> **Acceptance:** A run without the variable skips all sample tests and exits 0. A run with the variable passes. A hash list of the sample folder is equal before and after the run. `git grep` finds no sample file name.
> **Tests:** (planned) IT-TST-015

## 21. Locked pictures

**Status: approved.** The store and the window are built in part (ARCHITECTURE.md, section 3.12, *Built store* and *Window*). The commands of the window are off in a normal build. A sentence with the mark "Planned with VLT" in another section has the same status.

These terms apply here and in ARCHITECTURE.md, section 3.12:

| Term | Meaning |
|---|---|
| Store | The folder `.vernicia/vault` in the library folder. It holds only encrypted files. |
| Lock a picture | Move an item from the library into the store |
| Unlock for good | Move an item from the store back into the library |
| Picture lock | A group of locked pictures with its own password and its own key. A store can have many picture locks. The window calls it "lock". |
| Slot file | The small encrypted file that holds the key of one picture lock. A dummy slot file looks the same and belongs to no picture lock. |
| Locked view | The window while it shows the items of one picture lock in place of the library |
| Close the locked view | Go back to the library and forget the key. No item moves. |

A locked picture is not a hidden picture. The hidden mark (LIB-006) is a value in the database and protects nothing.


### 21.1 Lock and unlock

> **REQ-VLT-001 (MUST)** — Lock pictures.
> **Requirement:** The owner MUST be able to select items in the grid and lock them with a password. The password dialog takes the password of a picture lock that exists, or makes a new one (VLT-010). An item is in one picture lock only. vernicia MUST move each locked item into the store. When the slot file of the picture lock is gone or changed, vernicia MUST NOT lock more items with it. The recovery key does not work here, only in the dialog that opens the locked view. The grid, the search, the map, the albums and the events MUST NOT show a locked item. All files of an item move together: each version, each sidecar and the parts of a live picture. For a burst series, all frames move. An item in the trash cannot be locked. The owner MUST be able to cancel. A cancel ends after the current entry of the grid, thus never inside a burst.
> **Acceptance:** A test locks a photo with two versions and a sidecar, and a burst of three frames. No view of the library shows them. Each of their files is gone from its library path. After the password, the locked view shows the two entries. A test cancels a run of 10 entries, one of them a burst. Each entry is then complete in the library or complete in the store. A control item that the test did not lock stays in the grid. In one more run, the test deletes the slot file before the first item moves. No item moves, and a message tells it.
> **Tests:** (partial) IT-VLT-001: `a_lock_and_an_unlock_give_the_item_back`, `a_burst_moves_together`, `an_unclear_sidecar_stays`, `items_that_cannot_move_change_nothing`, `a_folder_on_another_mount_is_refused`, `an_edit_or_the_trash_during_a_lock_is_refused` (crates/vernicia-core/src/vault/moves/tests.rs), `a_live_picture_goes_into_a_lock_and_back` (crates/vernicia-helper/tests/motion.rs). `a_picture_goes_into_a_new_lock_and_shows_only_there` (crates/vernicia/tests/ui/vault.rs), `a_dialog_never_acts_on_another_library` (crates/vernicia/tests/ui/vault.rs). The command is off in a normal build.

> **REQ-VLT-002 (MUST NOT)** — No readable trace in the files of vernicia.
> **Requirement:** After a lock and the clean of the backups (VLT-030), the files of vernicia MUST NOT hold readable data of a locked item. These are the files in the library folder, the cache folder and the state folder. This covers the picture, the thumbnail, the name, the capture date, the position, the title, the tags, the names of people and the history. It also covers the free pages and the write-ahead log of each database. The requirement accepts these traces, and the limits page names the first one (VLT-041):
> - The existence of the store, the count of its files, their sizes and the time of each lock.
> - The backups that vernicia cannot clean (VLT-031).
> - The SHA-256 hash of the file in the list of LIB-016.
> - The name of an album, also an empty one. The name of a tag, person, event or trip that another item has too.
> - The path of the source folder of an import, and an empty date folder.
> - The temp files in a folder that a rebuild of the database set aside (LIB-048).
>
> **Acceptance:** A fixture item has a unique marker in each value. Before the lock, a scan of the library folder, the cache folder and the state folder finds each marker. This is the control. After the lock and the clean, the same scan finds only the accepted traces. The scan reads the raw bytes of each file. For the capture time, the position and the perceptual hash, it looks for the bytes that SQLite stores.
> **Tests:** (partial) IT-VLT-002: `a_deleted_item_leaves_no_value`, `the_work_before_the_first_lock_removes_old_values`, `an_open_reader_stops_only_the_checkpoint` (crates/vernicia-core/tests/old_text.rs), `a_deleted_thumbnail_leaves_no_bytes` (crates/vernicia-core/tests/thumbs.rs), `no_trace_stays_after_a_lock` (crates/vernicia-core/src/vault/moves/tests.rs), `the_tree_of_the_places_keeps_no_old_place`, `a_kill_before_the_places_go_leaves_a_sign`, `a_backup_of_each_version_is_clean` (crates/vernicia-core/src/vault/moves/tests/clean.rs).

> **REQ-VLT-003 (MUST)** — No loss at a lock.
> **Requirement:** vernicia MUST NOT delete a plain file before the store has a complete copy of it. vernicia MUST read the finished copy back, decrypt it and compare its SHA-256 hash with the plain file. A plain file that differs from the copy MUST stay, also after a crash, and a message MUST name it. A crash, a full disk, a cancel or a name collision MUST NOT lose a file.
> **Acceptance:** A test kills vernicia at each step and at 200 random points. After each restart, each fixture file is complete as a plain file, or as a file of the store that decrypts to the same hash. In a test with a full disk and a test that changes the source during the lock, the plain file stays. A test kills vernicia after the read back, puts other bytes at the path of the plain file and starts vernicia again. The file with the other bytes stays, and a message names it. A second process that starts during a lock deletes nothing. In a control, the test damages the copy before the read back. The lock then stops, and the plain file stays.
> **Tests:** (partial) IT-VLT-003: `a_full_disk_leaves_the_store_as_it_was`, `a_damaged_file_gives_no_data`, `a_kill_during_a_write_leaves_no_half_file`, `a_write_never_replaces_and_leaves_nothing_after_an_error` (crates/vernicia-core/src/vault/tests.rs). `a_kill_at_each_step_loses_no_file`, `the_recovery_follows_its_table`, `a_full_disk_loses_no_file`, `a_changed_or_missing_plain_file_stops_the_lock`, `a_lost_slot_file_stops_the_lock`, `random_works_with_kills_lose_no_file`, `a_change_during_the_lock_deletes_no_plain_file`, `the_flushes_are_in_order`, `the_recovery_flushes_in_order`, `a_failed_flush_before_the_delete_stops_the_lock`, `the_recovery_deletes_nothing_after_a_change_of_the_slot_files`, `a_lock_with_no_plain_file_left_ends_after_a_change_of_the_slot_files`, `the_way_out_needs_no_open_store`, `a_row_that_does_not_fit_its_item_deletes_nothing`, `a_missing_folder_or_a_locked_folder_waits`, `a_second_process_waits_or_stops` (crates/vernicia-core/src/vault/moves/tests.rs). `an_unfinished_lock_has_a_way_out` (crates/vernicia/tests/ui/vault.rs), `a_close_during_a_lock_leaves_each_picture_in_one_place`, `a_recovery_that_cannot_run_shows_the_library` (crates/vernicia/tests/ui/vault.rs), `a_stop_of_the_recovery_keeps_the_row` (crates/vernicia-core/src/vault/moves/tests.rs). A stop or a close: `a_stop_after_a_message_gives_it_again` (crates/vernicia-core/src/vault/moves/tests.rs), `a_close_in_the_middle_of_a_file_keeps_the_picture`, `a_library_with_a_long_recovery_closes` (crates/vernicia/tests/ui/vault.rs).

> **REQ-VLT-004 (MUST)** — Unlock for good.
> **Requirement:** The owner MUST be able to move items out of the store for good. Each file MUST get back its bytes, its path, its modification time and its permissions. The metadata, the albums and the history of the item MUST come back. LIB-013 applies when another file has the name. An album comes back to the item also when the owner gave it a new name. An album that the owner deleted in the meantime does not come back.
> **Acceptance:** A test locks an item with a rating, a tag, a title, an album, a sidecar and three history entries. Then it unlocks the item for good. The hash, path, modification time and permissions of each file are the same as before the lock. The metadata and the history are the same. A second run has another file at the old path, and both files exist after it. A kill at each step leaves each file complete in the store or in the library.
> **Tests:** (partial) IT-VLT-004: `a_lock_and_an_unlock_give_the_item_back`, `a_kill_at_each_step_loses_no_file`, `a_taken_name_gets_a_number`, `a_damaged_store_file_stops_the_unlock`, `an_unlock_tells_about_the_place_of_the_folder`, `a_stopped_unlock_leaves_no_new_folder`, `an_album_comes_back_by_its_id_and_time`, `a_name_that_is_not_utf8_comes_back` (crates/vernicia-core/src/vault/moves/tests.rs). `an_unlock_from_the_view_takes_whole_entries` (crates/vernicia-core/src/vault/moves/tests/locked_view.rs), `an_unlock_for_good_brings_the_picture_into_the_library` (crates/vernicia/tests/ui/vault.rs). The command is off in a normal build.

> **REQ-VLT-005 (MUST)** — Post-quantum encryption in a standard format.
> **Requirement:** vernicia MUST encrypt with the `age` file format and MUST NOT use a format or a cipher of its own. The key of each file MUST be wrapped with the hybrid recipient of `age` (ML-KEM-768 with X25519). A future quantum computer that breaks X25519 then does not open a copied store.
> **Acceptance:** Each picture file of the store has the recipient type `mlkem768x25519`. The standard tool `age` 1.3.0 or later opens a fixture file of the store with the recovery key. The output has the hash of the original. It also opens the file with only the slot file and the password. An `age` file with the plain X25519 recipient in the store gives an error. `cargo deny check licenses` exits 0.
> **Tests:** (partial) IT-VLT-005: `the_recorded_store_opens` (crates/vernicia-core/tests/vault.rs). `hostile_picture_files_give_an_error` (crates/vernicia-core/src/vault/tests.rs) has the file with the older recipient. In a run by hand, `age` 1.3.1 opened the recorded store with the recovery key, and with only the slot file and the password.
> **Rationale:** The owner wants a post-quantum format. A standard format lets the owner open the pictures without vernicia. ARCHITECTURE.md, AD-31, has the choice and its risks.

> **REQ-VLT-006 (SHOULD)** — No new import of a locked picture.
> **Requirement:** An import SHOULD skip a file that has the same bytes as a locked picture. The report SHOULD list it as "deleted before" (LIB-016). It SHOULD NOT say that the picture is locked. After *Import anyway*, *Forget deleted imports* or a rebuild of the database (LIB-048), such a file imports as a plain photo.
> **Acceptance:** A test imports a file, locks it and imports it again. The import skips it, and the report has no word about the store. A control file with other bytes imports.
> **Tests:** (partial) IT-VLT-006: `the_bytes_of_a_locked_picture_are_not_imported_again` (crates/vernicia-core/src/vault/moves/tests.rs).


### 21.2 Passwords

> **REQ-VLT-010 (MUST)** — New picture lock.
> **Requirement:** The owner MUST be able to make a new picture lock at any time from the dialog that locks pictures. The owner types the new password two times. A password MUST have 12 characters or more. The page MUST recommend a phrase of several words. The last page offers the recovery key (VLT-014). vernicia MUST always add a new slot file. It MUST NOT delete a slot file, and it MUST NOT replace one that the owner did not open. A picture lock with no picture stays. The first new picture lock also makes the store and shows the limits (VLT-041). It deletes a thumbnail cache of an older version of vernicia, and vernicia makes the thumbnails again in the background. With 16 slot files or more, vernicia makes no new picture lock, and a message says so. An empty picture lock and a dummy also use one of the 16 places.
> **Acceptance:** The page refuses a password of 11 characters and two different entries. It accepts a password of 12 characters. A test makes three picture locks, each at another time and in the normal view. After each one, the bytes of each older slot file are the same. A stop before the end of the first one leaves no store. A stop before the end of a later one leaves the store as it was. With 16 slot files, the message shows, and no file changes. With 20 slot files, each password still opens its picture lock.
> **Tests:** (partial) IT-VLT-010: `only_an_unfinished_store_is_deleted`, `a_failed_flush_still_gives_the_lock`, `a_file_system_without_locks_gives_an_error`, `passwords_have_12_characters_or_more`, `three_locks_are_independent`, `the_limit_stops_a_new_lock_and_no_try`, `a_kill_in_the_first_lock_leaves_no_store_or_a_complete_one`, `a_kill_in_a_later_lock_changes_no_other_lock` (crates/vernicia-core/src/vault/tests.rs). The work before the first picture lock: `the_first_lock_does_the_work_before_the_store`, `a_kill_at_each_step_leaves_a_complete_database`, `a_failed_write_leaves_a_complete_database`, `a_cancel_leaves_a_complete_database`, `a_writer_in_another_process_gives_busy`, `a_kill_after_the_delete_of_the_cache_leaves_no_store`, `a_restored_or_rebuilt_database_gets_the_work_again`, `the_work_runs_one_time_for_all_connections` (crates/vernicia-core/tests/old_text.rs), `an_old_cache_opens_and_the_first_lock_renews_it`, `a_cache_that_is_off_stops_the_first_lock_only_with_a_file` (crates/vernicia-core/tests/thumbs.rs). The dialog: `a_picture_goes_into_a_new_lock_and_shows_only_there` (crates/vernicia/tests/ui/vault.rs), `a_cancel_of_a_new_lock_tells_that_the_saved_key_opens_nothing` (crates/vernicia/tests/ui/vault.rs).

> **REQ-VLT-011 (MUST)** — The password chooses the picture lock.
> **Requirement:** The dialog asks only for a password. The password MUST open the picture lock that it belongs to. No screen and no message MUST list the picture locks or give their number. A wrong password MUST show the message "The password is not correct." and MUST open nothing. vernicia MUST try the password on all slot files at the same time, so that a try takes about as long as one slot file. It MUST end all tries before it shows a result. When the computer has too few cores or too little free memory, vernicia tries fewer slot files at the same time. With more than 16 slot files, it tries them in groups. The dialog then takes longer, but the try MUST NOT fail. The tries are foreground work and can be cancelled. When a password opens two picture locks, vernicia MUST open one of them and MUST show a message. The message says that a second lock has this password, and that a change of the password makes it reachable. This is the only message that tells of another picture lock. During the unlock, the progress MUST NOT show a total, because a total would show how many other pictures the store has.
> **Acceptance:** A test makes three picture locks. Each password opens its own pictures. For each password and for a wrong one, the count of tried slot files equals the count of slot files. A test with a limit of one core and little free memory opens the same picture lock and tries one slot file at a time. No text has a number of picture locks, and the progress has no total. The test then copies a slot file with the same password from another store into this one. The message shows. After a change of the password, the new password opens one picture lock and the old password opens the other one.
> **Tests:** (partial) IT-VLT-011: `a_password_has_the_nfc_form`, `a_cancel_stops_the_tries`, `three_locks_are_independent`, `the_limit_stops_a_new_lock_and_no_try`, `two_locks_with_one_password_give_the_mark`, `the_count_of_tries_follows_cores_and_memory`, `all_jobs_run_with_the_given_count_at_the_same_time` (crates/vernicia-core/src/vault/tests.rs). The dialog: `a_picture_goes_into_a_new_lock_and_shows_only_there` (crates/vernicia/tests/ui/vault.rs), `only_one_text_tells_of_another_lock` (crates/vernicia-viewmodel/src/vault.rs). `two_locks_with_one_password_give_the_mark` also has the change of the password.

> **REQ-VLT-012 (MUST)** — Many independent picture locks.
> **Requirement:** The owner MUST be able to have many picture locks, each with its own password, key and recovery key. All have the same functions and texts, and none is special. vernicia MUST NOT show in the view of one picture lock that another one exists, except by the message of VLT-011. An operation in one picture lock MUST NOT change or delete a file of another one. The store MUST have 2 to 5 dummy slot files from its start, a random number. All slot files MUST have the same size and the same modification time. Thus one copy of the store does not show which slot files are real. It shows only a range for their number. A store with one picture lock has 3 to 6 slot files, and 3 files mean exactly one picture lock. ARCHITECTURE.md, section 3.12, has the range for each count.
> **Acceptance:** A test makes three picture locks with two photos each. It does a full cycle in each of the three. The cycle is a lock, a view, an unlock for good and a password change. Then comes a new password from the recovery key. After each operation, each file of the two other ones has the same bytes, and their passwords still open them. The controls and texts of the three views are the same. In 50 new stores with one picture lock, each count from 3 to 6 occurs, and no other count. All slot files have the same size and modification time. The times are also equal at the next open after a kill in the last step of a new picture lock.
> **Tests:** IT-VLT-012: `three_locks_are_independent`, `a_new_store_has_3_to_6_slot_files`, `processes_make_locks_at_the_same_time`, `a_kill_in_a_later_lock_changes_no_other_lock` (crates/vernicia-core/src/vault/tests.rs). The full cycle: `a_full_cycle_in_one_lock_changes_no_file_of_another_one` (crates/vernicia-core/src/vault/moves/tests/locked_view.rs). The controls and texts: `the_views_of_three_locks_are_the_same` (crates/vernicia/tests/ui/vault.rs).
> **Rationale:** The owner can fill one picture lock with harmless pictures and show it to a person who asks for the password. This helps only against a person who does not know vernicia (VLT-041).

> **REQ-VLT-013 (MUST)** — Change of a password.
> **Requirement:** In the locked view, the owner MUST be able to change the password of the open picture lock. The rules of VLT-010 for a password apply. When the new password already opens a picture lock, vernicia MUST refuse it with the text "Choose another password." The same applies to a new picture lock. The change MUST replace only the slot file that the old password opened. The picture files stay the same. vernicia MUST tell the owner that a copy of the old store still opens with the old password.
> **Acceptance:** After a change, the old password fails and the new password opens the picture lock. Each picture file and each other slot file has the same bytes as before. The password of another picture lock gives the text, for a change and for a new picture lock, and no file changes. After a kill at each step, the old or the new password opens the picture lock.
> **Tests:** IT-VLT-013: `a_password_in_use_is_refused`, `a_change_of_a_password_replaces_only_its_slot_file`, `a_kill_during_a_change_leaves_one_password` (crates/vernicia-core/src/vault/tests.rs). The window: `the_locked_view_changes_the_password` (crates/vernicia/tests/ui/vault.rs).

> **REQ-VLT-014 (MUST)** — Recovery key.
> **Requirement:** Each new picture lock MUST offer its own recovery key. The owner can decline it. Before a decline, the page MUST say that a forgotten password then loses the pictures for good. When the owner accepts, the page shows the key, and the owner can save it to a file. vernicia refuses a file in the library folder. The dialog that opens the locked view MUST accept the recovery key in place of the password. After that, the owner can set a new password. vernicia then adds a slot file and MUST tell the owner that the old password still opens the picture lock. The text also says what to do when another person knows the old password. The owner then unlocks the pictures for good and locks them again with a new lock. When a recovery key opens no picture, a message MUST say so. vernicia cannot know whether the key is wrong or the picture lock is empty. vernicia MUST NOT keep a readable copy of the key.
> **Acceptance:** A test makes two picture locks with a recovery key each. Each key opens the pictures of its own picture lock. After the test deletes the slot file of the first one, its key still opens it. A new password then works, and all other slot files have the same bytes. A key with one wrong character, and a correct key of an empty picture lock, open nothing and give a message. A test that declines the key gets a picture lock that works. A scan of all files of vernicia does not find a key.
> **Tests:** (partial) IT-VLT-014: `a_recovery_key_opens_and_gets_a_new_password` (crates/vernicia-core/src/vault/tests.rs). The dialog: `a_picture_goes_into_a_new_lock_and_shows_only_there` (crates/vernicia/tests/ui/vault.rs), `a_cancel_of_a_new_lock_tells_that_the_saved_key_opens_nothing` (crates/vernicia/tests/ui/vault.rs). The new password from the key: `a_view_by_the_recovery_key_adds_a_password` (crates/vernicia-core/src/vault/moves/tests/locked_view.rs), `a_recovery_key_gives_a_new_password` (crates/vernicia/tests/ui/vault.rs). No file dialog: `a_portal_that_refuses_gives_a_message` (crates/vernicia/tests/ui/desktop.rs). A late save: `a_late_save_does_not_count_for_the_next_key` (crates/vernicia/tests/ui/vault.rs).


### 21.3 Locked view

> **REQ-VLT-020 (MUST)** — Entry in the main menu.
> **Requirement:** The last section of the main menu MUST have the commands to lock the selected pictures and to open the locked view. The two commands and their first dialog are the same with and without a store. No other part of the normal window MUST show that a store exists. The message of VLT-031 is the only exception. The clean of the backups shows no progress.
> **Acceptance:** A UI test finds the two commands in the main menu. In a library with a store, no other control and no text of the normal window differs from a library without a store. The first dialog of each command is also the same. The test has no backup that gives the message of VLT-031.
> **Tests:** (partial) IT-VLT-020: `a_picture_goes_into_a_new_lock_and_shows_only_there` (crates/vernicia/tests/ui/vault.rs). The commands are off in a normal build.

> **REQ-VLT-021 (MUST)** — Locked view in place of the library.
> **Requirement:** After the correct password, the grid MUST show the items of that picture lock and no other item. A lock button with a text MUST be at the top of the window, in a strong colour, until the locked view closes. The button and a keyboard shortcut close the view. The view lets the owner look at the pictures, unlock them for good and change the password. One picture lock is open at a time. To move a picture to another picture lock, the owner unlocks it for good and locks it again. The view has no import, edit, trash, export, copy, drag to another program or external editor.
> **Acceptance:** A UI test opens the view. AT-SPI shows the lock button and the items of the picture lock, and no other item. After the button, AT-SPI shows the library and no locked item. The test finds none of the missing commands.
> **Tests:** (partial) IT-VLT-021: `the_view_has_only_the_items_of_its_lock`, `equal_paths_and_bursts_open` (crates/vernicia-core/src/vault/moves/tests/locked_view.rs). The window: `a_picture_goes_into_a_new_lock_and_shows_only_there` (crates/vernicia/tests/ui/vault.rs), `the_locked_view_takes_no_import_and_closes_with_the_window` (crates/vernicia/tests/ui/vault.rs), `a_close_of_the_view_leaves_no_text_of_a_picture`, `a_close_during_an_unlock_waits_for_its_end` (crates/vernicia/tests/ui/vault.rs). The change of a password is not built.

> **REQ-VLT-022 (MUST)** — Automatic close.
> **Requirement:** vernicia MUST close the locked view at each signal of ARCHITECTURE.md, section 3.12, and when the window closes. These signals tell that the screen locks or that the computer suspends. There is no timer. An unlock for good that runs MUST NOT delay the close. A lock of pictures that runs MUST stop before a suspend. When vernicia cannot get the signals of the desktop, the locked view MUST say that it does not close by itself. This also applies to a Flatpak with no permission for the signals. Some screen lockers send no signal, and vernicia cannot find that out.
> **Acceptance:** On a private bus with a fake login service, a test sends each signal of the screen lock and the suspend signal. The test also closes the window in one more run. After each signal, the library shows, the key is gone, and no helper process of the locked view runs. For the suspend, vernicia lets the fake service continue only after the close. The test also sends the suspend signal while a large file decrypts for an unlock for good. The close does not wait for the end of the file. A control client that ignores the signal keeps the service waiting. A run with no login service shows the warning.
> **Tests:** IT-VLT-022: `the_locked_view_takes_no_import_and_closes_with_the_window` (crates/vernicia/tests/ui/vault.rs), `each_signal_of_the_desktop_closes_the_view`, `without_a_login_service_the_view_has_a_warning`, `a_screen_lock_closes_the_dialog_with_the_key`, `a_lock_stops_before_a_suspend_and_not_at_a_screen_lock`, `a_suspend_does_not_wait_for_a_large_unlock`, `a_suspend_waits_for_the_last_read_of_the_view`, `a_view_waits_for_the_login_service`, `an_unlock_that_hangs_ends_the_program` (crates/vernicia/tests/ui/desktop.rs).

> **REQ-VLT-023 (MUST NOT)** — No plain data from the locked view.
> **Requirement:** The locked view MUST NOT write a decrypted picture, thumbnail or value to the disk. vernicia MUST NOT log a name, a path, a date or a hash of a locked item. vernicia MUST NOT write a core file.
> **Acceptance:** A test opens the view, looks at each photo at full size, zooms and closes the view. The scan of VLT-002 finds no marker, and the log has no marker. In the locked view, the process is not dumpable (`PR_GET_DUMPABLE` gives 0), and a crash leaves no core file. In a control run with the normal state, it is dumpable.
> **Tests:** (partial) IT-VLT-023: `an_open_view_leaves_no_plain_byte`, `a_close_ends_the_queries_and_the_reads_and_then_drops_the_key`, `a_close_does_not_wait_for_ever` (crates/vernicia-core/src/vault/moves/tests/locked_view.rs), `the_helper_reads_a_locked_picture_from_sealed_memory`, `a_close_ends_a_helper_that_works`, `the_log_has_no_line_of_a_helper_of_the_view` (crates/vernicia-helper/tests/locked_view.rs), `a_sealed_input_has_no_path_and_no_way_to_change` (crates/vernicia-platform/src/outbuf.rs). The window: `a_picture_goes_into_a_new_lock_and_shows_only_there` (crates/vernicia/tests/ui/vault.rs), `a_view_that_does_not_close_shows_no_picture_and_ends_the_program` (crates/vernicia/tests/ui/vault.rs). The dumpable flag and the core limit: `each_signal_of_the_desktop_closes_the_view` (crates/vernicia/tests/ui/desktop.rs). No test makes a crash.

> **REQ-VLT-024 (MUST)** — Very large files.
> **Requirement:** The locked view keeps a decrypted file in memory. For a file of more than 1 GiB, it MUST show the thumbnail and a message in place of the full picture or the video. The message says that the owner can unlock the item for good to see it. A lock and an unlock for good have no size limit.
> **Acceptance:** A sparse fixture file of more than 1 GiB gives the message. The memory of vernicia does not grow by the size of the file. The lock and the unlock for good of the same file give the same hash.
> **Tests:** (partial) IT-VLT-024: `a_very_large_file_shows_only_its_thumbnail`, `a_full_view_is_not_complete` (crates/vernicia-core/src/vault/moves/tests/locked_view.rs). The message: `a_full_image_that_fails_has_a_message_in_the_locked_view` (crates/vernicia-viewmodel/src/viewer.rs).


### 21.4 Backups of the database

> **REQ-VLT-030 (MUST)** — Clean of the backups.
> **Requirement:** After each lock of pictures, vernicia MUST delete the rows of the locked items from each database backup in the library folder. It MUST do this by itself, in the background, with no button, no menu item and no question. It MUST NOT delete a backup. All other rows MUST stay. The newest backup comes first. The clean MUST NOT delete the rows of an item that is in the library again. This also covers the backups in the folders that a rebuild of the database set aside (LIB-048), and the temporary copies of the database.
> **Acceptance:** A test has one backup of each earlier schema version, and one in a folder of a rebuild. It locks 5 items. After the clean, no backup has a marker of these items. Each other item has the same rows as before. When the cover of a burst was locked, the burst can have another cover. Each backup opens and migrates. In a second test, the owner unlocks one item for good before the clean ends. Its rows stay in each backup that the clean did not reach yet. In a third test, a new backup of the old state appears during the clean, and it is clean at the end. A test kills vernicia at 200 random points. After each kill, each backup is the complete old file or the complete new file. The next start ends the clean.
> **Tests:** (partial) IT-VLT-030: `a_backup_of_each_version_is_clean`, `a_burst_in_a_backup_stays_correct`, `an_unlock_during_the_clean_keeps_the_rows`, `a_change_of_the_backups_during_the_clean`, `the_clean_waits_for_the_lock_and_stops_fast`, `a_stop_of_the_clean_keeps_the_backup`, `two_cleans_work_one_after_the_other`, `a_kill_during_the_clean_keeps_each_backup`, `many_kills_during_the_clean` (by hand), `the_newest_backup_comes_first`, `the_new_file_is_flushed_before_its_name`, `a_sidecar_without_a_file_goes_by_its_name`, `a_row_of_an_import_goes_by_its_hash`, `the_compare_finds_a_loss_in_each_table`, `a_wrong_delete_never_replaces_the_backup`, `the_clean_deletes_a_late_thumbnail`, `an_unlock_and_a_new_lock_during_the_clean_are_not_forgotten`, `a_change_right_before_the_rename_never_gets_the_name`, `a_backup_that_goes_before_its_turn_is_no_error`, `a_damaged_new_file_never_gets_the_name`, `a_left_work_file_goes_at_the_next_start` (crates/vernicia-core/src/vault/moves/tests/clean.rs). The start by the program: `a_backup_that_cannot_be_cleaned_has_one_message` (crates/vernicia/tests/ui/vault.rs).

> **REQ-VLT-031 (MUST)** — Backup that vernicia cannot clean.
> **Requirement:** When vernicia cannot clean a backup, the backup MUST stay unchanged. There are two cases:
> - **vernicia can never clean the file.** Examples are a damaged file and a file of a newer version. vernicia MUST show one message that names the file. The message says that the file can still hold names, dates and places of locked pictures. vernicia does not try again for these pictures.
> - **The clean fails now.** Examples are a full disk and a read error. vernicia MUST try again at the next start, with no message.
>
> **Acceptance:** A test has a damaged backup, a backup of a newer version and a good one. The message names the first two files, and their hashes stay the same. The good backup is clean, and the list of hashes for the clean is empty. The next start shows no message. In a second test, the disk is full during the clean. No message shows, and the next start with free space cleans the backup.
> **Tests:** (partial) IT-VLT-031: `a_file_that_cannot_be_cleaned_stays_and_has_a_name`, `a_damaged_backup_without_a_hit_gets_a_name`, `a_backup_that_joins_a_locked_picture_with_another_one_stays`, `a_changed_file_of_a_joined_picture_keeps_the_backup`, `a_file_that_fails_now_does_not_hide_the_message`, `a_folder_that_vernicia_cannot_use_has_a_message`, `a_file_that_is_gone_or_good_needs_no_message`, `a_full_disk_during_the_clean_keeps_the_backup` (crates/vernicia-core/src/vault/moves/tests/clean.rs). The message: `a_backup_that_cannot_be_cleaned_has_one_message` (crates/vernicia/tests/ui/vault.rs), `a_first_message_shows_before_the_older_ones` (crates/vernicia-viewmodel/src/lib.rs).


### 21.5 Protection and its limits

> **REQ-VLT-040 (MUST)** — The store is hostile input.
> **Requirement:** vernicia MUST treat each file of the store as untrusted (B9). It MUST NOT show or use a picture before it checked the complete file. A damaged picture file MUST give a failed mark on its item, and the other items stay usable. An item whose metadata file has a damaged header does not show, because vernicia cannot know its picture lock. vernicia MUST NOT delete a file of the store that it cannot open.
> **Acceptance:** Tests change one bit, cut a file, swap two files, add bytes, and put a symlink or a FIFO at a name. Other tests use a header of 1 MiB, a slot that asks for too much memory, and metadata with a path outside the library. Each case gives an error, with no crash and no write outside the library. The long header and the slot give the error in less than 1 second. No partial picture shows. A control with the unchanged files opens.
> **Tests:** (partial) IT-VLT-040: `a_read_only_store_opens`, `very_many_files_have_a_cap`, `hostile_slot_files_get_no_try`, `hostile_picture_files_give_an_error`, `a_damaged_file_gives_no_data`, `a_changed_header_byte_gives_an_error`, `a_mutated_header_gives_an_error`, `a_changed_slot_file_does_not_open`, `metadata_comes_back_and_belongs_to_its_name`, `crafted_metadata_is_refused`, `long_metadata_is_refused` (crates/vernicia-core/src/vault/tests.rs). The failed mark of an item is not built.

> **REQ-VLT-041 (MUST)** — Honest texts.
> **Requirement:** The first new picture lock MUST show a limits page. Its short sentences say what the lock does not protect:
> - A person can see that a store exists, how many files it has and how large they are.
> - Old copies can stay readable: on the disk, in snapshots, in a cloud folder and in backups that other programs made.
> - The store has the only copy of a locked picture. A backup needs the folder `vault` with all slot files. A damaged slot file without a recovery key loses all pictures of its picture lock.
> - A database backup that vernicia can never clean keeps the names, dates and places. A restore of a backup before the end of the clean brings them back too.
> - After a restore of a database backup, a picture that was unlocked for good is a file with no entry in the library. The adopt reports it as "deleted before". *Import anyway* brings it back, without its tags, albums and history.
> - A program that runs as the same user can read the password or the open pictures.
> - Decrypted pictures can reach the swap. The page recommends an encrypted swap.
> - A picture lock with harmless pictures does not deceive a person who knows vernicia. The number of picture files is visible, also of those that the shown password does not open.
> - A person with two copies of the store from different days can see that a picture lock is new, or that a password changed.
> - A short password makes the encryption weak. Without a recovery key, a forgotten password loses the pictures.
>
> The texts MUST NOT claim that nobody can prove the existence of another picture lock. The README MUST say that the encryption library is a beta version and that its ML-KEM code had no independent audit. It MUST also tell how to open a file of the store with `age`. The tool needs the password in the Unicode form NFC. The README MUST say that NFC is not NFKC: a no-break space, a full-width letter and a ligature stay different from the normal letters. It MUST also say that vernicia does not cut spaces from a password. It MUST also tell how to start again with a new store. For this, the owner closes vernicia and moves the folder `.vernicia/vault` away.
> **Acceptance:** A test finds each of the ten points in the limits page. A person reads the page and the README and checks that each statement is correct and that no text claims more.
> **Tests:** (partial) IT-VLT-041: `the_limits_have_each_point` (crates/vernicia-viewmodel/src/vault.rs), `a_picture_goes_into_a_new_lock_and_shows_only_there` (crates/vernicia/tests/ui/vault.rs). (planned) MV-VLT-041
