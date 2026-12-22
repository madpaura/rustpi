//! vibeOS kernel <-> userspace ABI. The single source of truth for syscall numbers, error codes,
//! signal bits, rights, shared `#[repr(C)]` structs, limits and the system-image format.
//!
//! # Calling convention
//! `svc #0`; syscall number in `x8`; arguments in `x0..x5`; result in `x0`. A negative result is
//! `-(error code)` (see [`err`]); everything else is success. Registers other than `x0` are
//! preserved. Pointers are user virtual addresses; every pointer/length pair is validated by the
//! kernel (bad pointers give [`err::FAULT`], never a crash).
//!
//! # Objects, handles, rights, signals
//! Kernel objects ([`obj`]) are reached through per-process `u32` handles (never 0, see
//! [`INVALID_HANDLE`]). Each handle carries [`rights`]; operations check them ([`err::ACCESS`]).
//! Waitable objects expose [`signals`] that [`sys::OBJECT_WAIT_MANY`] blocks on.
//!
//! # Time
//! All times are nanoseconds of the monotonic clock ([`sys::CLOCK_GET`]); deadlines are absolute.
//! [`DEADLINE_INFINITE`] never expires, `0` means "poll". Wall-clock (UTC) time, for display
//! only, comes from [`sys::CLOCK_WALL`].
//!
//! # Display and input
//! [`display`] documents the frame protocol a compositor follows; [`input`] the event codes.

#![no_std]

/// Never a valid handle.
pub const INVALID_HANDLE: u32 = 0;
/// Deadline that never expires.
pub const DEADLINE_INFINITE: u64 = u64::MAX;

/// Syscall numbers (`x8`). Each entry documents arguments (`x0..`), result and errors.
/// Errors common to all calls taking handles: `BAD_HANDLE`, `WRONG_TYPE`, `ACCESS`; to all
/// calls taking pointers: `FAULT`. Unless stated otherwise a call never blocks.
pub mod sys {
    // ---- misc -------------------------------------------------------------------------------
    /// `nop() -> 0`. Does nothing (syscall round-trip benchmark).
    pub const NOP: u64 = 0;
    /// `debug_write(ptr, len) -> len`. Writes bytes to the kernel console (serial), unbuffered
    /// and unprefixed. `len <= limits::DEBUG_WRITE_MAX` (`INVALID` otherwise).
    pub const DEBUG_WRITE: u64 = 1;
    /// `clock_get() -> ns`. Monotonic time in nanoseconds since boot.
    pub const CLOCK_GET: u64 = 2;

    // ---- handles and waiting ----------------------------------------------------------------
    /// `handle_close(h) -> 0`. Closes a handle. Threads of this process blocked in
    /// `OBJECT_WAIT_MANY` on it return `CANCELED`.
    pub const HANDLE_CLOSE: u64 = 3;
    /// `handle_duplicate(h, rights) -> new_h`. Needs `DUPLICATE`; `rights` must be a subset of
    /// the original's (`rights::SAME` keeps them). Errors: `INVALID`, `LIMIT` (table full).
    pub const HANDLE_DUPLICATE: u64 = 4;
    /// `object_info(h, topic, buf, len) -> bytes written`. Fills a struct chosen by `topic`
    /// ([`super::info`]); `BUFFER_TOO_SMALL` if `len` is short, `WRONG_TYPE` if the topic does
    /// not apply to the object.
    pub const OBJECT_INFO: u64 = 5;
    /// `object_wait_many(items: *mut WaitItem, count, deadline) -> n`. **Blocks** until at least
    /// one item's handle has any of its `signals` asserted, then writes every item's current
    /// signals to `observed` and returns how many items are satisfied. `count <=
    /// limits::WAIT_MANY_MAX`; `count == 0` just sleeps until `deadline`. Needs `WAIT` on each
    /// handle. Errors: `TIMED_OUT` (observed is still written), `CANCELED` (a waited handle
    /// was closed, or the process is being killed), `INVALID`.
    pub const OBJECT_WAIT_MANY: u64 = 6;

    // ---- processes and threads --------------------------------------------------------------
    /// `process_spawn(args: *const SpawnArgs) -> process_h`. Loads the static ELF at
    /// `args.path`, moves `args.handles` (each needs `TRANSFER`) into the child, passes the
    /// argument blob, starts the main thread. Once the handle list has been validated the
    /// handles are consumed, even if loading fails later. Errors:
    /// `NOT_FOUND`, `BAD_ELF`, `LIMIT` (process/thread limits), `NO_MEMORY`, `INVALID`.
    /// May take a while (loading) but does not wait for the child.
    pub const PROCESS_SPAWN: u64 = 10;
    /// `process_exit(code) -> !`. Terminates the calling process (all threads).
    pub const PROCESS_EXIT: u64 = 11;
    /// `process_kill(h) -> 0`. Needs `MANAGE`. Terminates the process with
    /// `EXIT_KILLED`; threads blocked in syscalls are interrupted. Asynchronous: wait for
    /// `TERMINATED` to know it is gone.
    pub const PROCESS_KILL: u64 = 12;
    /// `thread_create(entry, sp, arg, cpu) -> thread_h`. New thread in the calling process,
    /// starting at `entry` with `x0 = arg` and stack pointer `sp` (16-byte aligned). `cpu` is
    /// the CPU to pin it to (`CPU_ANY` = kernel's choice). Errors: `LIMIT`, `INVALID`.
    pub const THREAD_CREATE: u64 = 13;
    /// `thread_exit(code, unmap_addr, unmap_len) -> !`. Ends the calling thread; if
    /// `unmap_len != 0` first unmaps that range (its own stack). The last thread to exit ends
    /// the process with `code`.
    pub const THREAD_EXIT: u64 = 14;
    /// `thread_yield() -> 0`. Gives up the CPU to other runnable threads on it.
    pub const THREAD_YIELD: u64 = 15;
    /// `process_open(resource_h, pid, rights) -> process_h`. A handle to the live process
    /// `pid`, with `rights` (a subset of `BASIC | READ | MANAGE`; `rights::SAME` = all of
    /// them). Needs a resource handle with `rights::OPEN_PROCESS` (the root resource has it;
    /// the launcher hands a reduced duplicate to apps flagged `process` in `apps.conf`). Pids
    /// are never reused, so a stale pid cannot reach another process. Errors: `ACCESS` (no
    /// `OPEN_PROCESS`), `WRONG_TYPE`, `NOT_FOUND` (no such live process), `INVALID`, `LIMIT`.
    pub const PROCESS_OPEN: u64 = 17;

    // ---- memory -----------------------------------------------------------------------------
    /// `vmo_create(size, flags) -> vmo_h`. Anonymous memory object of `size` bytes (rounded up
    /// to pages, `<= limits::VMO_MAX`), zero-filled and committed lazily on first touch.
    /// `flags` must be 0. Errors: `INVALID`, `NO_MEMORY`.
    pub const VMO_CREATE: u64 = 20;
    /// `vm_map(vmo_h, offset, len, flags, addr) -> addr`. Maps `[offset, offset+len)` of the
    /// VMO. `flags`: `vm::READ|WRITE|EXEC` (W and X together are refused) plus `vm::FIXED`
    /// (map exactly at `addr`, which must be free) — otherwise `addr` is ignored and the kernel
    /// picks a range with unmapped guard pages around it. Needs `MAP` plus `READ`/`WRITE`/
    /// `EXECUTE` matching the protection. `offset`/`addr` page aligned, `len` rounded up.
    /// Errors: `INVALID`, `OUT_OF_RANGE`, `NO_MEMORY`, `LIMIT`, `ALREADY_EXISTS` (fixed range
    /// overlaps).
    pub const VM_MAP: u64 = 22;
    /// `vm_unmap(addr, len) -> 0`. Unmaps every mapping page in the range (holes are fine);
    /// may split mappings. Errors: `INVALID` (misaligned/out of user space).
    pub const VM_UNMAP: u64 = 23;
    /// `vm_protect(addr, len, flags) -> 0`. Changes the protection of a fully mapped range,
    /// within the rights the mapping was created with. Errors: `INVALID`, `NOT_FOUND` (hole),
    /// `ACCESS`.
    pub const VM_PROTECT: u64 = 24;

    // ---- channels and services --------------------------------------------------------------
    /// `channel_create(out: *mut [u32; 2]) -> 0`. Creates a connected pair of endpoints.
    pub const CHANNEL_CREATE: u64 = 30;
    /// `channel_write(h, bytes, nbytes, handles: *const u32, nhandles) -> 0`. Queues one
    /// message on the peer. Needs `WRITE`; each moved handle needs `TRANSFER` (an endpoint can
    /// not be sent through itself or its peer). Atomic: on error nothing is sent or moved.
    /// Limits: `limits::MSG_BYTES_MAX`, `limits::MSG_HANDLES_MAX`. Errors: `SHOULD_WAIT`
    /// (peer's queue full: wait for `WRITABLE`), `PEER_CLOSED`, `LIMIT` (too much unread data
    /// charged to this process), `INVALID`.
    pub const CHANNEL_WRITE: u64 = 31;
    /// `channel_read(h, bytes, cap, handles: *mut u32, hcap, actual: *mut ReadResult) -> 0`.
    /// Dequeues one message. Needs `READ`. Errors: `SHOULD_WAIT` (empty; wait for `READABLE`),
    /// `PEER_CLOSED` (empty and peer gone), `BUFFER_TOO_SMALL` (message left queued; `actual`
    /// receives the needed sizes), `LIMIT` (handle table full).
    pub const CHANNEL_READ: u64 = 32;
    /// `service_register(name, len) -> listener_h`. Registers a named service. The listener is
    /// a read-only channel endpoint: each connection arrives as a message with 8 bytes (client
    /// pid, LE) and one handle (the server end of the new channel). Closing the listener
    /// unregisters the name. Errors: `ALREADY_EXISTS`, `INVALID` (name: 1..=
    /// `limits::SERVICE_NAME_MAX` bytes of `[a-zA-Z0-9._-]`).
    pub const SERVICE_REGISTER: u64 = 35;
    /// `service_connect(name, len) -> channel_h`. Connects to a registered service. Errors:
    /// `NOT_FOUND`, `SHOULD_WAIT` (listener backlog full).
    pub const SERVICE_CONNECT: u64 = 36;

    // ---- futex ------------------------------------------------------------------------------
    /// `futex_wait(addr, expected, deadline) -> 0`. **Blocks** while `*addr == expected` until
    /// woken by `FUTEX_WAKE` on the same address (process-private). `addr` 4-byte aligned.
    /// Errors: `SHOULD_WAIT` (value differed), `TIMED_OUT`, `CANCELED` (killed), `INVALID`.
    pub const FUTEX_WAIT: u64 = 40;
    /// `futex_wake(addr, count) -> woken`. Wakes up to `count` waiters on `addr`.
    pub const FUTEX_WAKE: u64 = 41;

    // ---- timers -----------------------------------------------------------------------------
    /// `timer_create() -> timer_h`. One-shot timer object, initially disarmed.
    pub const TIMER_CREATE: u64 = 45;
    /// `timer_set(h, deadline) -> 0`. Needs `WRITE`. Clears `SIGNALED` and arms the timer for
    /// `deadline`; `SIGNALED` is asserted when it passes. `DEADLINE_INFINITE` disarms.
    pub const TIMER_SET: u64 = 46;

    // ---- files ------------------------------------------------------------------------------
    /// `fs_open(path, len, flags) -> file_h`. Opens a file or directory by absolute path
    /// (UTF-8, `<= limits::PATH_MAX` bytes, components `<= limits::NAME_MAX`; `.` and `..` are
    /// resolved lexically, mount points are crossed). `flags` ([`super::fs`]): `READ`, `WRITE`
    /// (handle gets the `WRITE` right), `CREATE` (create a missing regular file; the parent
    /// must exist), `EXCL` (with `CREATE`: fail with `ALREADY_EXISTS` if it exists), `TRUNC`
    /// (needs `WRITE`: size 0), `APPEND` (needs `WRITE`: every write goes to the end,
    /// atomically), `DIRECTORY` (fail with `NOT_DIR` unless a directory). Directories cannot
    /// be opened with `WRITE` (`IS_DIR`). Errors: `NOT_FOUND`, `NOT_DIR`, `IS_DIR`,
    /// `NAME_TOO_LONG`, `ALREADY_EXISTS`, `READ_ONLY` (write access on a read-only filesystem
    /// such as the system image), `NO_SPACE`, `INVALID` (unknown flags, bad combination,
    /// relative path, not UTF-8, invalid name).
    pub const FS_OPEN: u64 = 50;
    /// `file_read(h, buf, len) -> n`. Reads at the current position and advances it; `0` at
    /// end of file. On a console: returns available bytes, `SHOULD_WAIT` if none (wait for
    /// `READABLE`). Errors: `IS_DIR`.
    pub const FILE_READ: u64 = 51;
    /// `file_write(h, buf, len) -> n`. Writes at the current position (console: to the
    /// terminal). Needs `WRITE`. Errors: `ACCESS`, `UNSUPPORTED`.
    pub const FILE_WRITE: u64 = 52;
    /// `file_seek(h, offset: i64, whence) -> new_position`. `whence`: `fs::SEEK_SET/CUR/END`.
    pub const FILE_SEEK: u64 = 53;
    /// `file_readdir(h, buf: *mut DirEntry, count) -> n`. Reads up to `count` (at most 64 per
    /// call) entries of a directory from the current position (advancing it); `0` at the end.
    /// The position of a directory is an opaque **cookie**: `FILE_SEEK(h, 0, SEEK_CUR)` reads
    /// it, `FILE_SEEK(h, cookie, SEEK_SET)` resumes there (`0` = start). Cookies stay valid
    /// while the directory changes: entries present for the whole walk are returned exactly
    /// once, entries added or removed meanwhile may or may not appear. Order is unspecified
    /// (the system image lists names sorted). Mount points are listed in their parent
    /// directory after its own entries. Errors: `NOT_DIR`.
    pub const FILE_READDIR: u64 = 54;
    /// `file_get_vmo(h) -> vmo_h`. A VMO with the file's contents, rights `READ | MAP |
    /// EXECUTE` (never writable). On the system image this is zero-copy (the image's physical
    /// pages, shared by every mapper). On a disk filesystem it is a private **snapshot**: the
    /// contents at the time of the call, copied into anonymous memory (later writes to the
    /// file are not reflected; map it again to see them). Errors: `IS_DIR`, `INVALID` (empty
    /// file), `NO_MEMORY`, `IO`.
    pub const FILE_GET_VMO: u64 = 55;

    // ---- filesystem operations (70..=89) -----------------------------------------------------
    // Paths are validated like `FS_OPEN`'s. Modifying calls on a read-only filesystem fail
    // with `READ_ONLY`; on a full one with `NO_SPACE` (nothing changed). A disk filesystem
    // commits changes in the background a few seconds after the first one; `FILE_SYNC` /
    // `FS_SYNC` make them durable now (power off and reboot sync too).
    /// `fs_mkdir(path, len) -> 0`. Creates a directory (the parent must exist). Errors:
    /// `ALREADY_EXISTS`, `NOT_FOUND` (parent), `NOT_DIR`, `NO_SPACE`, `READ_ONLY`, `INVALID`.
    pub const FS_MKDIR: u64 = 70;
    /// `fs_unlink(path, len) -> 0`. Removes a file name. An open file stays readable and
    /// writable through its handles; its space is freed at the last close. Errors:
    /// `NOT_FOUND`, `IS_DIR` (use `FS_RMDIR`), `BUSY` (a mount point), `READ_ONLY`.
    pub const FS_UNLINK: u64 = 71;
    /// `fs_rmdir(path, len) -> 0`. Removes an empty directory. Errors: `NOT_EMPTY`,
    /// `NOT_DIR`, `NOT_FOUND`, `BUSY` (a mount point or `/`), `READ_ONLY`.
    pub const FS_RMDIR: u64 = 72;
    /// `fs_rename(from, from_len, to, to_len) -> 0`. Renames or moves, atomically replacing
    /// an existing target (a file by a file, an empty directory by a directory). Errors:
    /// `CROSS_DEVICE` (different filesystems), `INVALID` (a directory into its own subtree),
    /// `IS_DIR` / `NOT_DIR` (kind mismatch with the target), `NOT_EMPTY`, `NOT_FOUND`,
    /// `BUSY` (a mount point), `NO_SPACE`, `READ_ONLY`.
    pub const FS_RENAME: u64 = 73;
    /// `fs_stat(path, len, out: *mut Stat, out_len) -> size`. Errors: `BUFFER_TOO_SMALL`.
    pub const FS_STAT: u64 = 74;
    /// `fs_statfs(path, len, out: *mut StatFs, out_len) -> size`. Usage of the filesystem
    /// containing `path`. Errors: `BUFFER_TOO_SMALL`.
    pub const FS_STATFS: u64 = 75;
    /// `fs_sync() -> 0`. **Blocks** until every filesystem has committed its changes.
    /// Errors: `IO`.
    pub const FS_SYNC: u64 = 76;
    /// `file_stat(h, out: *mut Stat, out_len) -> size`. Errors: `BUFFER_TOO_SMALL`.
    pub const FILE_STAT: u64 = 77;
    /// `file_truncate(h, size) -> 0`. Needs `WRITE`. Shrinks (freeing blocks) or extends (a
    /// hole, reads as zeros). Errors: `IS_DIR`, `OUT_OF_RANGE` (beyond the maximum file
    /// size), `NO_SPACE`, `READ_ONLY`.
    pub const FILE_TRUNCATE: u64 = 78;
    /// `file_sync(h) -> 0`. **Blocks** until the file's filesystem has committed every
    /// completed change (a commit is filesystem-wide). Errors: `IO`.
    pub const FILE_SYNC: u64 = 79;
    /// `file_read_at(h, buf, len, offset) -> n`. Like `FILE_READ` at `offset`, without using
    /// or moving the position (threads may share a handle). Needs `READ`.
    pub const FILE_READ_AT: u64 = 80;
    /// `file_write_at(h, buf, len, offset) -> n`. Like `FILE_WRITE` at `offset`, without
    /// using or moving the position (ignores `APPEND`). Needs `WRITE`. Errors: `OUT_OF_RANGE`.
    pub const FILE_WRITE_AT: u64 = 81;
    /// `file_set_times(h, crtime, mtime) -> 0`. Needs `WRITE`. Sets creation / modification
    /// time (ns since the Unix epoch); `fs::TIME_OMIT` leaves one unchanged, `fs::TIME_NOW`
    /// uses the current time. Errors: `READ_ONLY`, `UNSUPPORTED`.
    pub const FILE_SET_TIMES: u64 = 82;

    // ---- the protected secret store (on the data volume, see [`super::fs::SECRETS_DIR`]) ----
    // Records live in the directory `SECRETS_DIR` at the root of the data volume (`/data`).
    // Every path-taking call refuses a path into it (`ACCESS`, whether or not it exists:
    // open, create, mkdir, unlink, rmdir, rename from or to, stat, statfs, spawn) and
    // directory listings of the volume's root leave it out. Record names and contents are
    // protected; that a store exists (and that it changed) is visible (the root's
    // `Stat::size` counts its entry, the root's mtime and the volume's usage move). Only these
    // calls reach it, and only with a `RESOURCE` handle carrying `rights::SECRETS` (`MANAGE`
    // does not imply it).
    // A record name is 1..=`limits::SECRET_NAME_MAX` bytes of `[a-z0-9_-]`; a record is
    // 1..=`limits::SECRET_MAX` opaque bytes. Common errors: `ACCESS`, `WRONG_TYPE`,
    // `BAD_HANDLE`, `INVALID` (name, length), `NOT_FOUND` (no record, or no data volume).
    /// `secret_read(resource_h, name, name_len, buf, cap) -> size`. Copies the whole record
    /// into `buf`; `BUFFER_TOO_SMALL` (nothing copied) if `cap` is less than its size.
    pub const SECRET_READ: u64 = 83;
    /// `secret_write(resource_h, name, name_len, buf, len) -> 0`. Creates or replaces the
    /// record atomically and commits the volume before returning (**blocks**). Errors:
    /// `READ_ONLY`, `NO_SPACE`, `IO`, `NOT_DIR` (something not a directory has the store's
    /// name).
    pub const SECRET_WRITE: u64 = 84;
    /// `secret_remove(resource_h, name, name_len) -> 0`. Removes the record and commits the
    /// volume (**blocks**). Errors: `NOT_FOUND`, `READ_ONLY`, `IO`.
    pub const SECRET_REMOVE: u64 = 85;

    /// `fs_wait_data(deadline_ns) -> 0`. **Blocks** until the data volume is mounted at `/data`
    /// (a USB stick mounts after init has started) or `deadline` (absolute, `DEADLINE_INFINITE`
    /// allowed; the kernel caps a wait at 10 s). Returns at once with `NOT_FOUND` when no data
    /// volume is expected: none mounted and the kernel command line names none (`data=NAME`).
    /// Errors: `NOT_FOUND`, `TIMED_OUT`.
    pub const FS_WAIT_DATA: u64 = 86;

    /// `fs_eject(path, len) -> 0`. `path` is a removable volume's mount point (`/media/NAME`):
    /// every volume of its disk is made durable and unmounted, so the disk can be pulled out.
    /// **Blocks** while writing. No right needed. Errors: `NOT_FOUND` (not a removable volume),
    /// `BUSY` (a file on one of its volumes is open; nothing changed), `UNSUPPORTED` (the disk
    /// also holds the data volume, `/data`, which cannot be unmounted; nothing changed), `IO` (a
    /// volume could not be written; it stays mounted), `INVALID`.
    pub const FS_EJECT: u64 = 87;
    /// `fs_media_watch(h) -> watch_h | 0`. With `h` = 0: a new media watch (`obj::MEDIA_WATCH`,
    /// rights `BASIC | READ`) whose `SIGNALED` is asserted whenever a removable volume is
    /// mounted under `/media` or unmounted (plugged in, pulled out, ejected). With a watch
    /// handle: clears its `SIGNALED` (needs `READ`) and returns 0 — call it *before* listing
    /// `/media`, so a change after the listing asserts it again. No right needed to create
    /// one. Errors: `LIMIT`, `BAD_HANDLE`, `WRONG_TYPE`, `ACCESS`.
    pub const FS_MEDIA_WATCH: u64 = 88;
    /// `fs_format(path, len, kind, label, label_len) -> 0`. Erases the removable volume mounted
    /// at `path` (`/media/NAME`) and makes a new, empty one in its place (`fs::FORMAT_FAT` or
    /// `fs::FORMAT_EXFAT`), named `label` (FAT: up to 11 characters of letters, digits, space
    /// and ``!#$%&'()-@^_`{}~``, stored upper case; exFAT: up to 11 UTF-16 units, no control
    /// characters or `"*/:<>?\|`); it is mounted again under its new name. Only that volume is
    /// touched (not the disk's other partitions). **Blocks** while writing. No right needed.
    /// Errors: `NOT_FOUND` (not a removable volume), `BUSY` (a file on it is open; nothing
    /// changed), `UNSUPPORTED` (the disk also holds the data volume; nothing changed),
    /// `INVALID` (kind, label), `READ_ONLY`, `NO_SPACE` (too small for the kind),
    /// `OUT_OF_RANGE` (too large for FAT: over 2 TiB), `IO`.
    pub const FS_FORMAT: u64 = 89;

    /// First and last numbers of the filesystem range (`NOSYS` for unassigned ones).
    pub const FS_FIRST: u64 = 70;
    pub const FS_LAST: u64 = 89;

    // ---- system -----------------------------------------------------------------------------
    /// `sys_info(topic, buf, len) -> n`. `info::SYSTEM`: fills a `SysInfo`, returns its size.
    /// `info::PROCESSES` / `info::THREADS`: fills as many `ProcInfo` / `ThreadInfo` records as
    /// fit and returns the **total** number available.
    pub const SYS_INFO: u64 = 60;
    /// `sys_poweroff(resource_h, mode) -> !`. Needs a root `RESOURCE` handle with `MANAGE`
    /// (only init receives one). `mode`: 0 power off, 1 reboot. Commits every filesystem
    /// first (**blocks** for that).
    pub const SYS_POWEROFF: u64 = 61;

    // ---- display (`obj::DISPLAY`), see [`super::display`] for the frame protocol ------------
    /// `display_info(h, out: *mut DisplayInfo, len) -> size`. Needs `READ`. Mode, pacing hint,
    /// cursor state and present sequence numbers. Clears `MODE_CHANGED`. Errors:
    /// `BUFFER_TOO_SMALL`.
    pub const DISPLAY_INFO: u64 = 100;
    /// `display_framebuffer(h, cache) -> vmo_h`. Needs `MAP`. A physical VMO over the current
    /// framebuffer (`DisplayInfo::fb_size` bytes, `stride` bytes per row), with `READ | MAP`
    /// rights plus `WRITE` if the display handle has `WRITE`. The VMO keeps those pages alive
    /// after a mode change (they just stop being shown). `cache`: `display::CACHE_*` memory
    /// type of mappings made from it (`CACHE_DEFAULT` is the right one; the others exist for
    /// benchmarks). Errors: `INVALID`.
    pub const DISPLAY_FRAMEBUFFER: u64 = 101;
    /// `display_present(h, rects: *const DisplayRect, n) -> seq`. Needs `WRITE`. Asks the host
    /// to copy the `n` rectangles (clipped to the mode; empty ones ignored; more than the
    /// device's batch are merged into a bounding box) from the framebuffer to the screen.
    /// Returns once queued, with the present's sequence number (`n == 0`: the last one,
    /// nothing queued); clears `PRESENT_DONE` until it (and every earlier present) completed.
    /// Blocks only if two earlier presents are still in flight. `n <= display::RECTS_MAX`.
    /// Errors: `INVALID`, `IO` (the device rejected it).
    pub const DISPLAY_PRESENT: u64 = 102;
    /// `display_set_cursor(h, image: *const u32, hot_x, hot_y) -> 0`. Needs `WRITE`. Defines
    /// and shows the hardware cursor: `display::CURSOR_SIZE`² premultiplied `0xAARRGGBB`
    /// pixels, row-major, hotspot `(hot_x, hot_y) < CURSOR_SIZE`. Errors: `INVALID`, `IO`,
    /// `UNSUPPORTED` (`display::FLAG_NO_HW_CURSOR`).
    pub const DISPLAY_SET_CURSOR: u64 = 103;
    /// `display_move_cursor(h, x, y) -> 0`. Needs `WRITE`. Puts the cursor hotspot at screen
    /// pixel `(x, y)` (clamped to the screen; also the new origin for cursor tracking). Never
    /// blocks: moves are coalesced if the device lags.
    pub const DISPLAY_MOVE_CURSOR: u64 = 104;
    /// `display_hide_cursor(h) -> 0`. Needs `WRITE`. `DISPLAY_SET_CURSOR` shows it again.
    pub const DISPLAY_HIDE_CURSOR: u64 = 105;
    /// `display_track_cursor(h, enable) -> previous (0/1)`. Needs `WRITE`. While enabled the
    /// kernel moves the hardware cursor itself from pointer input (in the input interrupt, on
    /// every `SYN_REPORT`: tablet `ABS_X/Y` positions, mouse `REL_X/Y` deltas clamped to the
    /// screen); the events are still delivered to input queues. Errors: `INVALID`.
    pub const DISPLAY_TRACK_CURSOR: u64 = 106;
    /// `display_set_mode(h, width, height) -> 0`. Needs `MANAGE`. Switches to a new, zeroed
    /// framebuffer of that size (map it again: `DISPLAY_FRAMEBUFFER`); asserts `MODE_CHANGED`
    /// and bumps `DisplayInfo::mode_serial`. Errors: `INVALID` (0 or > 8192), `NO_MEMORY`,
    /// `IO`, `UNSUPPORTED` (`display::FLAG_FIXED_MODE`).
    pub const DISPLAY_SET_MODE: u64 = 107;
    /// `display_modes(h, out: *mut DisplayMode, cap) -> total`. Needs `READ`. The modes the
    /// display can switch to (`DISPLAY_SET_MODE`), up to `cap` of them into `out`; returns
    /// how many there are. 0: no list (any size within the limits: virtio-gpu, ramfb; or a
    /// fixed mode, `display::FLAG_FIXED_MODE`). At most `display::MODES_MAX`. Errors:
    /// `INVALID` (`cap > display::MODES_MAX`).
    pub const DISPLAY_MODES: u64 = 108;
    /// `display_video(h, planes: *const VideoPlane, n) -> shown`. Needs `WRITE`. Shows YUV
    /// pictures on the display's video planes (`n <= display::VIDEO_PLANES_MAX`, bottom to
    /// top), each scaled by the hardware into its `dst`, all under the framebuffer, which then
    /// blends with per-pixel alpha: the pictures show where the framebuffer is transparent
    /// (premultiplied `0x00000000`). `n == 0` removes them (the framebuffer is opaque again).
    /// ARGB pictures with `display::VIDEO_ABOVE` go over the framebuffer instead (and under the
    /// cursor), blended with their own alpha times their fade: a compositor animates windows
    /// with them, the display scaling and fading them each frame.
    /// Each picture is a buffer from `VC_BUFFER` (needs `READ`); the display keeps it alive
    /// while shown. The list replaces the previous one at the next frame. The hardware's line
    /// memory may not hold them all: the topmost that fit are shown, their count returned.
    /// The memory a display takes and its formats are in `DisplayInfo::video_caps`: a
    /// `VC_BUFFER` VMO (`display::VIDEO_MEM_VC`, the Raspberry Pi) or a physically contiguous
    /// VMO (`display::VIDEO_MEM_CONTIGUOUS`, the Amlogic boards: one plane, the topmost
    /// picture shown). A replaced picture may still be read until the frame after the call.
    /// Errors: `UNSUPPORTED` (no video plane: `display::FLAG_VIDEO_PLANE` unset), `INVALID`
    /// (a format the display does not take, sizes, offsets outside the buffer, `dst` outside
    /// the screen, `n` too large), `WRONG_TYPE` (not the kind of VMO the display takes).
    pub const DISPLAY_VIDEO: u64 = 109;

    // ---- input (`obj::INPUT_QUEUE`) --------------------------------------------------------
    /// `input_read(h, events: *mut InputEvent, cap) -> n`. Needs `READ`. Dequeues up to `cap`
    /// events, oldest first. Errors: `SHOULD_WAIT` (empty: wait for `READABLE`), `INVALID`
    /// (`cap == 0` or `> input::READ_MAX`). An overflowed queue drops new events and later
    /// delivers one `EV_SYN/SYN_DROPPED` (like evdev); see `InputQueueInfo::dropped`.
    pub const INPUT_READ: u64 = 110;
    /// `input_devices(h, out: *mut InputDeviceInfo, cap) -> total`. Needs `READ`. Fills up to
    /// `cap` records (device `id` = `InputEvent::device`) and returns how many devices exist.
    pub const INPUT_DEVICES: u64 = 111;
    /// `input_info(h, out: *mut InputQueueInfo, len) -> size`. Needs `READ`. Errors:
    /// `BUFFER_TOO_SMALL`.
    pub const INPUT_INFO: u64 = 112;
    /// `display_output(h, index) -> handle`. Display `index` (0: the primary one, then a second
    /// HDMI port or more virtio-gpu scanouts, in a fixed order) as a new handle with `h`'s
    /// rights; `h` is any display handle. A compositor walks the indices until `NOT_FOUND` to
    /// find every screen. Errors: `NOT_FOUND`, `WRONG_TYPE` (`h` not a display), `LIMIT`.
    pub const DISPLAY_OUTPUT: u64 = 113;

    // ---- wall clock -------------------------------------------------------------------------
    /// `clock_wall() -> ns`. Wall-clock time (UTC) in nanoseconds since the Unix epoch, from
    /// the RTC (second resolution, interpolated with the monotonic clock). Errors:
    /// `UNSUPPORTED` (no RTC).
    pub const CLOCK_WALL: u64 = 120;
    /// `clock_set(resource_h, unix_ns, step_out) -> 0`. Sets wall-clock time on a machine
    /// without a hardware real-time clock (the Raspberry Pi: `/bin/ntp` calls it); the clock then
    /// runs on the monotonic clock. `step_out` (0: none) receives the correction made, an `i64`
    /// in ns (negative: the clock went back; 0 the first time). Needs `rights::MANAGE` on a
    /// resource. Errors: `ACCESS`, `UNSUPPORTED` (a hardware RTC keeps the time), `INVALID`
    /// (before 2020), `FAULT` (`step_out`).
    pub const CLOCK_SET: u64 = 121;

    /// Numbers up to here are reserved for more display/input/clock calls (`NOSYS` today).
    pub const RESERVED_DISPLAY_INPUT_LAST: u64 = 127;

    // ---- network (140..=159): sockets (`obj::SOCKET`) and the interface, see [`super::net`]
    /// `socket_create(family, kind, cap_h, flags) -> socket_h`. `family`: `net::FAMILY_IPV4`;
    /// `kind`: `net::KIND_STREAM` (TCP), `KIND_DGRAM` (UDP) or `KIND_PING` (ICMP echo: send
    /// echo requests, receive the matching replies; no raw sockets needed for `ping`). The
    /// handle has `BASIC | READ | WRITE`. `cap_h` and `flags` must be 0 (`INVALID`
    /// otherwise): creating sockets is ambient today; `cap_h` is reserved for a network
    /// capability handle that may gate it later without an ABI change. Errors: `INVALID`,
    /// `LIMIT` (socket table full), `NO_MEMORY`.
    pub const SOCKET_CREATE: u64 = 140;
    /// `socket_bind(h, addr: *const SockAddr) -> 0`. Needs `WRITE`. Port 0 picks a free
    /// ephemeral port (49152..=65535); the address must be unspecified, loopback or the
    /// interface's. A TCP socket must be bound before `SOCKET_LISTEN`. Errors:
    /// `ADDR_IN_USE`, `BAD_STATE` (already bound), `UNREACHABLE` (not a local address),
    /// `INVALID`.
    pub const SOCKET_BIND: u64 = 141;
    /// `socket_connect(h, addr: *const SockAddr, deadline) -> 0`. Needs `WRITE`. TCP:
    /// starts the handshake (binding an ephemeral port if needed) and **blocks** until it
    /// completes or `deadline` passes (`0`: start it and return `SHOULD_WAIT`; then wait for
    /// `WRITABLE` and call again to learn the outcome). Datagram sockets: sets the default
    /// peer (only its datagrams are received). Errors: `CONN_REFUSED`, `UNREACHABLE`,
    /// `NET_DOWN` (no interface or link down, and not a loopback address), `TIMED_OUT`
    /// (`deadline`, or the peer never answered), `ADDR_IN_USE`, `BAD_STATE` (already
    /// connected or listening), `CANCELED`, `INVALID`.
    pub const SOCKET_CONNECT: u64 = 142;
    /// `socket_listen(h, backlog) -> 0`. Needs `WRITE`. TCP, bound. `backlog` (clamped to
    /// 1..=`net::BACKLOG_MAX`) bounds the connections awaiting `SOCKET_ACCEPT`; half-open
    /// connections are bounded separately (the oldest is dropped under a SYN flood).
    /// `READABLE` = a connection can be accepted. Errors: `BAD_STATE`, `ADDR_IN_USE`.
    pub const SOCKET_LISTEN: u64 = 143;
    /// `socket_accept(h, peer_out: *mut SockAddr, deadline) -> new_socket_h`. Needs `READ`.
    /// **Blocks** until a connection is established (`deadline` 0: `SHOULD_WAIT` if none).
    /// `peer_out` may be 0. Errors: `BAD_STATE` (not listening), `TIMED_OUT`, `CANCELED`,
    /// `LIMIT` (handle table full; the connection stays queued).
    pub const SOCKET_ACCEPT: u64 = 144;
    /// `socket_send(h, buf, len, flags, deadline) -> n`. Needs `WRITE`. TCP: queues up to
    /// `len` bytes, **blocking** until at least one byte fits (`deadline` 0: `SHOULD_WAIT`
    /// instead); returns how many were queued (may be fewer than `len`). Datagram sockets:
    /// one datagram to the connected peer. `flags` must be 0. Errors: `PEER_CLOSED` (after
    /// `SOCKET_SHUTDOWN` or close), `CONN_RESET`, `TIMED_OUT`, `NOT_CONNECTED`, `TOO_BIG`
    /// (datagram over the path MTU; there is no fragmentation), `CANCELED`.
    pub const SOCKET_SEND: u64 = 145;
    /// `socket_recv(h, buf, len, flags, deadline) -> n`. Needs `READ`. **Blocks** until
    /// data is available (`deadline` 0: `SHOULD_WAIT` instead). TCP: up to `len` bytes, `0`
    /// = end of stream. Datagram sockets: one datagram (excess bytes are discarded; use
    /// `SOCKET_RECVFROM` to learn the size). `flags` must be 0. Errors: `CONN_RESET`,
    /// `TIMED_OUT` (connection timed out, or `deadline`), `CONN_REFUSED` (ICMP port
    /// unreachable on a connected datagram socket), `NOT_CONNECTED`, `CANCELED`.
    pub const SOCKET_RECV: u64 = 146;
    /// `socket_sendto(h, buf, len, addr: *const SockAddr, flags, deadline) -> n`. Datagram
    /// sockets (binds an ephemeral port first if needed). Ping sockets: `buf` is an ICMP
    /// echo request (type 8, code 0, then identifier, sequence and payload); the kernel sets
    /// the identifier (the socket's "port") and the checksum. Never blocks today (a full
    /// output queue drops the datagram, like a congested network); `deadline` is accepted
    /// for symmetry. Errors: as `SOCKET_SEND`, `UNREACHABLE`, `NET_DOWN`, `INVALID` (TCP
    /// socket, bad echo request).
    pub const SOCKET_SENDTO: u64 = 147;
    /// `socket_recvfrom(h, buf, len, info: *mut DatagramInfo, flags, deadline) -> n`.
    /// Datagram sockets: like `SOCKET_RECV`, and fills `info` (may be 0): source, full
    /// length, TTL, `net::DGRAM_TRUNCATED`. Ping sockets receive the whole ICMP echo reply.
    pub const SOCKET_RECVFROM: u64 = 148;
    /// `socket_shutdown(h, how) -> 0`. Needs `WRITE`. TCP: `net::SHUT_WRITE` sends FIN
    /// after the queued data (the peer reads end of stream), `SHUT_READ` discards further
    /// input, `SHUT_BOTH` both. Errors: `NOT_CONNECTED`, `INVALID`.
    pub const SOCKET_SHUTDOWN: u64 = 149;
    /// `socket_info(h, out: *mut SocketInfo, len) -> size`. Local and peer address, state,
    /// queues, pending error, TCP internals. Errors: `BUFFER_TOO_SMALL`.
    pub const SOCKET_INFO: u64 = 150;
    /// `net_info(out: *mut NetInfo, len, watch_h) -> size`. Interface state, configuration and
    /// counters. Works without a network interface (`net::FLAG_PRESENT` clear). `watch_h`: 0,
    /// or a net watch (`NET_WATCH`, needs `READ`) whose `SIGNALED` is cleared *before* the
    /// state is read, so a change made after the read asserts it again. Errors:
    /// `BUFFER_TOO_SMALL`.
    pub const NET_INFO: u64 = 151;
    /// `net_configure(resource_h, cfg: *const NetConfig, len) -> 0`. Needs a resource handle
    /// with `MANAGE` (the root resource) or `NET_ADMIN` (the reduced handle the launcher gives
    /// apps flagged `network` in `apps.conf`). `cfg.op`: `net::CONFIG_DHCP` (start DHCP),
    /// `CONFIG_STATIC` (address/prefix, gateway, DNS from `cfg`; stops DHCP),
    /// `CONFIG_LINK_DOWN` / `CONFIG_LINK_UP` (administratively), `CONFIG_PREFER` (wired,
    /// WiFi or automatic: `cfg.prefix` = `net::PREFER_*`). Errors: `ACCESS`,
    /// `NET_DOWN` (no interface), `INVALID`.
    pub const NET_CONFIGURE: u64 = 152;
    /// `net_sockets(out: *mut NetSocket, cap) -> total`. Every socket the stack holds —
    /// including connections finishing their close after their last handle went (orphans,
    /// `net::SOCK_ORPHAN`) and connections waiting in a listener's queue — for monitors and
    /// leak diagnostics. Fills up to `cap` records and returns how many exist.
    pub const NET_SOCKETS: u64 = 153;
    /// `net_watch() -> watch_h`. A net watch (`obj::NET_WATCH`, rights `BASIC | READ`): its
    /// `SIGNALED` is asserted whenever the interface's link or configuration changes (link up
    /// or down, address or prefix, gateway, DNS servers, DHCP started or stopped — not the
    /// counters, nor DHCP renewals that keep the same lease) and stays asserted until
    /// `NET_INFO` is called with it. `NetInfo::generation` counts those changes. Waiting on a
    /// watch costs nothing while the network is quiet. Errors: `LIMIT`, `NO_MEMORY`.
    pub const NET_WATCH: u64 = 154;
    /// `wifi(resource, op, buf, len) -> n`. The WiFi radio (`wifi::OP_*`):
    /// - `OP_SCAN`: `buf` receives up to `len` `WifiNetwork` records (strongest first; one per
    ///   network name and security); returns how many. Takes a few seconds. No rights needed
    ///   (`resource` is ignored).
    /// - `OP_JOIN`: `buf` is a `WifiJoin` (`len` its size): joins that network (WPA2-PSK with a
    ///   passphrase, or open), blocking until connected or failed (at most 30 s). The network
    ///   interface moves to WiFi when it has the link and the wired one has none (or with the
    ///   `netdev=wlan0` boot argument). Errors: `NOT_FOUND` (no such network), `ACCESS`
    ///   (rights, or authentication failed: wrong passphrase), `TIMED_OUT`, `UNSUPPORTED`
    ///   (a WPA3-only network), `INVALID`.
    ///   Returns `wifi::JOINED_SAVED` when the network (with its passphrase) was saved in the
    ///   kernel's part of the secret store (`/data`), to be joined again at every start; 0 when
    ///   it could not be (no `/data` volume).
    /// - `OP_LEAVE`: disconnects (the saved network stays: joined again at the next start).
    /// - `OP_FORGET`: disconnects and deletes the saved network.
    /// - `OP_STATUS`: `buf` receives a `WifiStatus`. No rights needed.
    ///
    /// `OP_JOIN`/`OP_LEAVE`/`OP_FORGET` need a resource with `MANAGE` or `NET_ADMIN`. Without a radio:
    /// `NET_DOWN` (status: `STATE_ABSENT`).
    pub const WIFI: u64 = 155;
    /// `bt(resource_h, op, arg, len) -> n`: Bluetooth (the Raspberry Pi's BCM43430A1, with
    /// `bt=on`), operations `bt::OP_*`:
    /// - `OP_STATUS`: `arg` receives a `BtStatus`. No rights needed.
    /// - `OP_LIST`: `arg` receives up to `len` `BtDevice`s (paired devices first, then those
    ///   seen by the last scan); returns how many. No rights needed.
    /// - `OP_SCAN`: `arg` 1 starts a 30 s scan for devices (results through `OP_LIST`), 0 stops.
    /// - `OP_PAIR`: `arg` points to a `BtAddr`: connects, pairs (bonding: the keys are kept in
    ///   the kernel's part of the secret store, `/data`) and, for a HID device, starts using it
    ///   as a keyboard/mouse. Returns at once: progress (and the passkey to type on a keyboard)
    ///   through `OP_STATUS`.
    /// - `OP_FORGET`: `arg` points to a `BtAddr`: disconnects and deletes the pairing.
    ///
    /// `OP_SCAN`/`OP_PAIR`/`OP_FORGET` need a resource with `MANAGE` or `NET_ADMIN`. Without
    /// Bluetooth: `NET_DOWN` (status: `STATE_ABSENT`). Errors: `INVALID`, `ACCESS`, `BUSY` (a
    /// pairing in progress), `LIMIT` (too many paired devices).
    pub const BT: u64 = 156;
    /// First and last numbers of the network range (`NOSYS` for unassigned ones).
    pub const NET_FIRST: u64 = 140;
    pub const NET_LAST: u64 = 159;

    // ---- randomness -------------------------------------------------------------------------
    /// `random(buf, len) -> len`. Fills `buf` with cryptographically secure random bytes from
    /// the kernel CSPRNG (ChaCha20 with fast key erasure, seeded and reseeded at most every
    /// minute from the machine's entropy source, virtio-rng). The first call after boot may
    /// wait for the entropy device; after that it never blocks. Fails closed: `UNSUPPORTED`
    /// if the machine has no entropy source (nothing is written, also for `len == 0`, which
    /// therefore probes availability). Errors: `FAULT` (a prefix may have been written).
    pub const RANDOM: u64 = 160;

    // ---- VideoCore services (`obj::VC_SERVICE`; the Raspberry Pi's GPU firmware) -------------
    /// `vc_open(resource_h, fourcc, versions) -> handle`. Opens the firmware service named by
    /// the four-character code (`fourcc`: first character in the top byte; `mmal`, `AUDS`...)
    /// over VCHIQ; `versions`: our version in the low 16 bits, the oldest one we work with
    /// above. Needs a resource with `rights::MEDIA` (the media services reach the camera too).
    /// The handle has `BASIC | READ | WRITE`; `READABLE` while messages wait, `PEER_CLOSED` once
    /// the firmware closed it. Errors: `ACCESS`, `UNSUPPORTED` (no VideoCore), `TIMED_OUT`,
    /// `REFUSED`... (`IO`: the firmware refused the service).
    pub const VC_OPEN: u64 = 161;
    /// `vc_send(h, buf, len) -> 0`. Needs `WRITE`. One message (`len <= vc::MSG_MAX`).
    pub const VC_SEND: u64 = 162;
    /// `vc_recv(h, buf, cap) -> len`. Needs `READ`. The oldest message. Errors: `SHOULD_WAIT`
    /// (none: wait for `READABLE`), `PEER_CLOSED` (closed and none left), `BUFFER_TOO_SMALL`
    /// (kept).
    pub const VC_RECV: u64 = 163;
    /// `vc_bulk(h, dir, vmo_h, offset, len) -> bytes`. Needs `WRITE` (`dir` `vc::BULK_TRANSMIT`)
    /// or `READ` (`vc::BULK_RECEIVE`) on the service and the VMO. Moves `len` bytes between the
    /// VMO (anonymous memory; its pages are committed) at `offset` and the firmware, as the
    /// service's protocol has announced; blocks until done (bounded). Returns the bytes moved.
    pub const VC_BULK: u64 = 164;

    /// `vc_buffer(resource_h, size, out_vc_handle: *mut u32) -> vmo_h`. Memory the VideoCore
    /// may use: `size` bytes (rounded up to pages, at most `vc::BUFFER_MAX`) of contiguous,
    /// zeroed RAM, given to the firmware's shared-memory service; its handle there (what MMAL
    /// zero-copy buffers name) goes to `out_vc_handle`. The VMO (`BASIC | READ | WRITE | MAP`)
    /// maps non-cacheable, as the firmware writes it; `DISPLAY_VIDEO` shows it. Its pages are
    /// freed once the last handle and mapping are gone *and* the firmware let go of it. Needs a
    /// resource with `rights::MEDIA`. Errors: `ACCESS`, `UNSUPPORTED`, `INVALID`, `NO_MEMORY`,
    /// `IO` (refused by the firmware).
    pub const VC_BUFFER: u64 = 165;

    // ---- GPIO (`obj::GPIO_PIN`; the Raspberry Pi's pins, see [`super::gpio`]) ---------------
    /// `gpio_open(pin, 0) -> handle`. Takes pin `pin` for the caller: no right is needed, but
    /// only the 40-pin header's GPIO pins (`gpio::FIRST..=gpio::LAST`) can be had, not one a
    /// driver uses (SD card, WiFi, Bluetooth) or one the firmware gave another function (a JTAG
    /// card's pins), and one handle at a time per pin. The handle has `BASIC | READ | WRITE`;
    /// closing it releases the pin, which keeps its mode and level (an LED stays lit) but stops
    /// detecting edges. Errors: `UNSUPPORTED` (no GPIO controller: not a Raspberry Pi),
    /// `INVALID` (no such pin), `ACCESS` (not a header pin, or in use by a driver or the
    /// firmware), `BUSY` (another handle has it).
    pub const GPIO_OPEN: u64 = 166;
    /// `gpio_config(h, mode, pull) -> 0`. Needs `WRITE`. `gpio::MODE_*`, `gpio::PULL_*`.
    pub const GPIO_CONFIG: u64 = 167;
    /// `gpio_read(h) -> 0 | 1`. Needs `READ`. The pin's level (an output reads what it drives).
    pub const GPIO_READ: u64 = 168;
    /// `gpio_write(h, level) -> 0`. Needs `WRITE`. Sets the level an output drives (also before
    /// it becomes one, so it starts at the right level).
    pub const GPIO_WRITE: u64 = 169;
    /// `gpio_watch(h, edges) -> 0`. Needs `READ`. Detects `gpio::EDGE_*` (0: none). Each edge
    /// counts, stamps the time and asserts `READABLE` until `GPIO_EVENTS` reads it. Errors:
    /// `UNSUPPORTED` (the controller's interrupt is not described).
    pub const GPIO_WATCH: u64 = 170;
    /// `gpio_events(h, out: *mut GpioEvents) -> count`. Needs `READ`. The edges since the last
    /// call (and the level now, the time of the last edge); clears `READABLE`.
    pub const GPIO_EVENTS: u64 = 171;
    /// `gpio_info(pin) -> flags`. Any pin's state, without taking it: `gpio::INFO_*`.
    pub const GPIO_INFO: u64 = 172;

    // ---- I2C, SPI, PWM (`obj::I2C_BUS`, `obj::SPI_BUS`, `obj::PWM`; see [`super::bus`]) -------
    // Like GPIO: no right is needed, one handle at a time per bus or channel, and opening one
    // takes its header pins (refused, `BUSY`, while a GPIO handle has one of them); closing
    // gives them back as inputs. Transfers block (interrupt-driven, bounded by a timeout).
    /// `i2c_open(bus, 0) -> handle`. Bus 1: SDA on GPIO 2, SCL on GPIO 3, 100 kHz. On the
    /// Raspberry Pi 4 also buses 3..=6: SDA/SCL on GPIO 4/5, 8/9, 12/13, 22/23 (internal pull-ups
    /// on). Errors: `UNSUPPORTED` (no controller), `INVALID` (another bus), `BUSY`, `ACCESS`.
    pub const I2C_OPEN: u64 = 173;
    /// `i2c_config(h, hz) -> 0`. Needs `WRITE`. The bus clock, `bus::I2C_MIN_HZ..=I2C_MAX_HZ`.
    pub const I2C_CONFIG: u64 = 174;
    /// `i2c_transfer(h, addr, wbuf, wlen, rbuf, rlen) -> rlen`. Needs `READ | WRITE`. Writes
    /// `wlen` bytes to the 7-bit address `addr`, then (a stop and a new start) reads `rlen`
    /// (either may be 0, not both; each at most `bus::MAX_TRANSFER`). Errors: `NOT_FOUND` (no
    /// acknowledge: nothing at `addr`, or it refused a byte), `TIMED_OUT` (the device held the
    /// clock too long), `INVALID`.
    pub const I2C_TRANSFER: u64 = 175;
    /// `spi_open(bus, 0) -> handle`. Bus 0: SCLK GPIO 11, MOSI 10, MISO 9, CE0 8, CE1 7; mode 0
    /// at 1 MHz. On the Raspberry Pi 4 also buses 3..=6: MISO/MOSI/SCLK on GPIO 1-3, 5-7, 13-15,
    /// 19-21, chip selects CE0/CE1 on 0/24, 4/25, 12/26, 18/27 (GPIO outputs the kernel drives).
    /// Errors as `I2C_OPEN`.
    pub const SPI_OPEN: u64 = 176;
    /// `spi_config(h, hz, mode) -> 0`. Needs `WRITE`. Clock (`bus::SPI_MIN_HZ..=SPI_MAX_HZ`,
    /// rounded down to what the divider gives) and `bus::SPI_MODE_*` (CPOL/CPHA) plus
    /// `bus::SPI_CS_HIGH`.
    pub const SPI_CONFIG: u64 = 177;
    /// `spi_transfer(h, cs, tx, rx, len) -> len`. Needs `READ | WRITE`. Full duplex: clocks
    /// `len` bytes out of `tx` (0: zeros) while reading `len` into `rx` (0: discarded), with chip
    /// select `cs` (0 or 1) active throughout. `len <= bus::MAX_TRANSFER`.
    pub const SPI_TRANSFER: u64 = 178;
    /// `pwm_open(channel, 0) -> handle`. Channel 0 on GPIO 18, 1 on GPIO 19. The PWM block also
    /// makes the headphone jack's sound: `BUSY` while a VideoCore audio service is open (and
    /// that service is refused, `BUSY`, while a channel is open). Errors as `I2C_OPEN`.
    pub const PWM_OPEN: u64 = 179;
    /// `pwm_set(h, period_ns, duty_ns) -> 0`. Needs `WRITE`. A square wave of `period_ns`
    /// (`bus::PWM_MIN_PERIOD_NS..=PWM_MAX_PERIOD_NS`), high for `duty_ns <= period_ns`, in steps
    /// of `bus::PWM_TICK_NS`; `period_ns == 0` stops it (the pin low).
    pub const PWM_SET: u64 = 180;

    // ---- UART (`obj::UART`; see [`super::uart`]) ---------------------------------------------
    /// `uart_open(port, flags) -> handle`. With `uart::OPEN_HEADER` in `flags`, `port` is a UART
    /// of the SoC on its header pins: 1 the mini UART (as port 0 below), and on the Raspberry
    /// Pi 4 2..=5, its PL011s: TXD/RXD on GPIO 0/1, 4/5, 8/9, 12/13 (`INVALID` for others).
    /// Without it: port 0, the mini UART on GPIO 14 (TXD, header pin 8) and
    /// 15 (RXD, pin 10), 115200 8N1. Free while Bluetooth has the full UART (the default); with
    /// Bluetooth off those pins are the serial console (`ACCESS`). While a port is open the CPU
    /// clock stays at its maximum (the mini UART's baud rate is divided from the core clock,
    /// which follows it). Ports 1 and up: USB serial adapters (FTDI, CP210x, CH340/CH341,
    /// CDC-ACM), in the order they were plugged in (`NOT_FOUND`: none with that number; calls on
    /// an unplugged one fail with `PEER_CLOSED`, which is also signalled). `READABLE` while
    /// received bytes wait, `WRITABLE` while the send queue has room. Errors as `I2C_OPEN`.
    pub const UART_OPEN: u64 = 181;
    /// `uart_config(h, baud) -> actual baud`. Needs `WRITE`. `uart::MIN_BAUD..=MAX_BAUD`.
    pub const UART_CONFIG: u64 = 182;
    /// `uart_read(h, buf, cap) -> n`. Needs `READ`. Received bytes (`SHOULD_WAIT`: none yet).
    pub const UART_READ: u64 = 183;
    /// `uart_write(h, buf, len) -> n`. Needs `WRITE`. Queues up to `len` bytes to send
    /// (`SHOULD_WAIT`: the queue is full).
    pub const UART_WRITE: u64 = 184;
    /// `uart_pending(h) -> n`. Bytes queued or in the transmitter, not yet on the wire.
    pub const UART_PENDING: u64 = 185;
    /// `led(which, mode) -> previous mode`: the board's LED `which` (`led::ACT`, `led::PWR`) to
    /// `mode` (`led::MODE_*`; `led::QUERY` only reads it). No right needed (as GPIO: chosen).
    /// Errors: `NOT_FOUND` (no such LED here: QEMU `virt`), `INVALID`.
    pub const LED: u64 = 186;

    // ---- H.265 decoding (`obj::HEVC_DECODER`; the Raspberry Pi 4's HEVC block) ---------------
    /// `hevc_open(resource_h) -> handle`. The Pi 4's H.265 decoder (its clock runs while a
    /// handle is open). Any number of handles: their pictures take turns on the block. Needs a
    /// resource with `rights::MEDIA`. The handle has `BASIC | WRITE`. Errors: `ACCESS`,
    /// `UNSUPPORTED` (no such block: not a Pi 4), `NO_MEMORY`.
    pub const HEVC_OPEN: u64 = 187;
    /// `hevc_decode(h, job: *const hevc::Job) -> 0`. Decodes one picture: runs the job's
    /// command list (phase 1), then reconstructs into its output buffer (phase 2); blocks until
    /// done (bounded). Needs `WRITE`. What the kernel checks is [`super::hevc`]'s contract.
    /// Errors: `INVALID` (a command or a parameter refused), `BAD_HANDLE`/`WRONG_TYPE` (a
    /// buffer that is not a `VC_BUFFER` VMO), `BUFFER_TOO_SMALL` (a picture or the bitstream
    /// does not fit its buffer), `IO` (the block reported a decoding error), `TIMED_OUT`,
    /// `NO_MEMORY`.
    pub const HEVC_DECODE: u64 = 188;

    // ---- Bluetooth audio (`obj::BT_AUDIO`: an A2DP headset or speaker) -----------------------
    /// `bt_audio_open(resource_h) -> handle`. The Bluetooth audio output: SBC frames written to
    /// it go to the connected A2DP headset or speaker (the kernel paces them at the stream's
    /// rate). One handle at a time (`BUSY` while another is open). Needs a resource with
    /// `rights::MEDIA`. The handle has `BASIC | READ | WRITE`; its signals: `WRITABLE` (room
    /// for half the queue), `SIGNALED` (the state or the configuration changed since the last
    /// `BT_AUDIO_INFO`). Errors: `ACCESS`, `BUSY`, `NET_DOWN` (no Bluetooth).
    pub const BT_AUDIO_OPEN: u64 = 189;
    /// `bt_audio_info(h, out: *mut BtAudioInfo) -> 0`: the stream's state, its SBC
    /// configuration (what frames must be), the queue and the play position. Clears
    /// `SIGNALED`. Needs `READ`.
    pub const BT_AUDIO_INFO: u64 = 190;
    /// `bt_audio_write(h, generation, frames, len) -> bytes taken`. Whole SBC frames of the
    /// configuration `generation` names (`BtAudioInfo::generation`), as many as fit the queue
    /// (0 when full: wait for `WRITABLE`). Needs `WRITE`. Errors: `BAD_STATE` (no stream, or
    /// another configuration now: re-read the info), `INVALID` (not whole frames).
    pub const BT_AUDIO_WRITE: u64 = 191;
    /// `bt_audio_control(h, op) -> 0`: `bt_audio::PLAY` (start streaming; the stream starts once
    /// the device answers), `PAUSE` (suspend it), `FLUSH` (drop what is queued). Needs `WRITE`.
    pub const BT_AUDIO_CONTROL: u64 = 192;

    // ---- hardware video decoder (`obj::VIDEO_DECODER`; the model is [`super::vdec`]) ---------
    /// `vdec_open(resource_h, codec, flags) -> handle`. Opens a decoding session for `codec`
    /// (`vdec::CODEC_H264`; `flags` 0). Needs a resource with `rights::MEDIA`. The handle has
    /// `BASIC | READ | WRITE`. Errors: `ACCESS`, `WRONG_TYPE`, `UNSUPPORTED` (no hardware
    /// decoder on this machine, or another codec), `BUSY` (a session is open: one at a time),
    /// `NO_MEMORY` (the media pool has no room for the session's buffers), `IO` (the firmware
    /// file is missing or the decoder did not start), `INVALID`.
    pub const VDEC_OPEN: u64 = 193;
    /// `vdec_feed(h, buf, len, timestamp) -> 0`. Needs `WRITE`. Queues one packet (whole NAL
    /// units, Annex B: an access unit, the parameter sets with the first one and after a flush)
    /// with `timestamp` (any value but `u64::MAX`), carried to the pictures decoded from it.
    /// `len <= vdec::PACKET_MAX`. Errors: `SHOULD_WAIT` (the input queue is full: wait for
    /// `WRITABLE`), `BAD_STATE` (after `CONTROL_DRAIN`, or the session stopped on an error),
    /// `NO_MEMORY`, `INVALID`.
    pub const VDEC_FEED: u64 = 194;
    /// `vdec_next(h, out: *mut VdecEvent, len) -> size`. Needs `READ`. Takes the oldest event
    /// (`vdec::EVENT_*`). Errors: `SHOULD_WAIT` (none: wait for `READABLE`),
    /// `BUFFER_TOO_SMALL`.
    pub const VDEC_NEXT: u64 = 195;
    /// `vdec_release(h, index, ticket) -> 0`. Needs `WRITE`. Gives the picture of an
    /// `EVENT_PICTURE` (its buffer `index` and `ticket`) back to the decoder, which may then write
    /// that buffer again. Errors: `BAD_STATE` (not held under that ticket: released already, or
    /// a flush or the session's end took it back; harmless), `INVALID`.
    pub const VDEC_RELEASE: u64 = 196;
    /// `vdec_buffer(h, set, index, out: *mut VdecBuffer) -> vmo_h`. Needs `READ`. Buffer
    /// `index` of buffer set `set` (announced by `EVENT_FORMAT`) as a VMO with `BASIC | READ |
    /// MAP` (never writable), and its layout into `out`. The VMO is physically contiguous
    /// memory below 4 GiB, what the board's display takes (`DISPLAY_VIDEO`); mapped, a picture
    /// reads right from the CPU once its `EVENT_PICTURE` was taken (the kernel invalidates the
    /// caches then). Errors: `NOT_FOUND` (no such set or index: an older set is gone once a new
    /// one is announced), `LIMIT`.
    pub const VDEC_BUFFER: u64 = 197;
    /// `vdec_control(h, op) -> 0`. Needs `WRITE`. `vdec::CONTROL_DRAIN`: the end of the stream
    /// (what is queued is decoded, the pictures the decoder holds back come out, then
    /// `EVENT_END`). `vdec::CONTROL_FLUSH`: a seek (see [`super::vdec`]). Errors: `INVALID`,
    /// `BAD_STATE` (the session stopped on an error: a flush restarts it).
    pub const VDEC_CONTROL: u64 = 198;

    // ---- Bluetooth microphone (`obj::BT_MIC`: a headset's, over the hands-free profile) ------
    /// `bt_mic_open(resource_h) -> handle`. Turns on the microphone of the connected headset,
    /// now or when one connects; it stays on until the handle is closed. Meanwhile the headset
    /// plays no music (Bluetooth has it do one or the other): the audio output is suspended.
    /// One handle at a time (`BUSY`). Needs a resource with `rights::MEDIA`. The handle has
    /// `BASIC | READ`; its signals: `READABLE` (`bt_mic::READABLE_BYTES` queued), `SIGNALED`
    /// (the state changed since the last `BT_MIC_INFO`). Errors: `ACCESS`, `BUSY`, `NET_DOWN`
    /// (no Bluetooth).
    pub const BT_MIC_OPEN: u64 = 199;
    /// `bt_mic_info(h, out: *mut BtMicInfo) -> 0`: the state, the codec and the counters.
    /// Clears `SIGNALED`. Needs `READ`.
    pub const BT_MIC_INFO: u64 = 200;
    /// `bt_mic_read(h, generation, buf, len) -> bytes`: what the headset sent in stream
    /// `generation` (`BtMicInfo::generation`), in the codec's form (`bt_mic::CODEC_*`). Needs
    /// `READ`. Errors: `SHOULD_WAIT` (nothing now), `BAD_STATE` (the stream ended, or another
    /// one is on: re-read the info).
    pub const BT_MIC_READ: u64 = 201;

    /// One past the highest syscall number.
    pub const COUNT: u64 = 202;
}

/// UART (`sys::UART_*`).
pub mod uart {
    /// `UART_OPEN` flag: `port` is the SoC's UART number on its header pins (1: the mini UART,
    /// as port 0; 2..=5: the Raspberry Pi 4's PL011s) instead of the port list.
    pub const OPEN_HEADER: u64 = 1;
    pub const MIN_BAUD: u64 = 300;
    pub const MAX_BAUD: u64 = 1_000_000;
    /// Receive and send queues, each.
    pub const QUEUE: usize = 4096;
}

/// I2C, SPI and PWM (`sys::I2C_*`, `SPI_*`, `PWM_*`) on the Raspberry Pi 3's header.
pub mod bus {
    /// Largest I2C or SPI transfer (each direction).
    pub const MAX_TRANSFER: usize = 4096;
    pub const I2C_MIN_HZ: u64 = 10_000;
    pub const I2C_MAX_HZ: u64 = 1_000_000;
    pub const SPI_MIN_HZ: u64 = 4_000;
    pub const SPI_MAX_HZ: u64 = 32_000_000;
    /// `SPI_CONFIG` modes: clock polarity (CPOL) and phase (CPHA).
    pub const SPI_MODE_0: u64 = 0;
    pub const SPI_MODE_1: u64 = 1;
    pub const SPI_MODE_2: u64 = 2;
    pub const SPI_MODE_3: u64 = 3;
    /// `SPI_CONFIG`: chip select active high (default: low).
    pub const SPI_CS_HIGH: u64 = 1 << 2;
    /// PWM resolution: the PWM clock runs at 9.6 MHz (the 19.2 MHz crystal halved).
    pub const PWM_TICK_NS: u64 = 104;
    pub const PWM_MIN_PERIOD_NS: u64 = 2 * PWM_TICK_NS;
    pub const PWM_MAX_PERIOD_NS: u64 = 400_000_000_000;
}

/// GPIO (`sys::GPIO_*`): the BCM2835's pins as the Raspberry Pi 3 wires them.
pub mod gpio {
    /// Pins of the controller.
    pub const PINS: u32 = 54;
    /// The 40-pin header's GPIO pins (BCM numbering), the ones `GPIO_OPEN` gives out.
    pub const FIRST: u32 = 2;
    pub const LAST: u32 = 27;
    /// `GPIO_CONFIG` modes.
    pub const MODE_INPUT: u64 = 0;
    pub const MODE_OUTPUT: u64 = 1;
    /// `GPIO_CONFIG` pull resistors.
    pub const PULL_NONE: u64 = 0;
    pub const PULL_DOWN: u64 = 1;
    pub const PULL_UP: u64 = 2;
    /// `GPIO_WATCH` edges.
    pub const EDGE_RISING: u64 = 1 << 0;
    pub const EDGE_FALLING: u64 = 1 << 1;
    /// `GPIO_INFO`: the pin's function (the controller's 3-bit code: 0 input, 1 output, other
    /// values an alternate function), its level, whether `GPIO_OPEN` refuses it (`RESERVED`)
    /// and whether a handle has it (`OWNED`).
    pub const INFO_FUNCTION: u64 = 0b111;
    pub const INFO_LEVEL: u64 = 1 << 3;
    pub const INFO_RESERVED: u64 = 1 << 4;
    pub const INFO_OWNED: u64 = 1 << 5;

    /// `GPIO_EVENTS`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct GpioEvents {
        /// Edges since the last `GPIO_EVENTS` (saturating).
        pub count: u32,
        /// The level now (0 or 1).
        pub level: u32,
        /// Monotonic time of the last edge, in nanoseconds (0: none yet).
        pub last_ns: u64,
    }
}

/// VideoCore services (`sys::VC_*`).
/// `HEVC_DECODE` (the BCM2711's HEVC block). A picture is decoded in two phases: phase 1 runs a
/// list of register writes ([`Cmd`]) that the block reads from memory (slice by slice: CABAC
/// state, slice messages, the bitstream to read), producing intermediate data in kernel-owned
/// buffers; phase 2 turns that into pixels in the output buffer, reading the reference pictures.
///
/// **The contract** (what the kernel checks; physical addresses never come from userspace):
/// * Every buffer is a `VC_BUFFER` VMO (contiguous; its base is page aligned).
/// * Commands write only phase-1 registers: [`REG_SPS0`]..=[`REG_STATUS`] (not `VERSION`),
///   [`REG_BFBASE`], [`REG_BFNUM`], [`REG_BFCONTROL`], [`REG_SLICECMDS`],
///   [`REG_BEGINTILEEND`], [`REG_TRANSFER`], and the block's tables: CABAC probabilities
///   [`PROB_BASE`] + 0..[`PROB_BYTES`], scaling factors [`SCALING_BASE`] +
///   0..[`SCALING_BYTES`], slice messages [`SLICE_MSG_BASE`] + 0..[`SLICE_MSG_BYTES`];
///   addresses multiples of 4. Never the intermediate buffers' registers, the command FIFO's
///   own, or phase 2's.
/// * [`REG_BFBASE`]'s value is a byte offset into the job's bitstream buffer (the kernel puts
///   the address there). A [`REG_BFNUM`] count needs a `BFBASE` before it, and the offset plus
///   the count plus [`BITSTREAM_PAD`] must fit the buffer (the block may read a little ahead).
///   A [`REG_BFCONTROL`] that starts reading (bit 7 clear) needs both, and its low 6 bits must
///   be the offset's (`offset & 63`); only bits 0..=7 may be set.
/// * Pictures (the output, the references, the collocated one) are SAND: 128-byte-wide
///   columns of `col_height` rows each, the luma rows first, the chroma (interleaved U/V) from
///   row `align8(height)`; `col_height >= align8(height) * 3 / 2`. 8-bit: 128 pixels per
///   column; 10-bit: 96 (three 10-bit samples per 32-bit word). After the columns, at
///   [`mv_offset`], each picture keeps its motion vectors (used when it is the collocated
///   picture); every picture buffer must hold [`picture_size`] bytes.
/// * `config2`'s bit depths (bits 0..=3, 4..=7; 8 or 10, equal) and `log2_ctb_size`
///   (bits 10..=12; 4..=6) must agree with the job: the kernel derives the number of CTB rows
///   from them.
pub mod hevc {
    /// One phase-1 register write.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Cmd {
        pub addr: u32,
        pub data: u32,
    }

    /// One picture to decode.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Job {
        /// User address of `cmd_count` [`Cmd`]s.
        pub cmds: u64,
        pub cmd_count: u32,
        /// `VC_BUFFER` VMO handles.
        pub bitstream: u32,
        pub output: u32,
        /// The collocated picture (temporal motion vectors), 0 if none.
        pub col: u32,
        /// The reference pictures by the index the slice messages use; 0: unused (the
        /// output buffer takes its place).
        pub refs: [u32; 16],
        pub width: u16,
        pub height: u16,
        /// Rows per 128-byte column.
        pub col_height: u32,
        /// 8 or 10.
        pub bit_depth: u32,
        /// Phase 2's configuration word (bit depths, CTB size, flags, chroma QP offsets).
        pub config2: u32,
        /// The picture's POC.
        pub currpoc: u32,
        /// Bit 0 ([`JOB_WRITE_MV`]): keep this picture's motion vectors (it may be a
        /// collocated picture later). Other bits zero.
        pub flags: u32,
    }

    pub const JOB_WRITE_MV: u32 = 1;

    pub const REG_SPS0: u32 = 0;
    pub const REG_SPS1: u32 = 4;
    pub const REG_PPS: u32 = 8;
    pub const REG_SLICE: u32 = 12;
    pub const REG_TILESTART: u32 = 16;
    pub const REG_TILEEND: u32 = 20;
    pub const REG_SLICESTART: u32 = 24;
    pub const REG_MODE: u32 = 28;
    pub const REG_LEFT0: u32 = 32;
    pub const REG_QP: u32 = 48;
    pub const REG_CONTROL: u32 = 52;
    pub const REG_STATUS: u32 = 56;
    pub const REG_VERSION: u32 = 60;
    pub const REG_BFBASE: u32 = 64;
    pub const REG_BFNUM: u32 = 68;
    pub const REG_BFCONTROL: u32 = 72;
    pub const REG_SLICECMDS: u32 = 96;
    pub const REG_BEGINTILEEND: u32 = 100;
    pub const REG_TRANSFER: u32 = 104;
    pub const PROB_BASE: u32 = 0x1000;
    pub const PROB_BYTES: u32 = 156;
    pub const SCALING_BASE: u32 = 0x2000;
    pub const SCALING_BYTES: u32 = 4064;
    pub const SLICE_MSG_BASE: u32 = 0x4000;
    /// 259 16-bit messages, one per word.
    pub const SLICE_MSG_BYTES: u32 = 259 * 4;
    /// Bytes a bitstream buffer keeps free after what a slice reads.
    pub const BITSTREAM_PAD: u64 = 64;
    /// The most commands one job may have.
    pub const CMDS_MAX: u32 = 1 << 18;
    pub const WIDTH_MAX: u32 = 4096;
    pub const HEIGHT_MAX: u32 = 2304;

    /// Whether `addr` is a register a command may write ([`REG_BFBASE`], [`REG_BFNUM`] and
    /// [`REG_BFCONTROL`] included: they have their own rules).
    pub fn writable(addr: u32) -> bool {
        const SINGLE: [u32; 6] = [
            REG_BFBASE,
            REG_BFNUM,
            REG_BFCONTROL,
            REG_SLICECMDS,
            REG_BEGINTILEEND,
            REG_TRANSFER,
        ];
        let table = |base: u32, len: u32| addr >= base && addr < base + len;
        addr.is_multiple_of(4)
            && ((REG_SPS0..=REG_STATUS).contains(&addr)
                || SINGLE.contains(&addr)
                || table(PROB_BASE, PROB_BYTES)
                || table(SCALING_BASE, SCALING_BYTES)
                || table(SLICE_MSG_BASE, SLICE_MSG_BYTES))
    }

    /// Why a command list breaks the contract.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum CheckError {
        /// Command `.0` writes a register commands may not write, or a value it may not have.
        Refused(usize),
        /// Command `.0` makes the block read past the bitstream buffer.
        PastBitstream(usize),
        /// Too many commands, or none.
        Count,
    }

    /// Checks a command list against the contract for a bitstream buffer of `bitstream_size`
    /// bytes, calling `each(i, value)` for every command that passes with the value the block is
    /// to get ([`REG_BFBASE`]: still the offset; the kernel turns it into an address).
    pub fn check(
        cmds: &[Cmd],
        bitstream_size: u64,
        mut each: impl FnMut(usize, u32),
    ) -> Result<(), CheckError> {
        if cmds.is_empty() || cmds.len() > CMDS_MAX as usize {
            return Err(CheckError::Count);
        }
        let mut offset: Option<u64> = None;
        let mut counted = false;
        for (i, c) in cmds.iter().enumerate() {
            if !writable(c.addr) {
                return Err(CheckError::Refused(i));
            }
            match c.addr {
                REG_BFBASE => {
                    if c.data as u64 >= bitstream_size {
                        return Err(CheckError::PastBitstream(i));
                    }
                    offset = Some(c.data as u64);
                    counted = false;
                }
                REG_BFNUM => {
                    let off = offset.ok_or(CheckError::Refused(i))?;
                    if off + c.data as u64 + BITSTREAM_PAD > bitstream_size {
                        return Err(CheckError::PastBitstream(i));
                    }
                    counted = true;
                }
                REG_BFCONTROL => {
                    if c.data & !0xff != 0 {
                        return Err(CheckError::Refused(i));
                    }
                    // Bit 7 clear starts reading: where and how much must be known.
                    if c.data & (1 << 7) == 0 {
                        let off = offset.ok_or(CheckError::Refused(i))?;
                        if !counted || (c.data & 63) as u64 != off & 63 {
                            return Err(CheckError::Refused(i));
                        }
                    }
                }
                _ => {}
            }
            each(i, c.data);
        }
        Ok(())
    }

    /// Pixels per 128-byte column.
    pub fn column_pixels(bit_depth: u32) -> u32 {
        if bit_depth > 8 { 96 } else { 128 }
    }

    pub fn align8(x: u32) -> u32 {
        x.div_ceil(8) * 8
    }

    /// Bytes of the columns of a `width`-pixel picture with `col_height` rows per column.
    pub fn image_size(width: u32, col_height: u32, bit_depth: u32) -> u64 {
        width.div_ceil(column_pixels(bit_depth)) as u64 * col_height as u64 * 128
    }

    /// Where a picture's motion vectors start (after the columns, 4 KiB aligned).
    pub fn mv_offset(width: u32, col_height: u32, bit_depth: u32) -> u64 {
        image_size(width, col_height, bit_depth).div_ceil(4096) * 4096
    }

    /// Bytes of a picture's motion vectors: a row of `align64(width)` bytes per 16 lines of the
    /// 64-aligned height.
    pub fn mv_size(width: u32, height: u32) -> u64 {
        width.div_ceil(64) as u64 * 64 * (height.div_ceil(64) as u64 * 64 / 16)
    }

    /// The bytes a picture buffer must have.
    pub fn picture_size(width: u32, height: u32, col_height: u32, bit_depth: u32) -> u64 {
        mv_offset(width, col_height, bit_depth) + mv_size(width, height)
    }
}

pub mod vc {
    /// Largest message (a VCHIQ slot less its header).
    pub const MSG_MAX: usize = 4088;
    /// `VC_BULK` directions.
    pub const BULK_TRANSMIT: u64 = 0;
    pub const BULK_RECEIVE: u64 = 1;
    /// `VC_BULK`: the largest transfer.
    pub const BULK_MAX: usize = 64 << 20;
    /// `VC_BUFFER`: the largest buffer.
    pub const BUFFER_MAX: usize = 16 << 20;
}

/// The hardware video decoder (`sys::VDEC_*`, `obj::VIDEO_DECODER`): the Amlogic S905X3
/// boards' H.264 decoder (the Banana Pi BPI-M5 and BPI-M2 Pro). Machines without one answer
/// `VDEC_OPEN` with `UNSUPPORTED`.
///
/// # Model
/// One session at a time on the machine. It runs in the kernel (a thread of its own talks to
/// the decoder); the handle is a queue each way, and the client waits on it with its other
/// handles:
/// * **Input**: `VDEC_FEED` copies one packet and its timestamp into the session's queue (at
///   most [`INPUT_PACKETS`] packets and [`INPUT_BYTES`] bytes); `WRITABLE` is asserted while
///   there is room. Back-pressure starts at the pictures: the decoder stops while the client
///   holds every picture buffer, its stream ring then fills, then the queue.
/// * **Output**: `VDEC_NEXT` takes the next event, `READABLE` while one waits:
///   [`EVENT_FORMAT`] announces a buffer set (`set`, `count` buffers, the stream's size) before
///   its first picture; [`EVENT_PICTURE`] says buffer `index` of `set` holds a picture
///   (timestamp, visible size and crop, [`PICTURE_ERROR`]) and gives it a `ticket`;
///   [`EVENT_END`] follows the last picture after [`CONTROL_DRAIN`]; [`EVENT_ERROR`] says the
///   session stopped (`error` an `err` code, `reason` a [`REASON_*`](REASON_MEMORY)). Pictures
///   come in presentation order.
/// * **Buffers**: a set is fixed for a stream size: the client gets each buffer once
///   (`VDEC_BUFFER`: a read-only VMO and its NV12 layout) and registers it with the compositor
///   once. A stream whose size changes needs [`CONTROL_FLUSH`] (`EVENT_ERROR` with
///   [`REASON_RESOLUTION`]); the next picture then comes with a new set.
/// * **Pictures** are the client's until `VDEC_RELEASE` with their ticket; then the decoder may
///   write the buffer again. The client keeps a picture that is on screen until the display has
///   the next one (a replaced picture may be read until the next vertical sync).
/// * **Flush** ([`CONTROL_FLUSH`], for a seek): the queue, the decoded pictures and every
///   ticket are dropped, the decoder is stopped and started again with the same buffer set,
///   which stays valid (nothing to register again). From then on the decoder may write any
///   buffer of the set, the one on screen included: hide the picture first. Feed again from a
///   key frame with its parameter sets.
///
/// # Lifetime
/// A buffer's memory goes back to the media pool only when the last reference is gone: the
/// session's, every handle and mapping of its VMO, and the display's while it shows it. A new
/// session never receives memory a VMO still holds. Closing the last handle to the session,
/// or the process ending, stops it and powers the decoder down; `VDEC_OPEN` waits up to a
/// second for a session that is closing.
pub mod vdec {
    /// `VDEC_OPEN` codecs.
    pub const CODEC_H264: u64 = 1;
    /// The input queue: packets and bytes.
    pub const INPUT_PACKETS: usize = 16;
    pub const INPUT_BYTES: usize = 8 << 20;
    /// The largest packet `VDEC_FEED` takes.
    pub const PACKET_MAX: usize = 4 << 20;
    /// `VdecEvent::kind`.
    pub const EVENT_FORMAT: u32 = 1;
    pub const EVENT_PICTURE: u32 = 2;
    pub const EVENT_END: u32 = 3;
    pub const EVENT_ERROR: u32 = 4;
    /// `VdecEvent::flags`: the decoder flagged errors in this picture.
    pub const PICTURE_ERROR: u32 = 1;
    /// `VdecBuffer::format`: NV12 (`display::VIDEO_NV12`).
    pub const FORMAT_NV12: u32 = super::display::VIDEO_NV12;
    /// `VDEC_CONTROL` operations.
    pub const CONTROL_DRAIN: u64 = 1;
    pub const CONTROL_FLUSH: u64 = 2;
    /// `EVENT_ERROR` reasons. The media pool has no room for the stream's pictures.
    pub const REASON_MEMORY: u32 = 1;
    /// The decoder refused the picture size (`VdecEvent::width`/`height` when known).
    pub const REASON_SIZE: u32 = 2;
    /// The decoder's firmware gave up on the stream.
    pub const REASON_STREAM: u32 = 3;
    /// The decoder stopped answering.
    pub const REASON_TIMEOUT: u32 = 4;
    /// The picture size changed in the stream: flush and feed again.
    pub const REASON_RESOLUTION: u32 = 5;
    /// Anything else.
    pub const REASON_OTHER: u32 = 6;
}

/// `VDEC_NEXT`'s event (72 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VdecEvent {
    /// `vdec::EVENT_*`.
    pub kind: u32,
    /// The buffer set (`EVENT_FORMAT`, `EVENT_PICTURE`).
    pub set: u32,
    /// `EVENT_PICTURE`: the buffer holding it.
    pub index: u32,
    /// `EVENT_PICTURE`: `vdec::PICTURE_ERROR`.
    pub flags: u32,
    /// `EVENT_PICTURE`: what `VDEC_RELEASE` names it by.
    pub ticket: u32,
    /// `EVENT_FORMAT`: buffers in the set.
    pub count: u32,
    /// `EVENT_PICTURE`: the timestamp of the packet it came from (`u64::MAX`: none matched).
    pub timestamp: u64,
    /// The visible size (`EVENT_FORMAT`, `EVENT_PICTURE`, `EVENT_ERROR` with `REASON_SIZE`).
    pub width: u32,
    pub height: u32,
    /// The part of the buffer to show (always at 0, 0 today, the visible size).
    pub crop: DisplayRect,
    /// `EVENT_ERROR`: an `err` code and a `vdec::REASON_*`.
    pub error: i32,
    pub reason: u32,
    /// `EVENT_PICTURE`: microseconds from its packet reaching the decoder to the picture
    /// coming out (decode plus reordering).
    pub latency_us: u32,
    pub _reserved: u32,
}

/// `VDEC_BUFFER`'s layout of a picture buffer (48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VdecBuffer {
    /// `vdec::FORMAT_NV12`.
    pub format: u32,
    /// Bytes of the VMO.
    pub size: u32,
    /// Luma and interleaved chroma: byte offsets in the VMO and bytes per row.
    pub offsets: [u32; 2],
    pub pitches: [u32; 2],
    /// The visible size and the coded one (whole macroblocks).
    pub width: u32,
    pub height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    /// Rows of each plane in the buffer.
    pub luma_rows: u32,
    pub chroma_rows: u32,
}

const _: () = assert!(
    core::mem::size_of::<VdecEvent>() == 72 && core::mem::size_of::<VdecBuffer>() == 48
);

/// Error codes. Syscalls return `-(code)`.
pub mod err {
    pub const NOSYS: i64 = 1;
    pub const INVALID: i64 = 2;
    pub const BAD_HANDLE: i64 = 3;
    pub const WRONG_TYPE: i64 = 4;
    pub const ACCESS: i64 = 5;
    pub const NO_MEMORY: i64 = 6;
    pub const FAULT: i64 = 7;
    pub const SHOULD_WAIT: i64 = 8;
    pub const PEER_CLOSED: i64 = 9;
    pub const TIMED_OUT: i64 = 10;
    pub const NOT_FOUND: i64 = 11;
    pub const ALREADY_EXISTS: i64 = 12;
    pub const BUFFER_TOO_SMALL: i64 = 13;
    pub const LIMIT: i64 = 14;
    pub const BUSY: i64 = 15;
    pub const NOT_DIR: i64 = 16;
    pub const IS_DIR: i64 = 17;
    pub const BAD_ELF: i64 = 18;
    pub const IO: i64 = 19;
    pub const UNSUPPORTED: i64 = 20;
    pub const NAME_TOO_LONG: i64 = 21;
    pub const CANCELED: i64 = 22;
    pub const OUT_OF_RANGE: i64 = 23;
    pub const BAD_STATE: i64 = 24;
    /// Directory not empty.
    pub const NOT_EMPTY: i64 = 25;
    /// The filesystem is full (the operation changed nothing).
    pub const NO_SPACE: i64 = 26;
    /// The filesystem is read-only (the system image; a disk switched read-only after an
    /// error).
    pub const READ_ONLY: i64 = 27;
    /// Rename between different filesystems.
    pub const CROSS_DEVICE: i64 = 28;
    /// The peer refused the connection (TCP RST to our SYN, ICMP port unreachable).
    pub const CONN_REFUSED: i64 = 29;
    /// The connection was reset by the peer.
    pub const CONN_RESET: i64 = 30;
    /// No route to the destination (no address/gateway, neighbour unresolved, ICMP
    /// unreachable).
    pub const UNREACHABLE: i64 = 31;
    /// The local address/port is in use.
    pub const ADDR_IN_USE: i64 = 32;
    pub const NOT_CONNECTED: i64 = 33;
    /// No network: no interface, networking disabled (`net=off`) or link down.
    pub const NET_DOWN: i64 = 34;
    /// A datagram larger than the path MTU (no IP fragmentation).
    pub const TOO_BIG: i64 = 35;

    /// Short name of an error code (for logs).
    pub fn name(code: i64) -> &'static str {
        match code {
            NOSYS => "NOSYS",
            INVALID => "INVALID",
            BAD_HANDLE => "BAD_HANDLE",
            WRONG_TYPE => "WRONG_TYPE",
            ACCESS => "ACCESS",
            NO_MEMORY => "NO_MEMORY",
            FAULT => "FAULT",
            SHOULD_WAIT => "SHOULD_WAIT",
            PEER_CLOSED => "PEER_CLOSED",
            TIMED_OUT => "TIMED_OUT",
            NOT_FOUND => "NOT_FOUND",
            ALREADY_EXISTS => "ALREADY_EXISTS",
            BUFFER_TOO_SMALL => "BUFFER_TOO_SMALL",
            LIMIT => "LIMIT",
            BUSY => "BUSY",
            NOT_DIR => "NOT_DIR",
            IS_DIR => "IS_DIR",
            BAD_ELF => "BAD_ELF",
            IO => "IO",
            UNSUPPORTED => "UNSUPPORTED",
            NAME_TOO_LONG => "NAME_TOO_LONG",
            CANCELED => "CANCELED",
            OUT_OF_RANGE => "OUT_OF_RANGE",
            BAD_STATE => "BAD_STATE",
            NOT_EMPTY => "NOT_EMPTY",
            NO_SPACE => "NO_SPACE",
            READ_ONLY => "READ_ONLY",
            CROSS_DEVICE => "CROSS_DEVICE",
            CONN_REFUSED => "CONN_REFUSED",
            CONN_RESET => "CONN_RESET",
            UNREACHABLE => "UNREACHABLE",
            ADDR_IN_USE => "ADDR_IN_USE",
            NOT_CONNECTED => "NOT_CONNECTED",
            NET_DOWN => "NET_DOWN",
            TOO_BIG => "TOO_BIG",
            _ => "?",
        }
    }
}

/// Kernel object types (`HandleInfo::obj_type`).
pub mod obj {
    pub const PROCESS: u32 = 1;
    pub const THREAD: u32 = 2;
    pub const VMO: u32 = 3;
    pub const CHANNEL: u32 = 4;
    pub const FILE: u32 = 5;
    pub const TIMER: u32 = 6;
    /// Privilege token (root resource: power off).
    pub const RESOURCE: u32 = 7;
    /// Serial console byte stream (readable/writable like a file).
    pub const CONSOLE: u32 = 8;
    /// The screen: framebuffer, presents, hardware cursor (only init receives one).
    pub const DISPLAY: u32 = 9;
    /// A queue of input events from every input device (only init receives one).
    pub const INPUT_QUEUE: u32 = 10;
    /// A network socket (TCP, UDP or ICMP echo), see [`super::net`].
    pub const SOCKET: u32 = 11;
    /// Change notification for the network interface (`sys::NET_WATCH`).
    pub const NET_WATCH: u32 = 12;
    /// A VideoCore service (`VC_OPEN`).
    pub const VC_SERVICE: u32 = 13;
    /// A GPIO pin (`GPIO_OPEN`).
    pub const GPIO_PIN: u32 = 14;
    /// An I2C bus (`I2C_OPEN`).
    pub const I2C_BUS: u32 = 15;
    /// An SPI bus (`SPI_OPEN`).
    pub const SPI_BUS: u32 = 16;
    /// A PWM channel (`PWM_OPEN`).
    pub const PWM: u32 = 17;
    /// A serial port (`UART_OPEN`).
    pub const UART: u32 = 18;
    /// The Pi 4's H.265 decoder (`HEVC_OPEN`).
    pub const HEVC_DECODER: u32 = 19;
    /// Change notification for removable volumes (`sys::FS_MEDIA_WATCH`).
    pub const MEDIA_WATCH: u32 = 20;
    /// The Bluetooth audio output (`sys::BT_AUDIO_OPEN`).
    pub const BT_AUDIO: u32 = 21;
    /// A hardware video decoding session on the Amlogic boards (`VDEC_OPEN`).
    pub const VIDEO_DECODER: u32 = 22;
    /// A Bluetooth headset's microphone (`sys::BT_MIC_OPEN`).
    pub const BT_MIC: u32 = 23;
}

/// Handle rights.
pub mod rights {
    pub const DUPLICATE: u32 = 1 << 0;
    pub const TRANSFER: u32 = 1 << 1;
    pub const READ: u32 = 1 << 2;
    pub const WRITE: u32 = 1 << 3;
    pub const EXECUTE: u32 = 1 << 4;
    pub const MAP: u32 = 1 << 5;
    pub const WAIT: u32 = 1 << 6;
    /// Control the object: kill a process, power off with a resource, change a display mode.
    pub const MANAGE: u32 = 1 << 7;
    /// On a resource: open any process by pid (`PROCESS_OPEN`).
    pub const OPEN_PROCESS: u32 = 1 << 8;
    /// On a resource: reconfigure the network interface (`NET_CONFIGURE`), nothing else.
    pub const NET_ADMIN: u32 = 1 << 9;
    /// On a resource: read, write and remove records of the protected secret store
    /// (`SECRET_READ`, `SECRET_WRITE`, `SECRET_REMOVE`), nothing else. Not implied by
    /// `MANAGE`.
    pub const SECRETS: u32 = 1 << 10;
    /// Resource: may open the media hardware: the VideoCore's services (`VC_OPEN`: video
    /// decode, audio, camera; `VC_BUFFER`) and a hardware video decoder (`VDEC_OPEN`).
    pub const MEDIA: u32 = 1 << 11;
    /// `HANDLE_DUPLICATE`: keep the same rights.
    pub const SAME: u32 = u32::MAX;
    pub const BASIC: u32 = DUPLICATE | TRANSFER | WAIT;
}

/// Signal bits (`WaitItem::signals` / `observed`).
pub mod signals {
    /// Channel: a message is queued. Console, input queue: input is available. Socket:
    /// data, end of stream or an error can be read; listener: a connection can be accepted.
    /// GPIO pin: an edge it watches happened since the last `GPIO_EVENTS`. Video decoder: an
    /// event waits for `VDEC_NEXT`.
    pub const READABLE: u32 = 1 << 0;
    /// Channel: the peer's queue has room. Socket: connected and the send buffer has room
    /// (also asserted when a connect failed: the next call reports the error). Video decoder:
    /// its input queue has room for a packet.
    pub const WRITABLE: u32 = 1 << 1;
    /// Channel: the other endpoint is closed. Socket: the peer will send nothing more
    /// (FIN received, reset, timed out, closed).
    pub const PEER_CLOSED: u32 = 1 << 2;
    /// Process / thread: it has exited.
    pub const TERMINATED: u32 = 1 << 3;
    /// Timer: the deadline passed. Net watch: the interface changed since the last
    /// `NET_INFO` through it.
    pub const SIGNALED: u32 = 1 << 4;
    /// Display: every present submitted so far has completed (the host has copied the
    /// pixels): the whole framebuffer may be drawn again. See [`super::display`].
    pub const PRESENT_DONE: u32 = 1 << 5;
    /// Display: the mode was changed, or the host would like another one; re-query with
    /// `DISPLAY_INFO` (which clears it).
    pub const MODE_CHANGED: u32 = 1 << 6;
}

/// `VM_MAP` / `VM_PROTECT` flags.
pub mod vm {
    pub const READ: u32 = 1 << 0;
    pub const WRITE: u32 = 1 << 1;
    pub const EXEC: u32 = 1 << 2;
    pub const FIXED: u32 = 1 << 8;
    pub const PAGE_SIZE: usize = 4096;
}

/// `FS_OPEN` flags, `FILE_SEEK` whence, `DirEntry::kind`, `Stat` / `StatFs` flags.
pub mod fs {
    pub const READ: u32 = 1 << 0;
    pub const WRITE: u32 = 1 << 1;
    /// `FS_OPEN`: create a missing regular file.
    pub const CREATE: u32 = 1 << 2;
    /// `FS_OPEN` with `CREATE`: the file must not exist yet.
    pub const EXCL: u32 = 1 << 3;
    /// `FS_OPEN` with `WRITE`: truncate to size 0.
    pub const TRUNC: u32 = 1 << 4;
    /// `FS_OPEN` with `WRITE`: writes go to the end of the file.
    pub const APPEND: u32 = 1 << 5;
    /// `FS_OPEN`: must be a directory.
    pub const DIRECTORY: u32 = 1 << 6;
    /// `FILE_SET_TIMES`: leave this time unchanged.
    pub const TIME_OMIT: u64 = u64::MAX;
    /// `FILE_SET_TIMES`: set this time to now.
    pub const TIME_NOW: u64 = u64::MAX - 1;
    /// `Stat::flags` / `StatFs::flags`: the filesystem is read-only.
    pub const FLAG_READ_ONLY: u32 = 1 << 0;
    /// `StatFs::flags`: the filesystem hit an I/O or corruption error and was switched to
    /// read-only (it shows the last committed state; reboot to remount read-write).
    pub const FLAG_ERRORS: u32 = 1 << 1;
    pub const SEEK_SET: u32 = 0;
    pub const SEEK_CUR: u32 = 1;
    pub const SEEK_END: u32 = 2;
    pub const KIND_FILE: u32 = 1;
    pub const KIND_DIR: u32 = 2;
    pub const KIND_DEVICE: u32 = 3;
    /// The protected secret store: a directory of this name at the root of the data volume
    /// (`/data/.secrets`), reached only through `sys::SECRET_*`.
    pub const SECRETS_DIR: &str = ".secrets";
    /// `FS_FORMAT` kinds: FAT (FAT32; FAT16/FAT12 on volumes too small for it) and exFAT.
    pub const FORMAT_FAT: u64 = 1;
    pub const FORMAT_EXFAT: u64 = 2;

    /// A valid record name of the secret store: 1..=`limits::SECRET_NAME_MAX` bytes of
    /// `[a-z0-9_-]`.
    /// Names starting with this are the kernel's own records (the saved WiFi network): the
    /// `SECRET_*` syscalls refuse them (`ACCESS`), so no program can read them back.
    pub const KERNEL_SECRET_PREFIX: &[u8] = b"sys-";

    pub fn valid_secret_name(name: &[u8]) -> bool {
        !name.is_empty()
            && name.len() <= super::limits::SECRET_NAME_MAX
            && name
                .iter()
                .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
    }
}

/// Display object constants and the frame protocol.
///
/// # Frame protocol (single-buffered framebuffer)
/// The framebuffer is ordinary guest RAM that the host *copies* (virtio-gpu
/// `TRANSFER_TO_HOST_2D`) when a present is processed; nothing scans it out directly. So:
///
/// 1. `DISPLAY_INFO` for the mode, `DISPLAY_FRAMEBUFFER(CACHE_DEFAULT)` and map the VMO
///    read+write. Pixel `(x, y)` is the `u32` at byte `y * stride + x * 4`.
/// 2. Draw the frame's changes, then `DISPLAY_PRESENT(damage rects)` → `seq`.
/// 3. Until the present completes, the host may still be reading those rectangles: **do not
///    write pixels inside a rectangle of an in-flight present** (you would show a half-drawn
///    frame). Pixels outside every in-flight rectangle may be written at any time.
/// 4. Completion: `PRESENT_DONE` is asserted once every submitted present has completed
///    (`DisplayInfo::presented_seq >= seq` gives per-present detail). The simple, tear-free
///    loop is: wait for input/timer → draw → present → wait `PRESENT_DONE` → repeat. Include
///    `PRESENT_DONE` in the wait set only while a present is in flight (it is level-triggered
///    and stays asserted when idle).
/// 5. Pacing: without `display::FLAG_VSYNC` there is no vblank. Draw at most once per
///    `1e6 / refresh_mhz` ms (a timer), and never more often than presents complete; draw
///    nothing when nothing changed (0 % CPU).
/// 6. With `display::FLAG_VSYNC` (a real display flipping buffers: the Banana Pi's VPU) a
///    present is copied at once but shown at the next vertical sync, and completes there:
///    `PRESENT_DONE` rises in the vertical-sync interrupt, and `refresh_mhz` is the display's
///    real rate (as measured, not the nominal one). A frame drawn right after a completion waits
///    a whole period before it is shown; to show fresh input, start drawing just before the
///    next sync instead ("late latching": the last completion seen gives the phase, the period
///    comes from `refresh_mhz`; leave the time a frame costs, from drawing to `DISPLAY_PRESENT`
///    returning, plus a margin). A present that returns after the sync is shown one period
///    later. The compositor's arithmetic is `vibe_wm::pacing`.
///
/// The hardware cursor is composed by the host and never touches the framebuffer: moving it
/// needs no redraw. With `DISPLAY_TRACK_CURSOR` the kernel moves it from the input interrupt
/// (no userspace round trip per mouse packet); the compositor only sets cursor images.
///
/// Ownership: only init receives the display (with every right); it hands duplicates on.
/// The last process that presented or changed the cursor is the display's *controller*; when
/// it dies the kernel hides the cursor and stops cursor tracking (the last frame stays on
/// screen), and any other holder can take over immediately.
pub mod display {
    /// `DisplayInfo::format`: `0xXXRRGGBB`, alpha ignored (virtio-gpu `B8G8R8X8`).
    pub const FORMAT_XRGB8888: u32 = 1;
    /// `DisplayInfo::format`: `0xAARRGGBB` premultiplied.
    pub const FORMAT_ARGB8888: u32 = 2;
    /// Cursor images are `CURSOR_SIZE x CURSOR_SIZE` pixels.
    pub const CURSOR_SIZE: u32 = 64;
    /// Rectangles per `DISPLAY_PRESENT`.
    pub const RECTS_MAX: usize = 64;
    /// Modes listed by `DISPLAY_MODES`.
    pub const MODES_MAX: usize = 32;
    /// `DisplayInfo::flags`: the hardware cursor is shown.
    pub const FLAG_CURSOR_VISIBLE: u32 = 1 << 0;
    /// `DisplayInfo::flags`: the kernel moves the cursor from pointer input.
    pub const FLAG_CURSOR_TRACKING: u32 = 1 << 1;
    /// `DisplayInfo::flags`: the display has no hardware cursor (a firmware or `ramfb`
    /// framebuffer): `DISPLAY_SET_CURSOR` and enabling `DISPLAY_TRACK_CURSOR` fail with
    /// `UNSUPPORTED`; `DISPLAY_MOVE_CURSOR` only records the position and `DISPLAY_HIDE_CURSOR`
    /// does nothing. Draw the pointer into the framebuffer.
    pub const FLAG_NO_HW_CURSOR: u32 = 1 << 2;
    /// `DisplayInfo::flags`: the mode is fixed (set up by firmware): `DISPLAY_SET_MODE` fails
    /// with `UNSUPPORTED`.
    pub const FLAG_FIXED_MODE: u32 = 1 << 3;
    /// `DisplayInfo::flags`: the framebuffer is scanned out directly (no copy at present):
    /// writes may become visible before `DISPLAY_PRESENT`, and presents complete at once.
    pub const FLAG_DIRECT_SCANOUT: u32 = 1 << 4;
    /// `DisplayInfo::flags`: the display has a video plane (`DISPLAY_VIDEO`).
    pub const FLAG_VIDEO_PLANE: u32 = 1 << 5;
    /// `DisplayInfo::flags`: presents complete at a vertical sync of a real display (see the
    /// frame protocol, point 6); `DisplayInfo::refresh_mhz` is its real rate.
    pub const FLAG_VSYNC: u32 = 1 << 6;
    /// `DISPLAY_VIDEO`: the most planes in one list.
    pub const VIDEO_PLANES_MAX: usize = 40;
    /// `VideoPlane::format`: 8-bit Y, then U and V at half resolution both ways (I420).
    pub const VIDEO_I420: u32 = 1;
    /// `VideoPlane::format`: 32-bit premultiplied `0xAARRGGBB` (the framebuffer's format), one
    /// plane: `offsets[0]`, `pitches[0]` (bytes). Any position and size.
    pub const VIDEO_ARGB: u32 = 2;
    /// `VideoPlane::format`: SAND, 8-bit (what the Raspberry Pi 4's HEVC block writes,
    /// `vibe_abi::hevc`): 128-byte-wide columns of `pitches[0]` rows each, luma rows from
    /// `offsets[0]`, interleaved U/V rows from `offsets[1]` (both multiples of 128, inside the
    /// first column's rows). The HVS5 only. The source rectangle's x a multiple of 2.
    pub const VIDEO_SAND8: u32 = 3;
    /// `VideoPlane::format`: SAND, 10-bit (three samples per 32-bit word, 96 pixels per column
    /// row); otherwise as [`VIDEO_SAND8`]. The source rectangle's x a multiple of 12.
    pub const VIDEO_SAND10: u32 = 4;
    /// `VideoPlane::format`: 8-bit Y, then one plane of interleaved Cb, Cr pairs at half
    /// resolution both ways (NV12; `offsets`/`pitches` entries 0 and 1, entry 2 zero).
    pub const VIDEO_NV12: u32 = 5;
    /// `DisplayInfo::video_caps`: format `f` is taken when bit `f` is set
    /// (`1 << VIDEO_I420`, `1 << VIDEO_ARGB`, `1 << VIDEO_SAND8`, `1 << VIDEO_NV12`...).
    pub const fn video_format_bit(f: u32) -> u32 {
        if f < 16 { 1 << f } else { 0 }
    }
    /// `DisplayInfo::video_caps`: pictures are `VC_BUFFER` VMOs (the Pi's firmware memory).
    pub const VIDEO_MEM_VC: u32 = 1 << 16;
    /// `DisplayInfo::video_caps`: pictures are physically contiguous VMOs (below 4 GiB on the
    /// Amlogic boards; the display does no cache maintenance: a picture written by the CPU
    /// must be cleaned to memory by its writer).
    pub const VIDEO_MEM_CONTIGUOUS: u32 = 1 << 17;
    /// `VideoPlane::flags`: BT.709 colours (HD video), else BT.601 (I420 and NV12 only).
    pub const VIDEO_BT709: u32 = 1;
    /// `VideoPlane::flags`: over the framebuffer (a window animating on the display), else
    /// under it. Planes over it come after the ones under it in the list.
    pub const VIDEO_ABOVE: u32 = 1 << 1;
    /// `VideoPlane::flags` bits 8..16: how far the plane is faded out (0 opaque, 255 invisible);
    /// its own alpha (ARGB) is multiplied by what is left.
    pub const VIDEO_FADE_SHIFT: u32 = 8;
    pub const VIDEO_FADE_MASK: u32 = 0xff << VIDEO_FADE_SHIFT;
    /// `DISPLAY_FRAMEBUFFER` cache modes. Default: normal write-back cacheable memory — what
    /// the host reads (coherent with the guest's caches on HVF/KVM, irrelevant under TCG) and
    /// by far the fastest to draw into.
    pub const CACHE_DEFAULT: u32 = 0;
    /// Normal non-cacheable ("write-combining"). Benchmarks only.
    pub const CACHE_WRITE_COMBINE: u32 = 1;
    /// Device-nGnRE: every access goes to memory, unaligned/pair accesses fault.
    /// Benchmarks only.
    pub const CACHE_DEVICE: u32 = 2;
}

/// A picture on the video plane (`DISPLAY_VIDEO`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoPlane {
    /// The VMO holding the picture: a `VC_BUFFER` or a physically contiguous one, as
    /// `DisplayInfo::video_caps` says.
    pub vmo: u32,
    /// `display::VIDEO_*` format.
    pub format: u32,
    /// `display::VIDEO_BT709`: the colour matrix (else BT.601); limited range either way.
    pub flags: u32,
    /// The picture's size in pixels (both even).
    pub width: u32,
    pub height: u32,
    /// Byte offsets of the planes in the buffer, and their row pitches: Y, U, V (I420) or Y,
    /// CbCr, unused and zero (NV12).
    pub offsets: [u32; 3],
    pub pitches: [u32; 3],
    /// The part of the picture shown (even position and size).
    pub src: DisplayRect,
    /// Where on the screen it goes, scaled.
    pub dst: DisplayRect,
}

/// A rectangle of screen pixels (`DISPLAY_PRESENT`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl DisplayRect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }
}

/// One mode of `DISPLAY_MODES` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    /// Refresh rate in millihertz (0: unknown).
    pub refresh_mhz: u32,
    pub _reserved: u32,
}

/// `DISPLAY_INFO`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DisplayInfo {
    pub width: u32,
    pub height: u32,
    /// Bytes per framebuffer row.
    pub stride: u32,
    /// `display::FORMAT_*`.
    pub format: u32,
    /// Size of the framebuffer VMO in bytes (`stride * height` rounded up to pages).
    pub fb_size: u64,
    /// Pacing hint: the refresh rate in millihertz. Without `display::FLAG_VSYNC` the host's
    /// (no vblank is delivered); with it the display's real rate.
    pub refresh_mhz: u32,
    /// `display::FLAG_*`.
    pub flags: u32,
    /// Bumped by every mode change: a framebuffer VMO obtained under an older value is no
    /// longer on screen.
    pub mode_serial: u32,
    /// Mode the host asks for (e.g. its window was resized); 0 if none or equal to the current.
    pub preferred_width: u32,
    pub preferred_height: u32,
    /// Cursor hotspot position as last set or tracked.
    pub cursor_x: i32,
    pub cursor_y: i32,
    /// With `display::FLAG_VIDEO_PLANE`: the formats (`display::video_format_bit`) and the
    /// picture memory (`display::VIDEO_MEM_*`) `DISPLAY_VIDEO` takes; 0 without a video plane.
    pub video_caps: u32,
    /// Sequence number of the last present submitted / completed.
    pub submitted_seq: u64,
    pub presented_seq: u64,
}

/// Input event codes (Linux evdev numbering, `linux/input-event-codes.h`) and limits.
pub mod input {
    pub const EV_SYN: u16 = 0x00;
    pub const EV_KEY: u16 = 0x01;
    pub const EV_REL: u16 = 0x02;
    pub const EV_ABS: u16 = 0x03;
    pub const EV_MSC: u16 = 0x04;
    pub const SYN_REPORT: u16 = 0;
    pub const SYN_DROPPED: u16 = 3;
    pub const REL_X: u16 = 0x00;
    pub const REL_Y: u16 = 0x01;
    pub const REL_HWHEEL: u16 = 0x06;
    pub const REL_WHEEL: u16 = 0x08;
    pub const ABS_X: u16 = 0x00;
    pub const ABS_Y: u16 = 0x01;
    pub const BTN_LEFT: u16 = 0x110;
    pub const BTN_RIGHT: u16 = 0x111;
    pub const BTN_MIDDLE: u16 = 0x112;
    /// `EV_KEY` values.
    pub const KEY_RELEASED: i32 = 0;
    pub const KEY_PRESSED: i32 = 1;
    pub const KEY_REPEAT: i32 = 2;
    pub const KEY_ESC: u16 = 1;
    pub const KEY_BACKSPACE: u16 = 14;
    pub const KEY_TAB: u16 = 15;
    pub const KEY_ENTER: u16 = 28;
    pub const KEY_LEFTCTRL: u16 = 29;
    pub const KEY_LEFTSHIFT: u16 = 42;
    pub const KEY_RIGHTSHIFT: u16 = 54;
    pub const KEY_LEFTALT: u16 = 56;
    pub const KEY_SPACE: u16 = 57;
    pub const KEY_CAPSLOCK: u16 = 58;
    pub const KEY_F1: u16 = 59;
    pub const KEY_F12: u16 = 88;
    pub const KEY_RIGHTCTRL: u16 = 97;
    pub const KEY_RIGHTALT: u16 = 100;
    pub const KEY_HOME: u16 = 102;
    pub const KEY_UP: u16 = 103;
    pub const KEY_PAGEUP: u16 = 104;
    pub const KEY_LEFT: u16 = 105;
    pub const KEY_RIGHT: u16 = 106;
    pub const KEY_END: u16 = 107;
    pub const KEY_DOWN: u16 = 108;
    pub const KEY_PAGEDOWN: u16 = 109;
    pub const KEY_DELETE: u16 = 111;
    pub const KEY_LEFTMETA: u16 = 125;
    /// `InputEvent::kind` / `InputDeviceInfo::kind`.
    pub const KIND_OTHER: u8 = 0;
    pub const KIND_KEYBOARD: u8 = 1;
    /// Absolute pointer (QEMU `virtio-tablet`); `ABS_X/Y` values are screen pixels.
    pub const KIND_TABLET: u8 = 2;
    /// Relative pointer.
    pub const KIND_MOUSE: u8 = 3;
    /// Events buffered per queue before new ones are dropped.
    pub const QUEUE_CAPACITY: usize = 1024;
    /// `INPUT_READ` `cap` limit.
    pub const READ_MAX: usize = 1024;
}

/// One input event (`INPUT_READ`), 24 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputEvent {
    /// Monotonic time (ns) of the interrupt that delivered it.
    pub time_ns: u64,
    /// `InputDeviceInfo::id` of the source.
    pub device: u8,
    /// `input::KIND_*` of the source.
    pub kind: u8,
    pub ev_type: u16,
    pub code: u16,
    pub _reserved: u16,
    /// Value; for `EV_ABS` `ABS_X`/`ABS_Y` already scaled to screen pixels.
    pub value: i32,
    /// Value as the device reported it.
    pub raw: i32,
}

/// An absolute axis range (`InputDeviceInfo`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AbsAxis {
    pub min: i32,
    pub max: i32,
    pub res: i32,
    /// 0: the device has no such axis.
    pub valid: u32,
}

/// `INPUT_DEVICES` record.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InputDeviceInfo {
    pub id: u32,
    /// `input::KIND_*`.
    pub kind: u32,
    /// Number of `EV_KEY` codes the device can send.
    pub keys: u32,
    pub name_len: u32,
    pub abs_x: AbsAxis,
    pub abs_y: AbsAxis,
    pub bustype: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub name: [u8; 48],
}

impl InputDeviceInfo {
    pub const fn empty() -> Self {
        Self {
            id: 0,
            kind: 0,
            keys: 0,
            name_len: 0,
            abs_x: AbsAxis {
                min: 0,
                max: 0,
                res: 0,
                valid: 0,
            },
            abs_y: AbsAxis {
                min: 0,
                max: 0,
                res: 0,
                valid: 0,
            },
            bustype: 0,
            vendor: 0,
            product: 0,
            version: 0,
            name: [0; 48],
        }
    }

    pub fn name(&self) -> &str {
        let n = (self.name_len as usize).min(self.name.len());
        core::str::from_utf8(&self.name[..n]).unwrap_or("?")
    }
}

/// `INPUT_INFO`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct InputQueueInfo {
    /// Events waiting to be read.
    pub queued: u32,
    pub capacity: u32,
    /// Events this queue lost to overflow so far.
    pub dropped: u64,
    /// Input devices in the system.
    pub devices: u32,
    pub _reserved: u32,
}

const _: () = assert!(
    core::mem::size_of::<DisplayInfo>() == 72
        && core::mem::size_of::<DisplayMode>() == 16
        && core::mem::size_of::<InputEvent>() == 24
        && core::mem::size_of::<InputDeviceInfo>() == 104
        && core::mem::size_of::<InputQueueInfo>() == 24
);

/// Network constants (`SOCKET_*`, `NET_*` syscalls).
///
/// # Model
/// One Ethernet interface (virtio-net) plus loopback (127.0.0.0/8 and the interface's own
/// address, which work even without a NIC). IPv4 only today: every address crosses the ABI
/// as a [`SockAddr`] with a `family` field and 16 address bytes, so IPv6 needs no new calls.
/// Configured by DHCP at boot unless the kernel command line says `ip=ADDR/PREFIX,GATEWAY[,DNS]`
/// (static) or `net=off`. The kernel does not resolve names: `vibe_rt::net` reads the DNS
/// servers from `NET_INFO` and resolves in userspace. `NET_CONFIGURE` needs `MANAGE` or
/// `rights::NET_ADMIN` on a resource; whoever shows the interface follows it with a net watch
/// (`sys::NET_WATCH`, signalled on link and configuration changes) rather than polling.
///
/// Sockets are ordinary handles: wait on them with `OBJECT_WAIT_MANY` together with anything
/// else (see [`super::signals`]); every blocking call takes an absolute `deadline`
/// (`DEADLINE_INFINITE` = forever, `0` = never block: `SHOULD_WAIT`). Closing the last
/// handle closes the socket: a TCP connection still delivers what was queued and ends with
/// FIN (or RST if received data was left unread) in the background; nothing outlives that,
/// and a process dying is the same as closing all its handles.
///
/// Limits: `SOCKETS_MAX` sockets system-wide; per TCP connection `TCP_BUFFER` bytes of send
/// and of receive buffer (window scaling negotiated); `DGRAM_BUFFER` bytes of queued
/// datagrams per UDP/ping socket.
pub mod net {
    pub const FAMILY_IPV4: u16 = 4;
    /// Reserved for IPv6 (`SockAddr::addr` holds 16 bytes for it).
    pub const FAMILY_IPV6: u16 = 6;
    pub const KIND_STREAM: u32 = 1;
    pub const KIND_DGRAM: u32 = 2;
    pub const KIND_PING: u32 = 3;
    pub const SHUT_READ: u32 = 1;
    pub const SHUT_WRITE: u32 = 2;
    pub const SHUT_BOTH: u32 = 3;
    pub const BACKLOG_MAX: u32 = 128;
    pub const SOCKETS_MAX: usize = 1024;
    pub const TCP_BUFFER: usize = 64 * 1024;
    pub const DGRAM_BUFFER: usize = 64 * 1024;
    /// `DatagramInfo::flags`: the datagram was larger than the buffer.
    pub const DGRAM_TRUNCATED: u8 = 1;
    /// `SocketInfo::state` for TCP (RFC 9293 names); datagram sockets report 0.
    pub const TCP_CLOSED: u32 = 0;
    pub const TCP_LISTEN: u32 = 1;
    pub const TCP_SYN_SENT: u32 = 2;
    pub const TCP_SYN_RECEIVED: u32 = 3;
    pub const TCP_ESTABLISHED: u32 = 4;
    pub const TCP_FIN_WAIT1: u32 = 5;
    pub const TCP_FIN_WAIT2: u32 = 6;
    pub const TCP_CLOSE_WAIT: u32 = 7;
    pub const TCP_CLOSING: u32 = 8;
    pub const TCP_LAST_ACK: u32 = 9;
    pub const TCP_TIME_WAIT: u32 = 10;
    /// `NetInfo::flags`.
    pub const FLAG_PRESENT: u32 = 1 << 0;
    pub const FLAG_LINK_UP: u32 = 1 << 1;
    /// Configured by DHCP (else static or unconfigured).
    pub const FLAG_DHCP: u32 = 1 << 2;
    /// An address is configured.
    pub const FLAG_CONFIGURED: u32 = 1 << 3;
    /// Networking disabled on the command line (`net=off`).
    pub const FLAG_DISABLED: u32 = 1 << 4;
    /// The interface in use is wireless (WiFi).
    pub const FLAG_WIRELESS: u32 = 1 << 5;
    /// The machine has both wired and wireless devices: `PREFER_*` chooses between them.
    pub const FLAG_CHOICE: u32 = 1 << 6;
    /// Each device kind on its own, whichever carries the network (for status icons): a wired
    /// device exists / has a link; a WiFi radio exists / is connected / is switched off.
    pub const FLAG_WIRED_PRESENT: u32 = 1 << 10;
    pub const FLAG_WIRED_LINK: u32 = 1 << 11;
    pub const FLAG_WIFI_PRESENT: u32 = 1 << 12;
    pub const FLAG_WIFI_LINK: u32 = 1 << 13;
    pub const FLAG_WIFI_OFF: u32 = 1 << 14;
    /// `NetInfo::flags & PREFER_MASK`, `>> PREFER_SHIFT`: which device carries the network
    /// (`CONFIG_PREFER`).
    pub const PREFER_SHIFT: u32 = 8;
    pub const PREFER_MASK: u32 = 3 << PREFER_SHIFT;
    /// Wired when its cable has a link, else WiFi.
    pub const PREFER_AUTO: u32 = 0;
    pub const PREFER_WIRED: u32 = 1;
    pub const PREFER_WIFI: u32 = 2;
    /// `NetInfo::dhcp_state`.
    pub const DHCP_OFF: u32 = 0;
    pub const DHCP_SELECTING: u32 = 1;
    pub const DHCP_REQUESTING: u32 = 2;
    pub const DHCP_BOUND: u32 = 3;
    pub const DHCP_RENEWING: u32 = 4;
    pub const DHCP_REBINDING: u32 = 5;
    pub const DNS_MAX: usize = 3;
    /// `NetConfig::op`.
    pub const CONFIG_DHCP: u32 = 1;
    pub const CONFIG_STATIC: u32 = 2;
    pub const CONFIG_LINK_DOWN: u32 = 3;
    pub const CONFIG_LINK_UP: u32 = 4;
    /// `NetConfig::prefix` = `PREFER_*`: which device carries the network.
    pub const CONFIG_PREFER: u32 = 5;
    /// `NetSocket::flags`: no handle refers to it any more (closing in the background).
    pub const SOCK_ORPHAN: u32 = 1 << 0;
    /// `NetSocket::flags`: established by a listener, not accepted yet.
    pub const SOCK_UNACCEPTED: u32 = 1 << 1;
}

/// A socket address (32 bytes). IPv4: `family = net::FAMILY_IPV4`, `addr[..4]` in network
/// byte order, the rest zero. For ping sockets `port` is the ICMP echo identifier.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SockAddr {
    pub family: u16,
    pub port: u16,
    /// IPv6 flow label (reserved, 0).
    pub flow: u32,
    pub addr: [u8; 16],
    /// IPv6 scope id (reserved, 0).
    pub scope: u32,
    pub _reserved: u32,
}

impl SockAddr {
    pub const fn v4(a: [u8; 4], port: u16) -> Self {
        Self {
            family: net::FAMILY_IPV4,
            port,
            flow: 0,
            addr: [a[0], a[1], a[2], a[3], 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            scope: 0,
            _reserved: 0,
        }
    }

    pub fn ipv4(&self) -> Option<[u8; 4]> {
        (self.family == net::FAMILY_IPV4)
            .then(|| [self.addr[0], self.addr[1], self.addr[2], self.addr[3]])
    }
}

/// `SOCKET_RECVFROM` result (40 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DatagramInfo {
    pub from: SockAddr,
    /// Full length of the datagram (more than returned if truncated).
    pub len: u32,
    /// IP TTL it arrived with.
    pub ttl: u8,
    /// `net::DGRAM_TRUNCATED`.
    pub flags: u8,
    pub _pad: [u8; 2],
}

/// `SOCKET_INFO` (120 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SocketInfo {
    /// `net::KIND_*`.
    pub kind: u32,
    /// `net::TCP_*` (0 for datagram sockets).
    pub state: u32,
    pub local: SockAddr,
    /// Family 0 if none.
    pub peer: SockAddr,
    /// Bytes (TCP) / bytes of datagrams queued to read; for a listener, connections ready.
    pub recv_queued: u32,
    /// TCP: bytes queued to send, unacknowledged ones included.
    pub send_queued: u32,
    /// Pending error (`err::*`, positive), 0 if none.
    pub error: u32,
    /// `DGRAM_TRUNCATED`-style flags (reserved, 0).
    pub flags: u32,
    /// TCP: segment size, congestion window (bytes), smoothed RTT and RTO (ns),
    /// retransmitted segments.
    pub mss: u32,
    pub cwnd: u32,
    pub srtt_ns: u64,
    pub rto_ns: u64,
    pub retransmits: u64,
}

/// `NET_INFO` (280 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NetInfo {
    /// `net::FLAG_*`.
    pub flags: u32,
    pub mtu: u32,
    /// MAC address in `mac[..6]`.
    pub mac: [u8; 8],
    pub addr: SockAddr,
    pub prefix: u32,
    /// `net::DHCP_*`.
    pub dhcp_state: u32,
    pub gateway: SockAddr,
    /// Unused entries have family 0.
    pub dns: [SockAddr; net::DNS_MAX],
    /// DHCP lease duration (s) and remaining time (ns); 0 without a lease.
    pub lease_secs: u32,
    pub sockets: u32,
    pub lease_remaining_ns: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    /// Received frames dropped (malformed, not for us, queues full, fragments).
    pub rx_dropped: u64,
    /// Outgoing packets dropped (queues full, neighbour unresolved).
    pub tx_dropped: u64,
    pub tcp_connections: u32,
    /// Counts link and configuration changes (see `sys::NET_WATCH`).
    pub generation: u32,
    /// Bytes of socket buffers allocated.
    pub buffer_bytes: u64,
    pub tcp_retransmits: u64,
    /// Monotonic time (ns) the interface got its current address, 0 if none.
    pub configured_ns: u64,
}

/// `NET_SOCKETS` record (112 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NetSocket {
    /// Stack socket id (stable while it lives).
    pub id: u32,
    /// `net::KIND_*`.
    pub kind: u32,
    /// `net::TCP_*` (0 for datagram sockets).
    pub state: u32,
    /// `net::SOCK_*`.
    pub flags: u32,
    pub local: SockAddr,
    /// Family 0 if none.
    pub peer: SockAddr,
    pub recv_queued: u32,
    pub send_queued: u32,
    /// Socket buffer bytes allocated to it.
    pub buffer_bytes: u32,
    /// Process that created it (0: the kernel, or unknown).
    pub pid: u32,
    /// Time since it was created and until its next timer (0: none), ns.
    pub age_ns: u64,
    pub timer_ns: u64,
}

/// `WIFI` operations, states and values.
pub mod bt {
    pub const OP_STATUS: u32 = 1;
    pub const OP_LIST: u32 = 2;
    pub const OP_SCAN: u32 = 3;
    pub const OP_PAIR: u32 = 4;
    pub const OP_FORGET: u32 = 5;

    /// No Bluetooth (not booted with `bt=on`, or the chip did not answer).
    pub const STATE_ABSENT: u32 = 0;
    pub const STATE_READY: u32 = 1;
    /// `BtStatus::flags`.
    pub const STATUS_SCANNING: u32 = 1 << 0;

    /// `BtStatus::pair_phase`: the last pairing asked for.
    pub const PAIR_IDLE: u8 = 0;
    pub const PAIR_CONNECTING: u8 = 1;
    pub const PAIR_PAIRING: u8 = 2;
    /// Type `BtStatus::passkey` on the device's keyboard, then Enter.
    pub const PAIR_PASSKEY: u8 = 3;
    /// Paired; reading what the device is.
    pub const PAIR_DISCOVERING: u8 = 4;
    pub const PAIR_DONE: u8 = 5;
    /// Failed: `BtStatus::reason`.
    pub const PAIR_FAILED: u8 = 6;

    /// `BtStatus::reason` when `PAIR_FAILED`.
    pub const REASON_NONE: u32 = 0;
    pub const REASON_TIMEOUT: u32 = 1;
    /// The device refused or the passkey was wrong.
    pub const REASON_REFUSED: u32 = 2;
    /// Connected and paired, but not a keyboard, mouse or other HID device.
    pub const REASON_NOT_HID: u32 = 3;
    pub const REASON_DISCONNECTED: u32 = 4;
    pub const REASON_ERROR: u32 = 5;

    /// `BtDevice::flags`.
    pub const DEVICE_PAIRED: u8 = 1 << 0;
    pub const DEVICE_CONNECTED: u8 = 1 << 1;
    /// Connected and delivering input.
    pub const DEVICE_INPUT: u8 = 1 << 2;

    /// `BtDevice::kind`.
    pub const KIND_UNKNOWN: u8 = 0;
    pub const KIND_KEYBOARD: u8 = 1;
    pub const KIND_MOUSE: u8 = 2;
    pub const KIND_INPUT: u8 = 3;
    pub const KIND_PHONE: u8 = 4;
    pub const KIND_COMPUTER: u8 = 5;
    pub const KIND_AUDIO: u8 = 6;
    pub const KIND_OTHER: u8 = 7;

    pub const NAME_MAX: usize = 32;
    /// Paired devices kept.
    pub const MAX_PAIRED: usize = 8;

    /// `BtAddr::addr_type` of a classic (BR/EDR) device: headphones, speakers, headsets (LE
    /// devices have 0, public, or 1, random). Pairing one pages it and uses Secure Simple
    /// Pairing (Just Works).
    pub const ADDR_CLASSIC: u8 = 0x10;
}

/// The Bluetooth audio output (`sys::BT_AUDIO_*`).
pub mod bt_audio {
    /// `BtAudioInfo::state`: no audio device connected.
    pub const STATE_NONE: u32 = 0;
    /// A device is connected; the stream is being set up.
    pub const STATE_CONNECTING: u32 = 1;
    /// Configured and open: frames may be written; `PLAY` starts it.
    pub const STATE_READY: u32 = 2;
    /// `PLAY` asked; the device has not answered yet.
    pub const STATE_STARTING: u32 = 3;
    pub const STATE_STREAMING: u32 = 4;

    /// `BT_AUDIO_CONTROL` operations.
    pub const PLAY: u32 = 1;
    pub const PAUSE: u32 = 2;
    pub const FLUSH: u32 = 3;

    /// The kernel's queue of frames (about 0.5 s at 328 kbit/s).
    pub const QUEUE_BYTES: u32 = 24 * 1024;
}

/// `sys::BT_AUDIO_INFO` answer (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BtAudioInfo {
    /// `bt_audio::STATE_*`.
    pub state: u32,
    /// Changes with every new configuration (frames of another one are refused).
    pub generation: u32,
    /// The device.
    pub device: BtAddr,
    /// SBC: sampling rate, channels (1 or 2), blocks, sub-bands, allocation (0 loudness, 1
    /// SNR), channel mode (0 mono, 1 dual, 2 stereo, 3 joint stereo), bitpool; a frame's bytes.
    pub rate: u32,
    pub channels: u8,
    pub blocks: u8,
    pub subbands: u8,
    pub allocation: u8,
    pub mode: u8,
    pub bitpool: u8,
    pub _pad: [u8; 2],
    pub frame_len: u32,
    /// Bytes queued and the queue's size.
    pub queued: u32,
    pub capacity: u32,
    /// Samples (per channel) the device has played by now: sent, less what is still ahead of
    /// the clock and the device's own delay. Counts from the stream's configuration.
    pub played: u64,
    /// The device's playback delay in microseconds (reported, else an estimate).
    pub delay_us: u32,
    /// Times the queue ran dry while streaming.
    pub underruns: u32,
    pub _reserved: [u32; 2],
}

/// A headset's microphone (`sys::BT_MIC_*`).
pub mod bt_mic {
    /// `BtMicInfo::state`: no headset with a microphone connected.
    pub const STATE_NONE: u32 = 0;
    /// One is connected, its microphone is off.
    pub const STATE_READY: u32 = 1;
    /// It is being turned on.
    pub const STATE_OPENING: u32 = 2;
    /// On: speech arrives.
    pub const STATE_OPEN: u32 = 3;
    /// It could not be turned on, or the headset keeps turning it off (open it again to retry).
    pub const STATE_FAILED: u32 = 4;

    /// `BtMicInfo::codec`: 16-bit samples, little-endian, 8 kHz mono.
    pub const CODEC_CVSD: u32 = 1;
    /// mSBC frames (7.5 ms of 16 kHz mono each) with HFP's synchronization headers, starting
    /// anywhere (`vibe_sbc::msbc` finds and decodes them).
    pub const CODEC_MSBC: u32 = 2;

    /// The kernel's queue (one second of 8 kHz samples, two of mSBC): the oldest bytes go when
    /// the program reads too slowly.
    pub const QUEUE_BYTES: usize = 16 * 1024;
    /// Queued bytes that make the handle `READABLE` (30 ms of mSBC).
    pub const READABLE_BYTES: usize = 240;
}

/// `sys::BT_MIC_INFO` answer (48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BtMicInfo {
    /// `bt_mic::STATE_*`.
    pub state: u32,
    /// Changes each time the microphone is turned on.
    pub generation: u32,
    /// The headset.
    pub device: BtAddr,
    /// `bt_mic::CODEC_*` and its sampling rate (0: never on yet).
    pub codec: u32,
    pub rate: u32,
    /// Bytes waiting, and bytes lost because the program was late.
    pub queued: u32,
    pub dropped: u32,
    /// Packets received, and those the controller marked damaged or missing.
    pub packets: u32,
    pub bad: u32,
    pub _reserved: [u32; 2],
}

impl BtMicInfo {
    pub const NONE: BtMicInfo = BtMicInfo {
        state: 0,
        generation: 0,
        device: BtAddr {
            addr: [0; 6],
            addr_type: 0,
            _pad: 0,
        },
        codec: 0,
        rate: 0,
        queued: 0,
        dropped: 0,
        packets: 0,
        bad: 0,
        _reserved: [0; 2],
    };
}

/// A device address and its type (0 public, 1 random), 8 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BtAddr {
    /// Least significant byte first, as on the air (shown reversed: `AA:BB:..`).
    pub addr: [u8; 6],
    pub addr_type: u8,
    pub _pad: u8,
}

/// One device of `bt::OP_LIST` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BtDevice {
    pub addr: BtAddr,
    /// `bt::DEVICE_*`.
    pub flags: u8,
    /// `bt::KIND_*`.
    pub kind: u8,
    /// Signal when last seen, dBm (0: unknown).
    pub rssi: i8,
    pub name_len: u8,
    pub _pad: [u8; 4],
    pub name: [u8; bt::NAME_MAX],
}

/// `bt::OP_STATUS` answer (40 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BtStatus {
    /// `bt::STATE_*`.
    pub state: u32,
    /// `bt::STATUS_*`.
    pub flags: u32,
    /// This controller's address.
    pub addr: BtAddr,
    /// The device of the last pairing asked for.
    pub pair_addr: BtAddr,
    /// `bt::PAIR_*`.
    pub pair_phase: u8,
    pub _pad: [u8; 3],
    /// `bt::REASON_*` when `PAIR_FAILED`.
    pub reason: u32,
    /// `PAIR_PASSKEY`: the six digits to type on the device.
    pub passkey: u32,
    /// Devices connected now.
    pub connected: u32,
}

const _: () = assert!(
    core::mem::size_of::<BtAddr>() == 8
        && core::mem::size_of::<BtDevice>() == 48
        && core::mem::size_of::<BtStatus>() == 40
        && core::mem::size_of::<BtAudioInfo>() == 64
        && core::mem::size_of::<BtMicInfo>() == 48
);

/// The board's LEDs (`sys::LED`).
pub mod led {
    /// The green activity LED.
    pub const ACT: u32 = 0;
    /// The red power LED.
    pub const PWR: u32 = 1;
    pub const MODE_OFF: u8 = 0;
    pub const MODE_ON: u8 = 1;
    /// Lit while blocks move (SD card, USB storage), plus 50 ms.
    pub const MODE_DISK: u8 = 2;
    pub const MODE_HEARTBEAT: u8 = 3;
    /// As the firmware left it (PWR's default).
    pub const MODE_KEEP: u8 = 4;
    /// `mode` argument: change nothing, return the mode.
    pub const QUERY: u32 = 0xff;
}

pub mod wifi {
    pub const OP_SCAN: u32 = 1;
    pub const OP_JOIN: u32 = 2;
    pub const OP_LEAVE: u32 = 3;
    pub const OP_STATUS: u32 = 4;
    pub const OP_FORGET: u32 = 5;
    /// Radio on (`len` 1) or off (`len` 0; `buf` unused). Off disconnects, powers the radio
    /// down and is remembered across restarts (no joining at start); on powers it up and
    /// joins the saved network in the background. Returns at once. Needs `NET_ADMIN`.
    /// While off, `OP_SCAN` and `OP_JOIN` fail with `BAD_STATE`.
    pub const OP_POWER: u32 = 6;
    /// `OP_JOIN` result: the network was saved.
    pub const JOINED_SAVED: u64 = 1;
    /// `WifiStatus::flags`: a network is saved (`WifiStatus::saved_ssid`).
    pub const STATUS_SAVED: u8 = 1 << 0;

    /// No WiFi hardware (or its firmware did not start).
    pub const STATE_ABSENT: u32 = 0;
    pub const STATE_IDLE: u32 = 1;
    pub const STATE_JOINING: u32 = 2;
    pub const STATE_CONNECTED: u32 = 3;
    /// The last join failed or the connection was lost (`WifiStatus::reason`).
    pub const STATE_FAILED: u32 = 4;
    /// The radio is off (`OP_POWER`).
    pub const STATE_OFF: u32 = 5;

    pub const REASON_NONE: u32 = 0;
    pub const REASON_NOT_FOUND: u32 = 1;
    /// The handshake failed: usually a wrong passphrase.
    pub const REASON_AUTH: u32 = 2;
    pub const REASON_TIMEOUT: u32 = 3;
    /// The access point dropped us or went out of range.
    pub const REASON_LOST: u32 = 4;

    pub const SECURITY_OPEN: u8 = 0;
    pub const SECURITY_WEP: u8 = 1;
    /// WPA/WPA2 personal (a passphrase).
    pub const SECURITY_WPA2: u8 = 2;
    /// WPA3 (SAE) only: not supported.
    pub const SECURITY_WPA3: u8 = 3;
    /// Enterprise (802.1X): not supported.
    pub const SECURITY_ENTERPRISE: u8 = 4;

    pub const SSID_MAX: usize = 32;
    /// A passphrase is 8..=63 characters; 64 hex digits are a raw key.
    pub const PSK_MAX: usize = 64;
}

/// One network found by `OP_SCAN` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WifiNetwork {
    pub ssid: [u8; wifi::SSID_MAX],
    pub ssid_len: u8,
    pub channel: u8,
    /// `wifi::SECURITY_*`.
    pub security: u8,
    pub _pad: u8,
    /// Signal, dBm.
    pub rssi: i32,
    pub bssid: [u8; 6],
    pub _pad2: [u8; 2],
}

/// `OP_JOIN` request (104 bytes). `psk_len` 0: an open network.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WifiJoin {
    pub ssid_len: u32,
    pub psk_len: u32,
    pub ssid: [u8; wifi::SSID_MAX],
    pub psk: [u8; wifi::PSK_MAX],
}

/// `OP_STATUS` answer (96 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WifiStatus {
    /// `wifi::STATE_*`.
    pub state: u32,
    /// `wifi::REASON_*` (`STATE_FAILED`).
    pub reason: u32,
    /// Signal of the joined network, dBm (0: unknown).
    pub rssi: i32,
    pub channel: u32,
    pub ssid_len: u32,
    pub ssid: [u8; wifi::SSID_MAX],
    pub mac: [u8; 6],
    /// `wifi::STATUS_*`.
    pub flags: u8,
    pub saved_ssid_len: u8,
    pub _pad: [u8; 4],
    /// The saved network's name (`STATUS_SAVED`).
    pub saved_ssid: [u8; wifi::SSID_MAX],
}

const _: () = assert!(
    core::mem::size_of::<WifiNetwork>() == 48
        && core::mem::size_of::<WifiJoin>() == 104
        && core::mem::size_of::<WifiStatus>() == 96
);

/// `NET_CONFIGURE` request (168 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NetConfig {
    /// `net::CONFIG_*`.
    pub op: u32,
    /// `CONFIG_STATIC`: prefix length of `addr`.
    pub prefix: u32,
    pub addr: SockAddr,
    /// Family 0: no gateway.
    pub gateway: SockAddr,
    /// Family 0: unused.
    pub dns: [SockAddr; net::DNS_MAX],
}

const _: () = assert!(
    core::mem::size_of::<SockAddr>() == 32
        && core::mem::size_of::<DatagramInfo>() == 40
        && core::mem::size_of::<SocketInfo>() == 120
        && core::mem::size_of::<NetInfo>() == 280
        && core::mem::size_of::<NetConfig>() == 168
        && core::mem::size_of::<NetSocket>() == 112
);

/// `OBJECT_INFO` / `SYS_INFO` topics.
pub mod info {
    /// Any handle -> `HandleInfo`.
    pub const HANDLE: u32 = 1;
    /// Process handle -> `ProcInfo`.
    pub const PROCESS: u32 = 2;
    /// Thread handle -> `ThreadInfo`.
    pub const THREAD: u32 = 3;
    /// VMO handle -> `VmoInfo`.
    pub const VMO: u32 = 4;
    /// File handle -> `FileInfo`.
    pub const FILE: u32 = 5;
    /// `SYS_INFO`: `SysInfo`.
    pub const SYSTEM: u32 = 16;
    /// `SYS_INFO`: array of `ProcInfo`.
    pub const PROCESSES: u32 = 17;
    /// `SYS_INFO`: array of `ThreadInfo`.
    pub const THREADS: u32 = 18;
    /// `SYS_INFO`: the kernel command line (UTF-8 bytes, no terminator). Copies up to `len`
    /// bytes and returns the full length.
    pub const CMDLINE: u32 = 19;
    /// `SYS_INFO`: `MemInfo` (physical memory and the kernel heap in detail).
    pub const MEMORY: u32 = 20;
    /// `SYS_INFO`: the kernel log (its last 64 KiB, oldest first, UTF-8 lines): `dmesg`.
    /// Copies up to `len` bytes (the newest when it does not all fit) and returns the full
    /// length.
    pub const KLOG: u32 = 21;
    /// `SYS_INFO`: what the machine is (board, CPU, memory, SoC sensors, firmware, display,
    /// storage, network, USB, input), UTF-8 text, one `section.key=value` per line. Copies up
    /// to `len` bytes and returns the full length.
    pub const HARDWARE: u32 = 22;
    /// `SYS_INFO`: `PowerInfo` (the Raspberry Pi's supply and clock state; zeros elsewhere).
    pub const POWER: u32 = 23;
}

/// Exit codes the kernel assigns.
pub const EXIT_KILLED: i64 = -9;
/// The process faulted (bad access, undefined instruction, ...).
pub const EXIT_FAULT: i64 = -11;
/// `vibe-rt`'s exit code after a panic.
pub const EXIT_PANIC: i64 = 101;

/// `THREAD_CREATE` / `SpawnArgs::cpu`: let the kernel pick.
pub const CPU_ANY: u32 = u32::MAX;

/// Kernel limits visible to userspace.
pub mod limits {
    pub const DEBUG_WRITE_MAX: usize = 4096;
    pub const WAIT_MANY_MAX: usize = 64;
    pub const MSG_BYTES_MAX: usize = 64 * 1024;
    pub const MSG_HANDLES_MAX: usize = 16;
    /// Messages queued per channel endpoint.
    pub const CHANNEL_QUEUE_MAX: usize = 64;
    /// Unread message bytes a process may have queued in all channels together.
    pub const CHANNEL_BYTES_PER_PROCESS: usize = 4 << 20;
    pub const HANDLES_PER_PROCESS: usize = 1024;
    pub const THREADS_PER_PROCESS: usize = 64;
    pub const PROCESSES_MAX: usize = 256;
    pub const MAPPINGS_PER_PROCESS: usize = 4096;
    pub const VMO_MAX: usize = 1 << 30;
    /// Longest path (bytes) accepted by path-taking calls.
    pub const PATH_MAX: usize = 4096;
    /// Longest file name (one path component, bytes of UTF-8).
    pub const NAME_MAX: usize = 255;
    pub const SERVICE_NAME_MAX: usize = 32;
    /// Largest record of the secret store (`SECRET_WRITE`).
    pub const SECRET_MAX: usize = 4096;
    /// Longest record name of the secret store.
    pub const SECRET_NAME_MAX: usize = 32;
    pub const ARGS_MAX: usize = 4096;
    /// Handles passed to `PROCESS_SPAWN`.
    pub const SPAWN_HANDLES_MAX: usize = 16;
    pub const PROCESS_NAME_MAX: usize = 32;
    /// Main thread stack (committed lazily).
    pub const MAIN_STACK_SIZE: usize = 1 << 20;
    /// Lowest address userspace can map (the first 2 MiB stay unmapped).
    pub const USER_MIN: usize = 0x20_0000;
    /// One past the highest user address.
    pub const USER_END: usize = 0x0000_8000_0000_0000;
}

/// One entry of `OBJECT_WAIT_MANY`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WaitItem {
    pub handle: u32,
    /// Signals to wait for (any of).
    pub signals: u32,
    /// Out: signals asserted when the wait ended.
    pub observed: u32,
    pub _reserved: u32,
}

/// `CHANNEL_READ` result sizes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadResult {
    pub bytes: u32,
    pub handles: u32,
}

/// `PROCESS_SPAWN` arguments.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SpawnArgs {
    /// Absolute path of the ELF file.
    pub path: u64,
    pub path_len: u64,
    /// Argument blob: arguments separated by NUL bytes (argv[0] is the program name by
    /// convention). `<= limits::ARGS_MAX`.
    pub args: u64,
    pub args_len: u64,
    /// Handles moved into the child (they appear in its `StartupInfo` in this order).
    pub handles: u64,
    pub handle_count: u64,
    /// Process name (empty: last path component).
    pub name: u64,
    pub name_len: u64,
    /// CPU to pin the main thread to, or `CPU_ANY`.
    pub cpu: u32,
    /// Must be 0 (reserved).
    pub flags: u32,
}

/// The block a new process's main thread receives a pointer to in `x0`. Lives at the top of
/// its stack, together with the data it points to.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StartupInfo {
    pub magic: u32,
    pub version: u32,
    pub pid: u64,
    /// NUL-separated argument blob.
    pub args: u64,
    pub args_len: u64,
    pub argc: u32,
    pub handle_count: u32,
    /// `[u32; handle_count]`: the handles passed by the parent, in order.
    pub handles: u64,
    /// Main thread stack range.
    pub stack_base: u64,
    pub stack_size: u64,
}

pub const STARTUP_MAGIC: u32 = 0x5649_4245; // "VIBE"
pub const STARTUP_VERSION: u32 = 1;

/// `info::HANDLE`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HandleInfo {
    /// Kernel object id (unique for the system's lifetime; equals pid/tid for processes and
    /// threads).
    pub koid: u64,
    pub obj_type: u32,
    pub rights: u32,
}

/// Process / thread states.
pub mod state {
    pub const RUNNING: u32 = 1;
    pub const BLOCKED: u32 = 2;
    pub const READY: u32 = 3;
    pub const EXITED: u32 = 4;
}

/// `info::PROCESS` / `info::PROCESSES`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ProcInfo {
    pub pid: u64,
    pub parent: u64,
    pub name: [u8; 32],
    pub state: u32,
    pub threads: u32,
    /// Valid once `state == EXITED`.
    pub exit_code: i64,
    /// CPU time of all threads, live and exited.
    pub cpu_ns: u64,
    /// Resident user memory (mapped pages), shared pages included in full.
    pub mem_bytes: u64,
    pub handles: u32,
    pub _reserved: u32,
    /// Monotonic time (ns since boot) the process was created.
    pub start_ns: u64,
    /// Part of `mem_bytes` mapped by this process only (anonymous memory).
    pub private_bytes: u64,
    /// Part of `mem_bytes` also mapped elsewhere (shared buffers) or not allocated for
    /// processes (files of the system image, the framebuffer).
    pub shared_bytes: u64,
    /// What the process accounts for: `private_bytes` plus its share of the shared anonymous
    /// pages (split evenly between their mappings). Summing it over processes does not count
    /// a page twice.
    pub pss_bytes: u64,
}

/// `info::THREAD` / `info::THREADS`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ThreadInfo {
    pub tid: u64,
    pub pid: u64,
    pub name: [u8; 32],
    pub state: u32,
    pub cpu: u32,
    pub cpu_ns: u64,
    pub exit_code: i64,
}

/// `info::SYSTEM`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SysInfo {
    pub total_ram: u64,
    /// Bytes applications can still get (free in the frame allocator). Free pages the kernel
    /// keeps in its arenas are not counted: see `MemInfo::arena_free`.
    pub free_ram: u64,
    pub uptime_ns: u64,
    pub cpu_count: u32,
    pub process_count: u32,
    pub thread_count: u32,
    pub _reserved: u32,
    /// Bytes held by the kernel heap (slab pages, page-sized objects, large allocations).
    /// `MemInfo::heap_in_use` is what is handed out of it.
    pub kernel_heap: u64,
    pub context_switches: u64,
    /// Per-CPU time spent idle.
    pub idle_ns: [u64; 8],
    /// Unread message bytes (plus per-message and per-handle charges) queued in all channels:
    /// the system-wide channel budget in use.
    pub channel_bytes: u64,
    /// Channel endpoints alive (including those parked in messages).
    pub channel_endpoints: u64,
    /// Per-CPU runnable threads, the running one included (scheduler run-queue length).
    pub run_queue: [u32; 8],
    /// Threads moved from one CPU to another by the scheduler, since boot (all CPUs).
    pub migrations: u64,
    /// Interrupts taken, and reschedule IPIs among them, since boot (all CPUs).
    pub irqs: u64,
    pub ipis: u64,
}

/// `info::POWER`: the Raspberry Pi firmware's view of the supply and the clock.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerInfo {
    /// The firmware's throttled flags (`power::*`): what is happening now (low bits) and what
    /// happened since boot (the same bits 16 higher).
    pub throttled: u32,
    /// The ARM clock now, in MHz (0: unknown).
    pub arm_mhz: u32,
    /// The ARM clock's range, in MHz, and the governor's clock changes since boot.
    pub arm_min_mhz: u32,
    pub arm_max_mhz: u32,
    pub clock_changes: u64,
    /// The SoC temperature in milli-degrees Celsius (0: unknown).
    pub temp_mc: i32,
    pub _pad: u32,
}

/// `PowerInfo::throttled` bits (now; `<< 16`: since boot).
pub mod power {
    pub const UNDER_VOLTAGE: u32 = 1 << 0;
    pub const FREQ_CAPPED: u32 = 1 << 1;
    pub const THROTTLED: u32 = 1 << 2;
    pub const TEMP_LIMIT: u32 = 1 << 3;
    /// The same events since boot.
    pub const SINCE_BOOT: u32 = 16;
}

/// `info::MEMORY`: physical memory and the kernel's own use of it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MemInfo {
    /// Bytes managed by the frame allocator (as `SysInfo::total_ram`).
    pub total_ram: u64,
    /// Free bytes in the frame allocator (as `SysInfo::free_ram`: what applications can get),
    /// and free bytes inside kernel arenas (usable by kernel allocations only). Free memory in
    /// all is their sum.
    pub free_ram: u64,
    pub arena_free: u64,
    /// Free blocks in the frame allocator per order (a block of order k is 4 KiB << k).
    pub free_blocks: [u32; 16],
    /// Kernel arenas (2 MiB each, where kernel pages are packed) and kernel pages outside
    /// arenas (taken when no 2 MiB block was free).
    pub arenas: u32,
    pub fallback_pages: u32,
    /// Kernel pages by use.
    pub slab_pages: u32,
    pub heap_pages: u32,
    pub page_table_pages: u32,
    pub stack_pages: u32,
    pub vmo_node_pages: u32,
    pub _reserved: u32,
    /// Kernel heap: bytes held (`SysInfo::kernel_heap`) and bytes handed out (small objects at
    /// their size class). The difference is cached and free space in slabs.
    pub heap_footprint: u64,
    pub heap_in_use: u64,
    /// Since boot: slabs created and released, arenas taken and returned, kernel pages taken
    /// outside arenas.
    pub slabs_made: u64,
    pub slabs_freed: u64,
    pub arenas_taken: u64,
    pub arenas_returned: u64,
    pub fallback_taken: u64,
}

/// `info::VMO`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VmoInfo {
    pub size: u64,
    pub committed: u64,
    /// 1 = anonymous, 2 = physical (zero-copy).
    pub kind: u32,
    pub _reserved: u32,
}

/// `info::FILE`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FileInfo {
    pub size: u64,
    pub kind: u32,
    pub _reserved: u32,
}

/// `FILE_READDIR` record (280 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DirEntry {
    /// File size in bytes; number of entries for a directory.
    pub size: u64,
    /// Last modification time (ns since the Unix epoch; 0 = unknown).
    pub mtime: u64,
    /// `fs::KIND_*`.
    pub kind: u32,
    pub name_len: u32,
    /// UTF-8 name, `name_len <= limits::NAME_MAX` bytes, NUL padded.
    pub name: [u8; limits::NAME_MAX + 1],
}

impl DirEntry {
    pub const fn empty() -> Self {
        Self {
            size: 0,
            mtime: 0,
            kind: 0,
            name_len: 0,
            name: [0; limits::NAME_MAX + 1],
        }
    }
    pub fn name(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(limits::NAME_MAX)]
    }
}

/// `FS_STAT` / `FILE_STAT` (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    /// Inode number, unique within its filesystem (system image: entry index).
    pub ino: u64,
    /// Bytes; number of entries for a directory.
    pub size: u64,
    /// Bytes of disk space allocated (sparse and small inline files use less than `size`).
    pub alloc_bytes: u64,
    /// Creation / last modification time, ns since the Unix epoch (0 = unknown, e.g. the
    /// system image).
    pub crtime: u64,
    pub mtime: u64,
    /// `fs::KIND_*`.
    pub kind: u32,
    /// Permission bits (informational: `0o644` files, `0o755` directories).
    pub mode: u32,
    /// Names pointing to it (0 once unlinked while open).
    pub nlink: u32,
    /// `fs::FLAG_*`.
    pub flags: u32,
    /// Id of the mounted filesystem (equal ids = same filesystem; `FS_RENAME` works).
    pub fs_id: u64,
}

/// `FS_STATFS` (72 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatFs {
    pub block_size: u32,
    /// `fs::FLAG_*`.
    pub flags: u32,
    pub total_blocks: u64,
    pub free_blocks: u64,
    /// Blocks available for new data (free minus a small reserve kept for deletions).
    pub avail_blocks: u64,
    pub fs_id: u64,
    /// Filesystem type and device, UTF-8, NUL padded (e.g. `vibefs vda`).
    pub name: [u8; 32],
}

const _: () = assert!(
    core::mem::size_of::<DirEntry>() == 280
        && core::mem::size_of::<Stat>() == 64
        && core::mem::size_of::<StatFs>() == 72
);

/// The system image ("vibe image"): a read-only archive loaded with QEMU `-initrd`, packed by
/// `xtask` and mounted at `/` by the kernel.
///
/// ```text
/// offset 0      Header (one page reserved)
/// header.entries_off   [Entry; entry_count]
/// header.names_off     path bytes (UTF-8, no leading '/', '/'-separated, e.g. "bin/init")
/// entry.data_off       file data, every file starting on a 4 KiB boundary (zero padded)
/// ```
/// Directories are implicit (every path prefix). All integers little-endian. Page-aligned file
/// data lets the kernel hand a file out as a VMO of the image's own physical pages (zero-copy).
pub mod image {
    pub const MAGIC: [u8; 8] = *b"VIBEIMG1";
    pub const VERSION: u32 = 1;
    pub const ALIGN: u64 = 4096;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Header {
        pub magic: [u8; 8],
        pub version: u32,
        pub entry_count: u32,
        pub total_size: u64,
        pub entries_off: u64,
        pub names_off: u64,
        pub names_len: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Entry {
        pub name_off: u32,
        pub name_len: u32,
        pub data_off: u64,
        pub size: u64,
        pub _reserved: u64,
    }

    pub const HEADER_SIZE: usize = core::mem::size_of::<Header>();
    pub const ENTRY_SIZE: usize = core::mem::size_of::<Entry>();
    const _: () = assert!(HEADER_SIZE == 48 && ENTRY_SIZE == 32);
}
