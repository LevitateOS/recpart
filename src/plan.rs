use crate::error::{ErrorCode, RecpartError, Result};
use crate::passphrase::new_guid;
use crate::policy::{
    ab_max_root_mb, build_templates, remaining_min_mb, resolve_layout_request, DEFAULT_AB_MIN_STATE_MB,
    MIN_AB_ROOT_MB, TABLE_ROOM_MB,
};
use crate::manual::state_of;
use crate::types::{
    ChangeKind, EncryptionPlan, InspectResult, InstallMode, LayoutRequest, PartitionChange,
    PartitionPlan, PartitionState, PartitionTemplate, Role, ENCRYPTION_FORMAT, PLAN_SCHEMA_VERSION, encrypted_roles,
};
use crate::cli::EncryptArgs;
use std::collections::BTreeMap;
use std::path::Path;

use crate::policy::MIB as MB;

/// Plan the layout for `disk`; the disk must hold every fixed-size partition
/// plus the policy minimum for the one that takes the remaining space.
pub fn build_plan(
    inventory: &InspectResult,
    mode: InstallMode,
    layout_request: LayoutRequest,
    encrypt: &EncryptArgs,
) -> Result<PartitionPlan> {
    build_confirmed_plan(inventory, mode, layout_request, encrypt, &BTreeMap::new())
}

/// [`build_plan`], with the GUIDs a confirmed plan assigned to its encrypted
/// partitions, by partition number (`apply --expect`).
pub fn build_confirmed_plan(
    inventory: &InspectResult,
    mode: InstallMode,
    layout_request: LayoutRequest,
    encrypt: &EncryptArgs,
    confirmed_guids: &BTreeMap<u32, String>,
) -> Result<PartitionPlan> {
    let disk = inventory.disk.target.clone();
    let disk_mb = disk.size_bytes / MB;
    let resolved_layout = resolve_layout_request(mode, &layout_request, disk_mb)?;
    let partitions = build_templates(&resolved_layout);
    let min_required: u64 = partitions
        .iter()
        .map(|p| u64::from(p.size_mb.unwrap_or_else(|| remaining_min_mb(mode))))
        .sum();

    if disk_mb < min_required + TABLE_ROOM_MB {
        return Err(too_small(mode, &resolved_layout, disk_mb, min_required));
    }

    let encryption = encrypted_plan(mode, encrypt);
    let summary = template_summary(inventory, &partitions, encryption.as_ref(), confirmed_guids)?;
    let sfdisk_script = sfdisk_script_for(&partitions, &summary);

    Ok(PartitionPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        mode,
        layout_request,
        resolved_layout,
        disk,
        partitions,
        sfdisk_script,
        manual_layout: None,
        wipes_disk: true,
        summary,
        swap_file: None,
        disk_serial: inventory.disk.serial.clone(),
        table_id: inventory.table_id.clone(),
        erased_signatures: inventory.signatures.clone(),
        encryption,
    })
}

/// The refusal of a disk that cannot hold the layout, saying what does fit.
fn too_small(
    mode: InstallMode,
    layout: &crate::types::ResolvedLayout,
    disk_mb: u64,
    min_required: u64,
) -> RecpartError {
    let need = min_required + TABLE_ROOM_MB;
    let found = format!("disk has {disk_mb}MB");
    let (Some(root), InstallMode::Ab) = (layout.root_a_size_mb, mode) else {
        return RecpartError::new(
            ErrorCode::PlanGeneration,
            "plan",
            format!("disk must have at least {need}MB for mode {mode}"),
            found,
            "Choose a larger disk or adjust partition policy defaults.",
        );
    };
    let state = layout.state_size_mb.unwrap_or(DEFAULT_AB_MIN_STATE_MB);
    let fits = ab_max_root_mb(disk_mb, layout.efi_size_mb, state);
    let advice = if fits >= u64::from(MIN_AB_ROOT_MB) {
        format!(
            "Give each root at most {fits}MB (--root-a-size-mb {fits}): this disk leaves that after the {}MB ESP and {state}MB for state.",
            layout.efi_size_mb
        )
    } else {
        let least = crate::policy::min_disk_mb(mode);
        format!("Choose a disk of at least {least}MB: two roots of at least {MIN_AB_ROOT_MB}MB, {DEFAULT_AB_MIN_STATE_MB}MB for state and the ESP.")
    };
    RecpartError::new(
        ErrorCode::PlanGeneration,
        "plan",
        format!(
            "disk must have at least {need}MB for the layout (ESP {}MB, two roots of {root}MB, state at least {state}MB)",
            layout.efi_size_mb
        ),
        found,
        advice,
    )
}

/// The plan's encryption, or `None` for a plain install.
fn encrypted_plan(mode: InstallMode, encrypt: &EncryptArgs) -> Option<EncryptionPlan> {
    encrypt.encrypt.then(|| EncryptionPlan {
        format: ENCRYPTION_FORMAT.to_string(),
        roles: encrypted_roles(mode).to_vec(),
    })
}

/// Whether `role` is encrypted under `encryption`.
fn is_encrypted(encryption: Option<&EncryptionPlan>, role: Option<Role>) -> bool {
    match (encryption, role) {
        (Some(plan), Some(role)) => plan.roles.contains(&role),
        _ => false,
    }
}

/// A template erases every partition on the disk and creates its own, one
/// after another from 1 MiB, the last taking the rest (as sfdisk places them).
/// An encrypted partition's GUID is assigned here (the confirmed plan's for
/// that number, else a new one), so its PARTUUID (and its mapping name) is
/// known before apply runs.
fn template_summary(
    inventory: &InspectResult,
    partitions: &[PartitionTemplate],
    encryption: Option<&EncryptionPlan>,
    confirmed_guids: &BTreeMap<u32, String>,
) -> Result<Vec<PartitionChange>> {
    let sector = u64::from(inventory.disk.target.logical_sector_bytes);
    let (mut start, end) = crate::inspect::new_gpt_usable(inventory.disk.target.size_bytes, sector);
    let erased = inventory.partitions.iter().map(|part| PartitionChange {
        number: part.number,
        device: part.device.clone(),
        change: ChangeKind::Erased,
        before: Some(state_of(part)),
        after: None,
        role: None,
        mountpoint: None,
        encrypted: false,
        part_uuid: None,
    });
    let mut created = Vec::new();
    for part in partitions {
        let size = part
            .size_mb
            .map(|mb| u64::from(mb) * MB)
            // sfdisk ends the last partition on a 1 MiB boundary.
            .unwrap_or_else(|| crate::inspect::align_down(end, MB).saturating_sub(start));
        let role = crate::types::Role::from_template_name(&part.name);
        let encrypted = is_encrypted(encryption, role);
        let part_uuid = encrypted
            .then(|| match confirmed_guids.get(&u32::from(part.index)) {
                Some(guid) => Ok(guid.clone()),
                None => new_guid(),
            })
            .transpose()?;
        created.push(PartitionChange {
            number: u32::from(part.index),
            device: partition_device(&inventory.disk.target.path, part.index.into()),
            change: ChangeKind::Created,
            before: None,
            after: Some(PartitionState {
                start_bytes: start,
                size_bytes: size,
                filesystem: Some(part.filesystem.as_str().to_string()),
                fs_label: Some(part.label.clone()),
            }),
            role,
            mountpoint: (part.mountpoint != crate::policy::NOT_MOUNTED).then(|| part.mountpoint.clone()),
            encrypted,
            part_uuid,
        });
        start += size;
    }
    Ok(erased.chain(created).collect())
}

/// The sfdisk script for the template's `partitions`, with the GPT partition
/// GUIDs `summary` assigned: a plain install's script is exactly as before
/// (no `uuid=`), an encrypted one pins its containers' GUIDs, which pins
/// their PARTUUIDs, which names their LUKS mappings before apply runs.
pub fn sfdisk_script_for(partitions: &[PartitionTemplate], summary: &[PartitionChange]) -> String {
    let mut lines = Vec::with_capacity(partitions.len() + 1);
    lines.push("label: gpt".to_string());

    for part in partitions {
        let uuid = summary.iter().find_map(|c| {
            (c.change == ChangeKind::Created && c.number == u32::from(part.index) && c.encrypted)
                .then_some(c.part_uuid.as_deref())
                .flatten()
        });
        // sfdisk takes a GUID only among named fields: after `,size,type` the
        // next unnamed field is the bootable flag, and it refuses the line.
        let line = match (part.size_mb, uuid) {
            (Some(size_mb), None) => format!(",{size_mb}M,{}", part.gpt_type),
            (None, None) => format!(",,{}", part.gpt_type),
            (Some(size_mb), Some(uuid)) => format!("size={size_mb}M,type={},uuid={uuid}", part.gpt_type),
            (None, Some(uuid)) => format!("type={},uuid={uuid}", part.gpt_type),
        };
        lines.push(line);
    }

    let mut script = lines.join("\n");
    script.push('\n');
    script
}

/// Backwards-compatible script builder without pinned GUIDs (plain installs).
pub fn build_sfdisk_script(partitions: &[PartitionTemplate]) -> String {
    sfdisk_script_for(partitions, &[])
}

pub fn partition_device(disk: &Path, index: u32) -> String {
    let base = disk.to_string_lossy();
    let needs_p = base
        .chars()
        .last()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false);

    if needs_p {
        format!("{base}p{index}")
    } else {
        format!("{base}{index}")
    }
}

/// The mapper name of an encrypted partition: `luks-<partuuid>`, lower case.
/// Any tool derives it from the PARTUUID without reading anything else.
pub fn mapper_name(part_uuid: &str) -> String {
    format!("luks-{}", part_uuid.to_ascii_lowercase())
}

/// The open mapping's device node.
pub fn mapper_device(part_uuid: &str) -> String {
    format!("/dev/mapper/{}", mapper_name(part_uuid))
}

/// The device apply formats and mounts for `change`: the open mapping for an
/// encrypted partition, the partition itself otherwise.
pub fn format_device(change: &PartitionChange) -> String {
    if change.encrypted {
        change
            .part_uuid
            .as_deref()
            .map(mapper_device)
            .unwrap_or_else(|| change.device.clone())
    } else {
        change.device.clone()
    }
}
