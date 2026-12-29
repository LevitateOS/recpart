//! The LUKS2 passphrase and keys of an encrypted install.
//!
//! The passphrase never appears on a command line or in JSON: it comes from
//! the terminal (asked twice, without echo) or from `--passphrase-file` (its
//! first line). recpart copies it into its own `/run/recpart/passphrase-<disk>`
//! (0600) and never deletes the caller's file. The recovery key and the disk
//! key are made fresh for every install; only the disk key survives apply
//! (for `recab init --disk-key`). The files are named for the target disk, so
//! installs to two disks keep their own. While apply runs, SIGINT, SIGTERM and
//! SIGHUP stop it before its next step: it unmounts and closes what it made
//! and deletes the key files.

use crate::error::{ErrorCode, RecpartError, Result};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};

/// Volatile zeroization of secret byte buffers so the compiler cannot elide
/// clearing passphrases, recovery keys, or LUKS disk keys from memory.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid mutable reference to a single byte.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// Cap on `--passphrase-file` reads (64 KiB) before checking `MAX_PASSPHRASE_LEN`.
const MAX_PASSPHRASE_FILE_BYTES: u64 = 64 * 1024;
/// Cap on `/dev/tty` passphrase reads.
const MAX_TTY_LINE_LEN: usize = 4096;

/// recpart's own run directory, on the live system's tmpfs.
pub const RUN_DIR: &str = "/run/recpart";
/// A passphrase is at least this many bytes; shorter needs
/// `--short-passphrase`.
pub const MIN_PASSPHRASE_LEN: usize = 8;

/// The recovery key's alphabet: no digits and none of the letters that move
/// between QWERTY, QWERTZ and AZERTY, so it types the same on any keymap.
pub const MODHEX: &[u8] = b"cbdefghijklnrtuv";
/// The recovery key's length in letters (shown in 8 groups of 8).
pub const RECOVERY_LEN: usize = 64;
/// The disk key's length in bytes.
pub const DISK_KEY_LEN: usize = 64;

/// The longest passphrase cryptsetup reads at a prompt, in bytes.
pub const MAX_PASSPHRASE_LEN: usize = 512;

/// Why `passphrase` could never be typed at the boot prompt, if so: it holds
/// a control character (the carriage return of a file written on Windows, a
/// tab), or it is longer than cryptsetup reads there.
pub fn untypeable(passphrase: &[u8]) -> Option<String> {
    if let Some(at) = passphrase.iter().position(u8::is_ascii_control) {
        let name = match passphrase[at] {
            b'\r' => "a carriage return (a file with Windows line ends)".to_string(),
            b'\t' => "a tab".to_string(),
            byte => format!("the control character 0x{byte:02x}"),
        };
        return Some(format!("byte {} of the passphrase is {name}", at + 1));
    }
    (passphrase.len() > MAX_PASSPHRASE_LEN).then(|| {
        format!(
            "the passphrase is {} bytes; the boot prompt reads at most {MAX_PASSPHRASE_LEN}",
            passphrase.len()
        )
    })
}

fn refuse(what: String, observed: String, fix: &str) -> RecpartError {
    RecpartError::new(ErrorCode::InvalidPassphrase, "passphrase", what, observed, fix)
}

/// What apply accepts: empty is always refused (cryptsetup cannot unlock with
/// it at the boot prompt), and so is one nobody can type there
/// ([`untypeable`]); short needs `--short-passphrase`.
pub fn validate(passphrase: &[u8], short_ok: bool) -> Result<()> {
    if passphrase.is_empty() {
        return Err(refuse(
            "the passphrase is not empty".to_string(),
            "the passphrase is empty".to_string(),
            "Type a passphrase, or leave out --encrypt for a plain install.",
        ));
    }
    if let Some(why) = untypeable(passphrase) {
        return Err(refuse(
            "the passphrase can be typed at the boot prompt".to_string(),
            why,
            "Use a passphrase of letters, digits, spaces and signs; in a --passphrase-file write it on one line that ends with a plain newline.",
        ));
    }
    if passphrase.len() < MIN_PASSPHRASE_LEN && !short_ok {
        return Err(refuse(
            format!("the passphrase is at least {MIN_PASSPHRASE_LEN} characters"),
            format!("the passphrase is {} characters", passphrase.len()),
            "Use at least 8 characters; a sentence of four or five words is easier to type at boot. To use a shorter one anyway, add --short-passphrase.",
        ));
    }
    Ok(())
}

/// Read the passphrase from `path`: exactly one trailing newline is stripped
/// (an interactive prompt never delivers one), anything else inside is
/// refused with the way forward.
pub fn read_from_file(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path).map_err(|err| {
        RecpartError::new(
            ErrorCode::InvalidPassphrase,
            "passphrase",
            format!("'{}' is readable", path.display()),
            err.to_string(),
            "Pass a readable file with --passphrase-file, or leave it out to be asked on the terminal.",
        )
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_PASSPHRASE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            zeroize_bytes(&mut bytes);
            RecpartError::new(
                ErrorCode::InvalidPassphrase,
                "passphrase",
                format!("'{}' is readable", path.display()),
                err.to_string(),
                "Pass a readable file with --passphrase-file, or leave it out to be asked on the terminal.",
            )
        })?;
    if bytes.len() as u64 > MAX_PASSPHRASE_FILE_BYTES {
        zeroize_bytes(&mut bytes);
        return Err(refuse(
            format!("the passphrase file is at most {MAX_PASSPHRASE_FILE_BYTES} bytes"),
            format!("'{}' exceeds 64 KiB", path.display()),
            "Pass a small file containing only the passphrase on one line.",
        ));
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.iter().any(|b| *b == b'\n' || *b == 0) {
        zeroize_bytes(&mut bytes);
        return Err(refuse(
            "the passphrase file holds the passphrase on one line".to_string(),
            format!(
                "'{}' holds a line break or a NUL byte inside the passphrase",
                path.display()
            ),
            "Write the passphrase on one line: it could never be typed at the boot prompt otherwise.",
        ));
    }
    Ok(bytes)
}

/// Warn when `path` is readable by group or others, or is not on tmpfs or
/// ramfs: the passphrase may stay there. A warning, not a gate.
pub fn file_warnings(path: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    let mode = fs::metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
    if mode & 0o077 != 0 {
        warnings.push(format!(
            "warning: '{}' is readable by other users (mode {:o}); the passphrase may stay there. Delete it after the install.",
            path.display(),
            mode
        ));
    }
    if !on_memory_fs(path) {
        warnings.push(format!(
            "warning: '{}' is on a disk, not on tmpfs or ramfs; the passphrase may stay there. Delete it after the install.",
            path.display()
        ));
    }
    warnings
}

/// Whether `path` is on a tmpfs or ramfs filesystem.
fn on_memory_fs(path: &Path) -> bool {
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    const RAMFS_MAGIC: u64 = 0x8584_58f6;
    use std::ffi::CString;
    let cpath = match CString::new(path.as_os_str().as_encoded_bytes()) {
        Ok(cpath) => cpath,
        Err(_) => return false,
    };
    // SAFETY: statfs only writes into `buf` (already 64-bit on x86_64 glibc and musl).
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut buf) } != 0 {
        return false;
    }
    buf.f_type as u64 == TMPFS_MAGIC || buf.f_type as u64 == RAMFS_MAGIC
}

/// Ask for the passphrase twice on the terminal, without echo. Refuses when
/// there is no terminal (scripts pass `--passphrase-file`).
pub fn prompt() -> Result<Vec<u8>> {
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return Err(refuse(
            "the passphrase comes from the terminal or --passphrase-file".to_string(),
            "no terminal and no --passphrase-file".to_string(),
            "Run apply on a terminal and type the passphrase twice, or pass --passphrase-file.",
        ));
    }
    let mut first = read_secret("Passphrase for the encrypted disk: ")?;
    if first.is_empty() {
        zeroize_bytes(&mut first);
        return Err(refuse(
            "the passphrase is not empty".to_string(),
            "nothing was typed".to_string(),
            "Type a passphrase, or leave out --encrypt for a plain install.",
        ));
    }
    let mut second = match read_secret("Type it again: ") {
        Ok(s) => s,
        Err(err) => {
            zeroize_bytes(&mut first);
            return Err(err);
        }
    };
    let matches = first == second;
    zeroize_bytes(&mut second);
    if !matches {
        zeroize_bytes(&mut first);
        return Err(refuse(
            "the two passphrases match".to_string(),
            "they differ".to_string(),
            "Run apply again and type the same passphrase twice.",
        ));
    }
    Ok(first)
}

/// Read one line from the terminal with echo off.
fn read_secret(prompt: &str) -> Result<Vec<u8>> {
    use std::os::unix::io::AsRawFd;
    let mut secret = Vec::new();
    let mut tty = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .or_else(|_| {
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/console")
        })
        .map_err(|err| refuse(
            "the terminal accepts the passphrase".to_string(),
            format!("no terminal for the prompt ({err})"),
            "Run apply on a terminal, or pass --passphrase-file.",
        ))?;
    write!(tty, "{prompt}").ok();
    tty.flush().ok();
    // SAFETY: termios calls only touch `term` for the open descriptor.
    unsafe {
        let fd = tty.as_raw_fd();
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut term) != 0 {
            return Err(refuse(
                "the terminal accepts the passphrase".to_string(),
                std::io::Error::last_os_error().to_string(),
                "Run apply on a terminal, or pass --passphrase-file.",
            ));
        }
        let saved = term;
        term.c_lflag &= !(libc::ECHO | libc::ECHONL);
        libc::tcsetattr(fd, libc::TCSANOW, &term);
        // Reset signal flag before reading so a stale signal cannot fire.
        SIGNAL.store(0, Ordering::SeqCst);
        // A signal that ends recpart must not leave the terminal without
        // echo: it interrupts the read, and is raised again once echo is back.
        on_ending_signals(note_signal as extern "C" fn(libc::c_int) as libc::sighandler_t, 0);
        let result = read_line(&mut tty, &mut secret);
        libc::tcsetattr(fd, libc::TCSANOW, &saved);
        writeln!(tty).ok();
        on_ending_signals(libc::SIG_DFL, 0);
        if let Some(signal) = interrupted() {
            SIGNAL.store(0, Ordering::SeqCst);
            zeroize_bytes(&mut secret);
            libc::raise(signal);
        }
        if let Err(err) = result {
            zeroize_bytes(&mut secret);
            return Err(err);
        }
    }
    while secret.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
        secret.pop();
    }
    Ok(secret)
}

fn read_line(tty: &mut fs::File, line: &mut Vec<u8>) -> Result<()> {
    let mut byte = [0u8; 1];
    loop {
        match tty.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if line.len() >= MAX_TTY_LINE_LEN {
                    zeroize_bytes(&mut byte);
                    return Err(refuse(
                        "the terminal accepts the passphrase".to_string(),
                        format!("passphrase exceeded {MAX_TTY_LINE_LEN} bytes"),
                        "Run apply on a terminal, or pass --passphrase-file.",
                    ));
                }
                line.push(byte[0]);
            }
            Err(err) => {
                zeroize_bytes(&mut byte);
                return Err(refuse(
                    "the terminal accepts the passphrase".to_string(),
                    err.to_string(),
                    "Run apply on a terminal, or pass --passphrase-file.",
                ));
            }
        }
    }
    zeroize_bytes(&mut byte);
    Ok(())
}

/// `n` random bytes, from the kernel.
pub fn random_bytes(n: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![0u8; n];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|err| {
            RecpartError::new(
                ErrorCode::Internal,
                "passphrase",
                "a random key can be made".to_string(),
                err.to_string(),
                "Check /dev/urandom and run apply again.",
            )
        })?;
    Ok(bytes)
}

/// A fresh recovery key: 64 modhex letters.
pub fn new_recovery_key() -> Result<Vec<u8>> {
    let mut bytes = random_bytes(RECOVERY_LEN)?;
    let key = bytes.iter().map(|b| MODHEX[(b % 16) as usize]).collect();
    zeroize_bytes(&mut bytes);
    Ok(key)
}

/// The recovery key as shown: 8 groups of 8 letters.
pub fn show_recovery_key(key: &[u8]) -> String {
    key.chunks(8)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The signal that asked recpart to end, or 0.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn note_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Ordering::SeqCst);
}

/// The signal apply was asked to end with, if one arrived.
pub fn interrupted() -> Option<i32> {
    Some(SIGNAL.load(Ordering::SeqCst)).filter(|signal| *signal != 0)
}

/// Set what SIGINT, SIGTERM and SIGHUP do; one that is ignored stays ignored.
fn on_ending_signals(handler: libc::sighandler_t, flags: libc::c_int) {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: `handler` is SIG_DFL or `note_signal`, which only stores an
        // atomic; both structures are fully set before the kernel reads them.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut old);
            if old.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = handler;
            new.sa_flags = flags;
            libc::sigemptyset(&mut new.sa_mask);
            libc::sigaction(signal, &new, std::ptr::null_mut());
        }
    }
}

/// From here on SIGINT, SIGTERM and SIGHUP are only noted ([`interrupted`]),
/// so apply can undo what it made before it ends.
pub fn note_ending_signals() {
    on_ending_signals(
        note_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
        libc::SA_RESTART,
    );
}

/// Make `/run/recpart` (0700) and write the run's own key files for `disk` (0600):
/// the passphrase, the recovery key and, on A/B, the disk key. When one fails,
/// the files already written are deleted again.
pub fn write_run_files(
    disk: &Path,
    passphrase: &[u8],
    recovery: &[u8],
    disk_key: Option<&[u8]>,
) -> Result<()> {
    let written = write_files(disk, passphrase, recovery, disk_key);
    if written.is_err() {
        remove_secrets(disk);
        remove_disk_key(disk);
    }
    written
}

fn ensure_run_dir() -> Result<()> {
    let run_dir = Path::new(RUN_DIR);
    match fs::DirBuilder::new().mode(0o700).create(run_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(RecpartError::new(
                ErrorCode::Internal,
                "passphrase",
                format!("'{RUN_DIR}' can be made"),
                err.to_string(),
                "Run apply as root on the live system.",
            ));
        }
    }
    let meta = fs::symlink_metadata(run_dir).map_err(|err| {
        RecpartError::new(
            ErrorCode::Internal,
            "passphrase",
            format!("'{RUN_DIR}' is a root-owned directory"),
            err.to_string(),
            "Run apply as root on the live system.",
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != 0 {
        return Err(RecpartError::new(
            ErrorCode::Internal,
            "passphrase",
            format!("'{RUN_DIR}' is a root-owned non-symlink directory"),
            format!(
                "'{RUN_DIR}' has type {:?} and uid {}",
                meta.file_type(),
                meta.uid()
            ),
            "Remove any non-root or symlink entry at /run/recpart and retry.",
        ));
    }
    // Enforce 0700 on the already-verified directory via fd (no symlink follow).
    let dir_file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(run_dir)
        .map_err(|err| {
            RecpartError::new(
                ErrorCode::Internal,
                "passphrase",
                format!("'{RUN_DIR}' keeps its 0700 mode"),
                err.to_string(),
                "Run apply as root on the live system.",
            )
        })?;
    let fmeta = dir_file.metadata().map_err(|err| {
        RecpartError::new(
            ErrorCode::Internal,
            "passphrase",
            format!("'{RUN_DIR}' is a root-owned directory"),
            err.to_string(),
            "Run apply as root on the live system.",
        )
    })?;
    if !fmeta.is_dir() || fmeta.uid() != 0 {
        return Err(RecpartError::new(
            ErrorCode::Internal,
            "passphrase",
            format!("'{RUN_DIR}' is a root-owned non-symlink directory"),
            format!("'{RUN_DIR}' has uid {}", fmeta.uid()),
            "Remove any non-root or symlink entry at /run/recpart and retry.",
        ));
    }
    dir_file
        .set_permissions(fs::Permissions::from_mode(0o700))
        .map_err(|err| {
            RecpartError::new(
                ErrorCode::Internal,
                "passphrase",
                format!("'{RUN_DIR}' keeps its 0700 mode"),
                err.to_string(),
                "Run apply as root on the live system.",
            )
        })?;
    Ok(())
}

fn write_files(
    disk: &Path,
    passphrase: &[u8],
    recovery: &[u8],
    disk_key: Option<&[u8]>,
) -> Result<()> {
    ensure_run_dir()?;
    note_ending_signals();
    let write = |path: String, bytes: &[u8]| -> Result<()> {
        let path = Path::new(&path);
        // A new file, closed to others from the start; one an earlier run left
        // goes first.
        let _ = fs::remove_file(path);
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .mode(0o600)
            .open(path)
            .and_then(|mut file| file.write_all(bytes))
            .map_err(|err| {
                RecpartError::new(
                    ErrorCode::Internal,
                    "passphrase",
                    format!("'{}' is writable", path.display()),
                    err.to_string(),
                    "Run apply as root on the live system.",
                )
            })
    };
    write(passphrase_path(disk), passphrase)?;
    write(recovery_path(disk), recovery)?;
    if let Some(key) = disk_key {
        if !on_memory_fs(Path::new(RUN_DIR)) {
            return Err(RecpartError::new(
                ErrorCode::Internal,
                "passphrase",
                format!("'{RUN_DIR}' is on tmpfs or ramfs before writing the disk key"),
                format!("'{RUN_DIR}' is not on a memory filesystem"),
                "Mount tmpfs on /run before running encrypted apply.",
            ));
        }
        write(disk_key_path(disk), key)?;
    }
    Ok(())
}

/// Delete the run's passphrase and recovery key copies (success or failure).
/// The disk key stays, for `recab init --disk-key`; a reboot removes it.
pub fn remove_secrets(disk: &Path) {
    for path in [passphrase_path(disk), recovery_path(disk)] {
        let _ = fs::remove_file(path);
    }
    // Nothing is left to undo: the signals end recpart again.
    on_ending_signals(libc::SIG_DFL, 0);
}

/// Delete the disk key too, for a failure before apply hands it off.
pub fn remove_disk_key(disk: &Path) {
    let _ = fs::remove_file(disk_key_path(disk));
}

/// The target disk's kernel name (`sda`), which its key files carry.
fn disk_name(disk: &Path) -> String {
    disk.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The run's passphrase file, for cryptsetup's `--key-file`.
pub fn passphrase_path(disk: &Path) -> String {
    format!("{RUN_DIR}/passphrase-{}", disk_name(disk))
}

/// The run's recovery key file, for cryptsetup's `luksAddKey`.
pub fn recovery_path(disk: &Path) -> String {
    format!("{RUN_DIR}/recovery-{}", disk_name(disk))
}

/// The disk key file apply keeps (A/B only).
pub fn disk_key_path(disk: &Path) -> String {
    format!("{RUN_DIR}/disk-{}.key", disk_name(disk))
}

/// A fresh GPT partition GUID, lower-case (version 4).
pub fn new_guid() -> Result<String> {
    let mut b = random_bytes(16)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}
