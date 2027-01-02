use crate::error::{ErrorCode, RecpartError, Result};
use crate::handoff::build_handoff;
use crate::passphrase;
use crate::plan::{mapper_device, mapper_name, partition_device};
use crate::policy::NOT_MOUNTED;
use crate::preflight::{
    ensure_disk_not_in_use, ensure_disk_not_mounted, ensure_disk_writable, ensure_mount_root_safe,
    ensure_required_tools, ensure_root_for_apply, kernel_partition_names,
};
use crate::inspect::{resize_support, ResizeTool, MIB};
use crate::types::{
    ApplyEncryption, ApplyOptions, ApplyResult, ChangeKind, CommandRecord, EncryptedDevice,
    Filesystem, MountMapping, PartitionChange, PartitionPlan, PartitionTemplate, Role,
    APPLY_SCHEMA_VERSION, CONFIRM_TOKEN,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};


/// The stages of apply; a failure is reported with its stage's code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Partition,
    Resize,
    Format,
    Mount,
    Swap,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Partition => "partition",
            Phase::Resize => "resize",
            Phase::Format => "format",
            Phase::Mount => "mount",
            Phase::Swap => "swap",
        }
    }

    fn error_code(self) -> ErrorCode {
        match self {
            Phase::Partition => ErrorCode::PartitionApplyFailed,
            Phase::Resize => ErrorCode::ResizeFailed,
            Phase::Format => ErrorCode::FormatFailed,
            Phase::Mount => ErrorCode::MountFailed,
            Phase::Swap => ErrorCode::SwapFailed,
        }
    }
}

/// Exit statuses that mean success: 0; for e2fsck also 1 (errors corrected),
/// and for udevadm settle 1 (its wait ran out; VerifyPartitions then decides).
const OK: &[i32] = &[0];
const E2FSCK_OK: &[i32] = &[0, 1];
const SETTLE_OK: &[i32] = &[0, 1];

#[derive(Debug, Clone)]
enum ExecutionAction {
    Run {
        phase: Phase,
        program: String,
        args: Vec<String>,
        stdin: Option<String>,
        ok: &'static [i32],
    },
    /// Wait for the kernel to expose exactly the planned partitions of the
    /// target disk. Runs once, after the new table is written and udev settled.
    VerifyPartitions,
    /// Create the mount point and mount the device there, with `options`
    /// (`-o`) when there are any.
    Mount { device: String, target: PathBuf, options: Option<String> },
    /// Activate a swap device or file (recfstab writes its fstab entry from /proc/swaps).
    Swapon { target: String },
    /// Open a LUKS2 container apply just made, for formatting and mounting.
    LuksOpen {
        partition: String,
        mapper: String,
        key_file: String,
        key_slot: Option<u8>,
    },
}

fn run(phase: Phase, program: &str, args: &[&str]) -> ExecutionAction {
    ExecutionAction::Run {
        phase,
        program: program.to_string(),
        args: args.iter().map(|a| a.to_string()).collect(),
        stdin: None,
        ok: OK,
    }
}

pub fn execute_plan(
    plan: &PartitionPlan,
    opts: &ApplyOptions,
    encrypt: &crate::cli::EncryptArgs,
) -> Result<ApplyResult> {
    ensure_mount_root_safe(&opts.mount_root)?;
    let grouped = build_apply_actions_grouped(plan, &opts.mount_root);
    let actions = grouped.all();
    let programs = required_programs(&actions);

    // The disk checks only read; dry-run reports what apply would refuse
    // instead of stopping, so a preview says whether apply can run.
    let disk_checks: [&dyn Fn() -> Result<()>; 5] = [
        &|| ensure_root_for_apply(),
        &|| ensure_required_tools(&programs),
        &|| ensure_disk_writable(&plan.disk.path),
        &|| ensure_disk_not_mounted(&plan.disk.path),
        &|| ensure_disk_not_in_use(&plan.disk.path),
    ];
    let mut warnings = Vec::new();
    if opts.dry_run && opts.skip_disk_checks {
        // A recorded inventory: there is no live disk to check.
    } else if opts.dry_run {
        warnings.extend(disk_checks.iter().filter_map(|check| check().err()).map(|e| e.to_string()));
        if plan.encryption.is_some() {
            // Fail fast on an unusable passphrase file, even in a dry run.
            passphrase_for_dry_run(encrypt)?;
        }
    } else {
        ensure_confirmation(opts.confirm_token.as_deref())?;
        for check in disk_checks {
            check()?;
        }
    }
    // The secret, only on a real encrypted run. A dry run never asks on the
    // terminal and keeps no secret.
    let secrets = if opts.dry_run {
        None
    } else {
        secrets_for_apply(plan, encrypt)?
    };
    let advice = match &plan.encryption {
        Some(_) if !opts.skip_disk_checks => passphrase_file_advice(encrypt),
        _ => Vec::new(),
    };
    if !opts.json {
        for line in &advice {
            eprintln!("recpart: {line}");
        }
    }
    // A signal is from here on noted, and stops apply before its next step.
    if !opts.dry_run {
        passphrase::note_ending_signals();
    }

    let mounted: Vec<MountMapping> = actions
        .iter()
        .filter_map(|action| match action {
            ExecutionAction::Mount { device, target, .. } => Some(MountMapping {
                path: target.to_string_lossy().to_string(),
                device: device.clone(),
            }),
            _ => None,
        })
        .collect();
    let swaps: Vec<String> = actions
        .iter()
        .filter_map(|action| match action {
            ExecutionAction::Swapon { target } => Some(target.clone()),
            _ => None,
        })
        .collect();
    let handoff = build_handoff(plan, mounted, swaps).inspect_err(|_| {
        passphrase::remove_secrets(&plan.disk.path);
        passphrase::remove_disk_key(&plan.disk.path);
    })?;

    let steps = if opts.dry_run {
        actions.iter().map(|action| action.record(true)).collect()
    } else {
        let mut records = Vec::with_capacity(actions.len());
        let mut activated: Vec<Activated> = Vec::new();

        // 1. Pre-format steps (wipefs, shrink, sfdisk, udevadm settle, VerifyPartitions, grow).
        for action in &grouped.pre {
            let record = match run_action(action, plan, &opts.mount_root) {
                Ok(record) => record,
                Err(err) => {
                    let err = rollback(err, &activated);
                    passphrase::remove_secrets(&plan.disk.path);
                    passphrase::remove_disk_key(&plan.disk.path);
                    return Err(err);
                }
            };
            record_activated(action, &mut activated);
            records.push(record);
        }

        // 2. Per-partition format & LUKS steps: each group targets a disjoint
        //    partition and mapper name, so all groups run concurrently while
        //    1 GiB Argon2id KDF calls are gated by available RAM.
        if grouped.format_groups.len() <= 1 {
            for group in &grouped.format_groups {
                for action in group {
                    let record = match run_action(action, plan, &opts.mount_root) {
                        Ok(record) => record,
                        Err(err) => {
                            let err = rollback(err, &activated);
                            passphrase::remove_secrets(&plan.disk.path);
                            passphrase::remove_disk_key(&plan.disk.path);
                            return Err(err);
                        }
                    };
                    record_activated(action, &mut activated);
                    records.push(record);
                }
            }
        } else {
            let argon2_sem = Semaphore::new(max_heavy_argon2_permits());
            let failed = AtomicBool::new(false);
            let first_err: Mutex<Option<RecpartError>> = Mutex::new(None);
            let shared_activated: Mutex<Vec<Activated>> = Mutex::new(Vec::new());
            let group_records: Vec<Mutex<Vec<CommandRecord>>> = grouped
                .format_groups
                .iter()
                .map(|g| Mutex::new(Vec::with_capacity(g.len())))
                .collect();

            thread::scope(|s| {
                for (group, slot) in grouped.format_groups.iter().zip(group_records.iter()) {
                    let argon2_sem = &argon2_sem;
                    let failed = &failed;
                    let first_err = &first_err;
                    let shared_activated = &shared_activated;
                    let mount_root = &opts.mount_root;
                    s.spawn(move || {
                        let mut local_records = Vec::with_capacity(group.len());
                        for action in group {
                            if failed.load(Ordering::Relaxed) {
                                break;
                            }
                            let _permit = if is_heavy_argon2_action(action) {
                                Some(argon2_sem.acquire())
                            } else {
                                None
                            };
                            if failed.load(Ordering::Relaxed) {
                                break;
                            }
                            match run_action(action, plan, mount_root) {
                                Ok(record) => {
                                    if let ExecutionAction::LuksOpen { mapper, .. } = action {
                                        shared_activated
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .push(Activated::Mapper(mapper.clone()));
                                    }
                                    local_records.push(record);
                                }
                                Err(err) => {
                                    failed.store(true, Ordering::Relaxed);
                                    let mut guard =
                                        first_err.lock().unwrap_or_else(|e| e.into_inner());
                                    if guard.is_none() {
                                        *guard = Some(err);
                                    }
                                    break;
                                }
                            }
                        }
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = local_records;
                    });
                }
            });

            activated.extend(shared_activated.into_inner().unwrap_or_else(|e| e.into_inner()));
            if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
                let err = rollback(err, &activated);
                passphrase::remove_secrets(&plan.disk.path);
                passphrase::remove_disk_key(&plan.disk.path);
                return Err(err);
            }
            for slot in group_records {
                records.extend(slot.into_inner().unwrap_or_else(|e| e.into_inner()));
            }
        }

        // 3. Post-format steps (parent-first mounts, swap activation).
        for action in &grouped.post {
            let record = match run_action(action, plan, &opts.mount_root) {
                Ok(record) => record,
                Err(err) => {
                    let err = rollback(err, &activated);
                    passphrase::remove_secrets(&plan.disk.path);
                    passphrase::remove_disk_key(&plan.disk.path);
                    return Err(err);
                }
            };
            record_activated(action, &mut activated);
            records.push(record);
        }
        records
    };
    // The mounts stay: the installed system is left mounted for recsetup.
    // The passphrase and recovery copies always go; the disk key stays for
    // `recab init --disk-key` (a reboot of the live system removes it).
    passphrase::remove_secrets(&plan.disk.path);

    let handoff = handoff_with_encryption(plan, handoff)?;
    let encryption = match (&secrets, &plan.encryption) {
        (Some(secrets), Some(_)) if !opts.dry_run => Some(ApplyEncryption {
            recovery_key: String::from_utf8_lossy(&secrets.recovery).into_owned(),
            key_file: (plan.mode == crate::types::InstallMode::Ab)
                .then(|| passphrase::disk_key_path(&plan.disk.path)),
            devices: encrypted_devices(plan),
        }),
        _ => None,
    };

    Ok(ApplyResult {
        schema_version: APPLY_SCHEMA_VERSION,
        mode: plan.mode,
        layout_request: plan.layout_request.clone(),
        resolved_layout: plan.resolved_layout.clone(),
        disk: plan.disk.clone(),
        dry_run: opts.dry_run,
        steps,
        partition_map: plan.partitions.clone(),
        formatted_devices: formatted_devices(plan),
        handoff,
        warnings,
        advice,
        summary: plan.summary.clone(),
        disk_checks_skipped: opts.dry_run && opts.skip_disk_checks,
        encryption,
    })
}

/// The secret material of a real encrypted apply: the passphrase (from its
/// file, or asked twice), the recovery key, and on A/B the disk key, written
/// to `/run/recpart` for cryptsetup's `--key-file`.
struct Secrets {
    recovery: Vec<u8>,
}

impl Drop for Secrets {
    fn drop(&mut self) {
        passphrase::zeroize_bytes(&mut self.recovery);
    }
}

/// Read or ask for the passphrase, check it, and write the run's key files.
fn secrets_for_apply(
    plan: &PartitionPlan,
    encrypt: &crate::cli::EncryptArgs,
) -> Result<Option<Secrets>> {
    if plan.encryption.is_none() {
        return Ok(None);
    }
    let mut passphrase = match &encrypt.passphrase_file {
        Some(path) => {
            let mut passphrase = passphrase::read_from_file(path)?;
            if let Err(err) = passphrase::validate(&passphrase, encrypt.short_passphrase) {
                passphrase::zeroize_bytes(&mut passphrase);
                return Err(err);
            }
            passphrase
        }
        None => {
            let mut passphrase = passphrase::prompt()?;
            if let Err(err) = passphrase::validate(&passphrase, encrypt.short_passphrase) {
                passphrase::zeroize_bytes(&mut passphrase);
                return Err(err);
            }
            passphrase
        }
    };
    let mut recovery = match passphrase::new_recovery_key() {
        Ok(r) => r,
        Err(err) => {
            passphrase::zeroize_bytes(&mut passphrase);
            return Err(err);
        }
    };
    let mut disk_key = match (plan.mode == crate::types::InstallMode::Ab)
        .then(|| passphrase::random_bytes(passphrase::DISK_KEY_LEN))
        .transpose()
    {
        Ok(k) => k,
        Err(err) => {
            passphrase::zeroize_bytes(&mut passphrase);
            passphrase::zeroize_bytes(&mut recovery);
            return Err(err);
        }
    };
    let res = passphrase::write_run_files(&plan.disk.path, &passphrase, &recovery, disk_key.as_deref());
    passphrase::zeroize_bytes(&mut passphrase);
    if let Some(ref mut key) = disk_key {
        passphrase::zeroize_bytes(key);
    }
    if let Err(err) = res {
        passphrase::zeroize_bytes(&mut recovery);
        return Err(err);
    }
    Ok(Some(Secrets { recovery }))
}

/// Advice about where the passphrase file lies and who can read it; apply
/// does not refuse for it.
fn passphrase_file_advice(encrypt: &crate::cli::EncryptArgs) -> Vec<String> {
    encrypt
        .passphrase_file
        .as_deref()
        .map(passphrase::file_warnings)
        .unwrap_or_default()
}

/// Read and check the passphrase file of a dry run (no secrets are kept).
fn passphrase_for_dry_run(encrypt: &crate::cli::EncryptArgs) -> Result<()> {
    if let Some(path) = encrypt.passphrase_file.as_deref() {
        let mut passphrase = passphrase::read_from_file(path)?;
        let res = passphrase::validate(&passphrase, encrypt.short_passphrase);
        passphrase::zeroize_bytes(&mut passphrase);
        res?;
    }
    Ok(())
}

/// The plan's encrypted partitions as handoff devices, in summary order.
fn encrypted_devices(plan: &PartitionPlan) -> Vec<EncryptedDevice> {
    plan.summary
        .iter()
        .filter(|c| c.encrypted)
        .filter_map(|c| {
            let role = c.role?;
            let uuid = c.part_uuid.as_deref()?;
            Some(EncryptedDevice {
                role,
                partition: c.device.clone(),
                mapper: mapper_device(uuid),
            })
        })
        .collect()
}

/// The handoff with the encrypted devices and the disk key file.
fn handoff_with_encryption(
    plan: &PartitionPlan,
    mut handoff: crate::types::HandoffPayload,
) -> Result<crate::types::HandoffPayload> {
    if plan.encryption.is_some() {
        handoff.devices = encrypted_devices(plan);
        handoff.key_file = (plan.mode == crate::types::InstallMode::Ab)
            .then(|| passphrase::disk_key_path(&plan.disk.path));
    }
    Ok(handoff)
}

/// What a failed apply undoes, newest first.
enum Activated {
    Mount(String),
    Swap(String),
    /// An opened LUKS mapping, closed newest first (after its mounts).
    Mapper(String),
}

/// Deactivate the swaps, unmount everything this run mounted (reverse
/// order) and close every mapping it opened, and fold the outcome into the
/// returned error.
fn rollback(mut err: RecpartError, activated: &[Activated]) -> RecpartError {
    if activated.is_empty() {
        return err;
    }

    let mut failed = Vec::new();
    let mut undone = Vec::new();
    for item in activated.iter().rev() {
        match item {
            Activated::Mapper(mapper) => {
                undone.push(mapper.clone());
                match Command::new("cryptsetup")
                    .args(["close", "--", mapper])
                    .output()
                {
                    Ok(output) if output.status.success() => {}
                    Ok(output) => failed.push(format!(
                        "{mapper} ({})",
                        String::from_utf8_lossy(&output.stderr).trim()
                    )),
                    Err(e) => failed.push(format!("{mapper} ({e})")),
                }
            }
            Activated::Mount(target) | Activated::Swap(target) => {
                let program = match item {
                    Activated::Mount(_) => "umount",
                    _ => "swapoff",
                };
                undone.push(target.clone());
                match Command::new(program).args(["--", target]).output() {
                    Ok(output) if output.status.success() => {}
                    Ok(output) => failed.push(format!(
                        "{target} ({})",
                        String::from_utf8_lossy(&output.stderr).trim()
                    )),
                    Err(e) => failed.push(format!("{target} ({e})")),
                }
            }
        }
    }

    if failed.is_empty() {
        err.observed = format!(
            "{}; rolled back: {}",
            err.observed,
            undone.join(", ")
        );
    } else {
        err.observed = format!(
            "{}; rollback could not undo: {}",
            err.observed,
            failed.join(", ")
        );
    }
    err
}

fn ensure_confirmation(token: Option<&str>) -> Result<()> {
    if matches!(token, Some(CONFIRM_TOKEN)) {
        return Ok(());
    }

    Err(RecpartError::new(
        ErrorCode::MissingConfirmation,
        "apply",
        format!("--confirm {CONFIRM_TOKEN} is provided for destructive apply"),
        format!("received token: {:?}", token),
        format!("Re-run with --confirm {CONFIRM_TOKEN} to acknowledge destructive disk changes."),
    ))
}

/// The filesystem-creation command for a created or formatted partition: a
/// plain mkfs on the partition, or the LUKS2 sequence on it for an encrypted
/// one (format, recovery and disk keys, open, then mkfs inside the mapping).
/// `None`: an encrypted partition's plain mkfs (built by `luks_actions`).
fn format_command(change: &PartitionChange) -> Option<ExecutionAction> {
    if change.encrypted {
        return None;
    }
    let after = change.after.as_ref()?;
    let fs = after.filesystem.as_deref().and_then(Filesystem::from_blkid)?;
    let label = after.fs_label.as_deref().filter(|l| !l.is_empty());
    let (program, args) = fs.mkfs(label);
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    args.push("--");
    args.push(&change.device);
    Some(run(Phase::Format, program, &args))
}

/// The LUKS2 sequence for an encrypted created or formatted partition, after
/// `VerifyPartitions`: format it, add the recovery key and (on A/B) the disk
/// key, open it, and make the filesystem inside the open mapping.
fn luks_actions(
    change: &PartitionChange,
    mode: crate::types::InstallMode,
    disk: &Path,
) -> Vec<ExecutionAction> {
    let Some(uuid) = change.part_uuid.as_deref() else {
        return Vec::new();
    };
    let mapper = mapper_name(uuid);
    let device = change.device.as_str();
    let label = change.role.and_then(Role::luks_label).unwrap_or("LUKS");
    let key_file = passphrase::passphrase_path(disk);
    let recovery = passphrase::recovery_path(disk);
    let mut actions = vec![run(
        Phase::Format,
        "cryptsetup",
        &[
            "luksFormat",
            "--type",
            "luks2",
            "--batch-mode",
            "--cipher",
            "aes-xts-plain64",
            "--key-size",
            "512",
            "--pbkdf",
            "argon2id",
            // These are cryptsetup's LUKS2 defaults, written out: they cap
            // memory at 1 GiB and threads at 4 and aim at 2 s per try. The
            // unlock time is still benchmarked on this machine, which goes
            // lower when it is slower, has fewer CPUs, or 1 GiB is more than
            // half its memory, so it can always open its own disk.
            "--pbkdf-memory",
            "1048576",
            "--pbkdf-parallel",
            "4",
            "--iter-time",
            "2000",
            "--label",
            label,
            "--key-file",
            &key_file,
            "--",
            device,
        ],
    )];
    let (open_key, open_slot) = if mode == crate::types::InstallMode::Ab {
        // Add slot 2 (disk.key, pbkdf2-1000) first, then use slot 2 to unlock
        // when adding slot 1 (recovery) and opening the container: identical
        // on-disk slots (0=passphrase, 1=recovery, 2=disk.key) while skipping
        // two redundant Argon2id unlocks per partition.
        let disk_key = passphrase::disk_key_path(disk);
        actions.push(run(
            Phase::Format,
            "cryptsetup",
            &[
                "luksAddKey",
                "--key-file",
                &key_file,
                "--key-slot",
                "2",
                "--pbkdf",
                "pbkdf2",
                "--pbkdf-force-iterations",
                "1000",
                "--",
                device,
                &disk_key,
            ],
        ));
        actions.push(run(
            Phase::Format,
            "cryptsetup",
            &[
                "luksAddKey",
                "--key-file",
                &disk_key,
                "--key-slot",
                "1",
                "--pbkdf-memory",
                "1048576",
                "--pbkdf-parallel",
                "4",
                "--iter-time",
                "2000",
                "--",
                device,
                &recovery,
            ],
        ));
        (disk_key, Some(2))
    } else {
        actions.push(run(
            Phase::Format,
            "cryptsetup",
            &[
                "luksAddKey",
                "--key-file",
                &key_file,
                "--pbkdf-memory",
                "1048576",
                "--pbkdf-parallel",
                "4",
                "--iter-time",
                "2000",
                "--",
                device,
                &recovery,
            ],
        ));
        (key_file.clone(), None)
    };
    actions.push(ExecutionAction::LuksOpen {
        partition: device.to_string(),
        mapper: mapper.clone(),
        key_file: open_key,
        key_slot: open_slot,
    });
    let fs_label = change
        .after
        .as_ref()
        .and_then(|after| after.fs_label.as_deref())
        .filter(|l| !l.is_empty());
    let (program, mut args) = Filesystem::Ext4.mkfs(fs_label);
    args.push("--".to_string());
    args.push(format!("/dev/mapper/{mapper}"));
    actions.push(ExecutionAction::Run {
        phase: Phase::Format,
        program: program.to_string(),
        args,
        stdin: None,
        ok: OK,
    });
    actions
}

/// The commands that resize a partition's filesystem: before the table
/// write for a shrink, after it for a grow.
fn resize_actions(change: &PartitionChange) -> Vec<ExecutionAction> {
    let (Some(before), Some(after)) = (&change.before, &change.after) else {
        return Vec::new();
    };
    let Some(tool) = resize_support(before.filesystem.as_deref()) else {
        return Vec::new();
    };
    let device = change.device.as_str();
    let shrink = after.size_bytes < before.size_bytes;
    let bytes = after.size_bytes.to_string();
    match tool {
        ResizeTool::Ext => {
            let size = format!("{}M", after.size_bytes / MIB);
            let mut fsck = run(Phase::Resize, "e2fsck", &["-f", "-p", "--", device]);
            if let ExecutionAction::Run { ok, .. } = &mut fsck {
                *ok = E2FSCK_OK;
            }
            let resize = if shrink {
                run(Phase::Resize, "resize2fs", &["--", device, &size])
            } else {
                run(Phase::Resize, "resize2fs", &["--", device])
            };
            vec![fsck, resize]
        }
        ResizeTool::Ntfs => {
            // The test run refuses a hibernated or unclean volume before anything changes;
            // the real run reads its confirmation from stdin.
            let size_args: Vec<&str> = if shrink { vec!["--size", &bytes] } else { vec![] };
            let mut test = vec!["--no-action", "--no-progress-bar"];
            test.extend(&size_args);
            test.push("--");
            test.push(device);
            let mut real = vec!["--no-progress-bar"];
            real.extend(&size_args);
            real.push("--");
            real.push(device);
            let mut resize = run(Phase::Resize, "ntfsresize", &real);
            if let ExecutionAction::Run { stdin, .. } = &mut resize {
                *stdin = Some("y\n".to_string());
            }
            vec![run(Phase::Resize, "ntfsresize", &test), resize]
        }
    }
}

struct StructuredActions {
    pre: Vec<ExecutionAction>,
    format_groups: Vec<Vec<ExecutionAction>>,
    post: Vec<ExecutionAction>,
}

impl StructuredActions {
    fn all(&self) -> Vec<ExecutionAction> {
        let mut out = Vec::with_capacity(
            self.pre.len()
                + self.format_groups.iter().map(Vec::len).sum::<usize>()
                + self.post.len(),
        );
        out.extend(self.pre.iter().cloned());
        for group in &self.format_groups {
            out.extend(group.iter().cloned());
        }
        out.extend(self.post.iter().cloned());
        out
    }
}

fn record_activated(action: &ExecutionAction, activated: &mut Vec<Activated>) {
    match action {
        ExecutionAction::Mount { target, .. } => {
            activated.push(Activated::Mount(target.to_string_lossy().to_string()))
        }
        ExecutionAction::Swapon { target } => activated.push(Activated::Swap(target.clone())),
        ExecutionAction::LuksOpen { mapper, .. } => {
            activated.push(Activated::Mapper(mapper.clone()))
        }
        _ => {}
    }
}

/// Whether `action` runs a 1 GiB Argon2id KDF (`luksFormat`, `luksAddKey`, or passphrase `LuksOpen`).
fn is_heavy_argon2_action(action: &ExecutionAction) -> bool {
    match action {
        ExecutionAction::Run { program, args, .. } if program == "cryptsetup" => args
            .iter()
            .any(|a| a == "luksFormat" || a == "luksAddKey" || a == "1048576"),
        ExecutionAction::LuksOpen { key_slot: None, .. } => true,
        _ => false,
    }
}

/// Allow at most one 1 GiB Argon2id KDF per ~2 GiB of available RAM (minimum 1)
/// so parallel LUKS formatting never triggers OOM on small VMs.
fn max_heavy_argon2_permits() -> usize {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let avail_kib = meminfo
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("MemAvailable:")?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
        .unwrap_or(0);
    let avail_mib = avail_kib / 1024;
    ((avail_mib / 2048) as usize).max(1)
}

struct Semaphore {
    available: Mutex<usize>,
    ready: Condvar,
}

struct SemaphorePermit<'a>(&'a Semaphore);

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            available: Mutex::new(permits.max(1)),
            ready: Condvar::new(),
        }
    }

    fn acquire(&self) -> SemaphorePermit<'_> {
        let mut avail = self.available.lock().unwrap_or_else(|e| e.into_inner());
        while *avail == 0 {
            avail = self.ready.wait(avail).unwrap_or_else(|e| e.into_inner());
        }
        *avail -= 1;
        SemaphorePermit(self)
    }
}

impl Drop for SemaphorePermit<'_> {
    fn drop(&mut self) {
        let mut avail = self.0.available.lock().unwrap_or_else(|e| e.into_inner());
        *avail += 1;
        self.0.ready.notify_one();
    }
}

/// Every step of apply, derived from the plan: shrink filesystems, write the
/// table (after erasing the disk, for a template or a new table), grow
/// filesystems, format each created or formatted partition (grouped per
/// disjoint partition so formatting/LUKS runs in parallel), mount each
/// partition that has a mount point at `<mount_root><mountpoint>`,
/// parents first, then activate swap.
fn build_apply_actions_grouped(plan: &PartitionPlan, mount_root: &Path) -> StructuredActions {
    let disk = plan.disk.path.to_string_lossy().to_string();
    let resized = |grow: bool| {
        plan.summary
            .iter()
            .filter(|c| c.change == ChangeKind::Resized)
            .filter(move |c| match (&c.before, &c.after) {
                (Some(b), Some(a)) => (a.size_bytes > b.size_bytes) == grow,
                _ => false,
            })
            .flat_map(resize_actions)
    };
    let mut pre = Vec::new();
    if plan.wipes_disk {
        // No --force: wipefs then refuses devices that are busy.
        pre.push(run(Phase::Partition, "wipefs", &["-a", "--", &disk]));
    }
    pre.extend(resized(false));
    let mut sfdisk = if plan.wipes_disk {
        run(Phase::Partition, "sfdisk", &["--lock=yes", "--", &disk])
    } else {
        // Editing a table: keep every signature on the disk and its partitions.
        run(
            Phase::Partition,
            "sfdisk",
            &["--lock=yes", "--wipe", "never", "--wipe-partitions", "never", "--", &disk],
        )
    };
    if let ExecutionAction::Run { stdin, .. } = &mut sfdisk {
        *stdin = Some(plan.sfdisk_script.clone());
    }
    pre.push(sfdisk);
    // Let udev finish with the new partitions; VerifyPartitions then waits for the nodes.
    let mut settle = run(Phase::Partition, "udevadm", &["settle", "--timeout=10"]);
    if let ExecutionAction::Run { ok, .. } = &mut settle {
        *ok = SETTLE_OK;
    }
    pre.push(settle);
    pre.push(ExecutionAction::VerifyPartitions);
    pre.extend(resized(true));

    let mut format_groups: Vec<Vec<ExecutionAction>> = Vec::new();
    for action in plan
        .summary
        .iter()
        .filter(|c| matches!(c.change, ChangeKind::Created | ChangeKind::Formatted))
        .filter(|c| !c.encrypted)
        .filter_map(format_command)
    {
        format_groups.push(vec![action]);
    }
    for change in plan
        .summary
        .iter()
        .filter(|c| matches!(c.change, ChangeKind::Created | ChangeKind::Formatted) && c.encrypted)
    {
        let group = luks_actions(change, plan.mode, &plan.disk.path);
        if !group.is_empty() {
            format_groups.push(group);
        }
    }

    let mut post = Vec::new();
    // The installed system's root is the mount root itself.
    let sysroot = mount_root.to_path_buf();
    let mut mounted: Vec<&PartitionTemplate> = plan
        .partitions
        .iter()
        .filter(|part| part.mountpoint != NOT_MOUNTED)
        .collect();
    mounted.sort_by_key(|part| part.mountpoint.trim_end_matches('/').matches('/').count());
    let in_sysroot = |path: &str| {
        let relative = path.trim_start_matches('/');
        if relative.is_empty() {
            sysroot.clone()
        } else {
            sysroot.join(relative)
        }
    };
    for part in mounted {
        // The ESP is private (umask=0077), so local users cannot read kernels,
        // initramfs images or loader/random-seed; recfstab writes the same option.
        let esp = part.filesystem == Filesystem::Vfat
            && matches!(part.mountpoint.as_str(), "/boot" | "/efi" | "/boot/efi");
        // An encrypted partition is formatted and mounted by its mapping.
        let device = plan
            .summary
            .iter()
            .find(|c| {
                c.device == partition_device(&plan.disk.path, part.index.into()) && c.encrypted
            })
            .and_then(|c| c.part_uuid.as_deref())
            .map(mapper_device)
            .unwrap_or_else(|| partition_device(&plan.disk.path, part.index.into()));
        post.push(ExecutionAction::Mount {
            device,
            target: in_sysroot(&part.mountpoint),
            options: esp.then(|| "umask=0077".to_string()),
        });
    }

    for part in plan.partitions.iter().filter(|p| p.name == Role::Swap.as_str()) {
        post.push(ExecutionAction::Swapon {
            target: partition_device(&plan.disk.path, part.index.into()),
        });
    }
    if let Some(file) = &plan.swap_file {
        let path = in_sysroot(&file.path).to_string_lossy().to_string();
        let size = format!("{}MiB", file.size_mb);
        post.push(run(Phase::Swap, "fallocate", &["-l", &size, "--", &path]));
        post.push(run(Phase::Swap, "chmod", &["600", "--", &path]));
        post.push(run(Phase::Swap, "mkswap", &["--", &path]));
        post.push(ExecutionAction::Swapon { target: path });
    }

    StructuredActions {
        pre,
        format_groups,
        post,
    }
}

/// The programs `actions` run, plus `umount` for rolling mounts back.
fn required_programs(actions: &[ExecutionAction]) -> Vec<String> {
    let mut programs: Vec<String> = actions
        .iter()
        .filter_map(|action| match action {
            ExecutionAction::Run { program, .. } => Some(program.clone()),
            ExecutionAction::Mount { .. } => Some("mount".to_string()),
            ExecutionAction::Swapon { .. } => Some("swapon".to_string()),
            ExecutionAction::LuksOpen { .. } => Some("cryptsetup".to_string()),
            ExecutionAction::VerifyPartitions => None,
        })
        .chain(["umount".to_string()])
        .chain(
            actions
                .iter()
                .any(|a| matches!(a, ExecutionAction::Swapon { .. }))
                .then(|| "swapoff".to_string()),
        )
        .collect();
    programs.sort();
    programs.dedup();
    programs
}

fn formatted_devices(plan: &PartitionPlan) -> Vec<String> {
    plan.summary
        .iter()
        .filter(|c| matches!(c.change, ChangeKind::Created | ChangeKind::Formatted))
        .map(crate::plan::format_device)
        .collect()
}

/// Every partition of the table apply writes.
fn final_devices(plan: &PartitionPlan) -> Vec<String> {
    plan.summary
        .iter()
        .filter(|c| c.after.is_some())
        .map(|c| c.device.clone())
        .collect()
}

fn run_action(
    action: &ExecutionAction,
    plan: &PartitionPlan,
    mount_root: &Path,
) -> Result<CommandRecord> {
    let fail = |phase: Phase, expected: String, observed: String| {
        RecpartError::new(
            phase.error_code(),
            "exec",
            expected,
            observed,
            format!(
                "Fix the reported {} failure and retry. Disk: {}. If partial mounts were created under {}, unmount them before retry.",
                phase.as_str(),
                plan.disk.path.display(),
                mount_root.display()
            ),
        )
    };
    if let Some(signal) = passphrase::interrupted() {
        return Err(RecpartError::new(
            action.phase().error_code(),
            "exec",
            "apply runs to its end",
            format!("signal {signal} arrived; apply stopped before its next step"),
            "Run apply again.",
        ));
    }
    let mut record = action.record(false);
    match action {
        ExecutionAction::VerifyPartitions => {
            let found = wait_for_partition_devices(plan, Duration::from_secs(10))?;
            record.status = Some(0);
            record.stdout = Some(found.join(" "));
        }
        ExecutionAction::Mount { device, target, options } => {
            fs::create_dir_all(target).map_err(|err| {
                fail(Phase::Mount, format!("'{}' can be created", target.display()), err.to_string())
            })?;
            let mut mount = Command::new("mount");
            if let Some(options) = options {
                mount.arg("-o").arg(options);
            }
            let output = mount
                .arg("--")
                .arg(device)
                .arg(target)
                .output()
                .map_err(|err| fail(Phase::Mount, "mount starts".to_string(), err.to_string()))?;
            record.status = output.status.code();
            if !output.status.success() {
                return Err(fail(
                    Phase::Mount,
                    "mount exits with status 0".to_string(),
                    String::from_utf8_lossy(&output.stderr).trim().to_string(),
                ));
            }
        }
        ExecutionAction::Swapon { target } => {
            let output = Command::new("swapon")
                .args(["--", target])
                .output()
                .map_err(|err| fail(Phase::Swap, "swapon starts".to_string(), err.to_string()))?;
            record.status = output.status.code();
            if !output.status.success() {
                return Err(fail(
                    Phase::Swap,
                    "swapon exits with status 0".to_string(),
                    String::from_utf8_lossy(&output.stderr).trim().to_string(),
                ));
            }
        }
        ExecutionAction::LuksOpen {
            partition,
            mapper,
            key_file,
            key_slot,
        } => {
            let mut cmd = Command::new("cryptsetup");
            cmd.args(["open", "--allow-discards", "--persistent"]);
            if let Some(slot) = key_slot {
                cmd.args(["--key-slot", &slot.to_string()]);
            }
            let output = cmd
                .args(["--key-file", key_file, "--", partition, mapper])
                .output()
                .map_err(|err| {
                    fail(
                        Phase::Format,
                        "cryptsetup open starts".to_string(),
                        err.to_string(),
                    )
                })?;
            record.status = output.status.code();
            if !output.status.success() {
                return Err(fail(
                    Phase::Format,
                    "cryptsetup open exits with status 0".to_string(),
                    String::from_utf8_lossy(&output.stderr).trim().to_string(),
                ));
            }
        }
        ExecutionAction::Run {
            phase,
            program,
            args,
            stdin,
            ok,
        } => {
            // Create the swap file exclusively with mode 0600 (no symlink follow)
            // BEFORE running fallocate so it is never world-readable.
            if *phase == Phase::Swap && program == "fallocate" {
                if let Some(swap_path) = args.last() {
                    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                    let swap_file = fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .mode(0o600)
                        .open(swap_path)
                        .map_err(|err| {
                            fail(
                                Phase::Swap,
                                format!("swap file '{swap_path}' created with mode 0600"),
                                err.to_string(),
                            )
                        })?;
                    swap_file
                        .set_permissions(fs::Permissions::from_mode(0o600))
                        .map_err(|err| {
                            let _ = fs::remove_file(swap_path);
                            fail(
                                Phase::Swap,
                                format!("swap file '{swap_path}' keeps mode 0600"),
                                err.to_string(),
                            )
                        })?;
                }
            }
            let mut cmd = Command::new(program);
            cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
            if stdin.is_some() {
                cmd.stdin(Stdio::piped());
            }
            let mut child = cmd
                .spawn()
                .map_err(|err| fail(*phase, format!("{program} starts successfully"), err.to_string()))?;
            if let (Some(payload), Some(mut handle)) = (stdin, child.stdin.take()) {
                handle.write_all(payload.as_bytes()).map_err(|err| {
                    fail(*phase, format!("{program} accepts stdin payload"), err.to_string())
                })?;
            }
            let output = child
                .wait_with_output()
                .map_err(|err| {
                    if *phase == Phase::Swap && program == "fallocate" {
                        if let Some(swap_path) = args.last() {
                            let _ = fs::remove_file(swap_path);
                        }
                    }
                    fail(*phase, format!("{program} exits cleanly"), err.to_string())
                })?;
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let status = output.status.code().unwrap_or(-1);
            if !ok.contains(&status) {
                if *phase == Phase::Swap && program == "fallocate" {
                    if let Some(swap_path) = args.last() {
                        let _ = fs::remove_file(swap_path);
                    }
                }
                return Err(fail(
                    *phase,
                    format!("{program} exits with status 0"),
                    format!("exit {status}; stderr: {stderr}"),
                ));
            }
            record.status = Some(status);
            record.stdout = (!stdout.is_empty()).then_some(stdout);
            record.stderr = (!stderr.is_empty()).then_some(stderr);
        }
    }
    Ok(record)
}

/// Wait until the kernel exposes exactly the planned partitions as children of
/// the target disk, and each planned device node exists. Returns the kernel's
/// partition names.
fn wait_for_partition_devices(plan: &PartitionPlan, timeout: Duration) -> Result<Vec<String>> {
    let devices = final_devices(plan);
    let expected: Vec<String> = {
        let mut names: Vec<String> = devices
            .iter()
            .filter_map(|dev| Path::new(dev).file_name())
            .map(|name| name.to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    };

    let start = Instant::now();
    let mut delay_ms = 20u64;
    loop {
        let kernel = kernel_partition_names(&plan.disk.path)?;
        let missing_nodes = devices
            .iter()
            .filter(|dev| !Path::new(dev.as_str()).exists())
            .cloned()
            .collect::<Vec<_>>();

        if kernel == expected && missing_nodes.is_empty() {
            return Ok(kernel);
        }

        if start.elapsed() >= timeout {
            return Err(RecpartError::new(
                ErrorCode::PartitionApplyFailed,
                "exec",
                format!(
                    "kernel exposes exactly the planned partitions of {}: {}",
                    plan.disk.path.display(),
                    expected.join(", ")
                ),
                format!(
                    "after {:?}: kernel partitions [{}], missing device nodes [{}]",
                    timeout,
                    kernel.join(", "),
                    missing_nodes.join(", ")
                ),
                "Check dmesg for partition table errors, run 'udevadm settle', then retry.",
            ));
        }

        thread::sleep(Duration::from_millis(delay_ms));
        delay_ms = (delay_ms * 2).min(250);
    }
}

impl ExecutionAction {
    fn phase(&self) -> Phase {
        match self {
            ExecutionAction::Run { phase, .. } => *phase,
            ExecutionAction::VerifyPartitions => Phase::Partition,
            ExecutionAction::Mount { .. } => Phase::Mount,
            ExecutionAction::Swapon { .. } => Phase::Swap,
            ExecutionAction::LuksOpen { .. } => Phase::Format,
        }
    }

    fn program_and_args(&self) -> (String, Vec<String>) {
        match self {
            ExecutionAction::Run { program, args, .. } => (program.clone(), args.clone()),
            ExecutionAction::VerifyPartitions => ("verify-partitions".to_string(), Vec::new()),
            ExecutionAction::LuksOpen {
                partition,
                mapper,
                key_file,
                key_slot,
            } => {
                let mut args = vec![
                    "open".to_string(),
                    "--allow-discards".to_string(),
                    "--persistent".to_string(),
                ];
                if let Some(slot) = key_slot {
                    args.push("--key-slot".to_string());
                    args.push(slot.to_string());
                }
                args.extend([
                    "--key-file".to_string(),
                    key_file.clone(),
                    "--".to_string(),
                    partition.clone(),
                    mapper.clone(),
                ]);
                ("cryptsetup".to_string(), args)
            }
            ExecutionAction::Mount { device, target, options } => {
                let mut args = Vec::new();
                if let Some(options) = options {
                    args.push("-o".to_string());
                    args.push(options.clone());
                }
                args.push("--".to_string());
                args.push(device.clone());
                args.push(target.to_string_lossy().to_string());
                ("mount".to_string(), args)
            }
            ExecutionAction::Swapon { target } => {
                ("swapon".to_string(), vec!["--".to_string(), target.clone()])
            }
        }
    }

    /// The step as reported in JSON, before it has run.
    fn record(&self, dry_run: bool) -> CommandRecord {
        let (program, args) = self.program_and_args();
        let command = if args.is_empty() {
            program.clone()
        } else {
            format!("{} {}", program, args.join(" "))
        };
        CommandRecord {
            phase: self.phase().as_str().to_string(),
            command,
            program,
            args,
            status: None,
            stdout: None,
            stderr: None,
            dry_run,
        }
    }
}
