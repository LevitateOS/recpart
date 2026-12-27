use crate::error::{ErrorCode, RecpartError, Result};
use crate::types::{Filesystem, InstallMode, LayoutRequest, PartitionTemplate, ResolvedLayout, Role};

// The installed disk layout: what every tool that formats, mounts, boots or
// carries a partition reads (recpart's templates and manual layouts, recab,
// recsetup, recfstab, the install tests).

/// Where the ESP is mounted in the installed system (recab writes the boot
/// entries and kernels there).
pub const ESP_MOUNT: &str = "/boot";
/// Where the persistent state partition is mounted (recab keeps its state there).
pub const STATE_MOUNT: &str = "/var";
/// Where a home partition is mounted: the image's /home is a link to it.
pub const HOME_MOUNT: &str = "/var/home";
/// The installed system's root.
pub const ROOT_MOUNT: &str = "/";
/// Where the install mounts the new system by default.
pub const DEFAULT_MOUNT_ROOT: &str = "/mnt";

/// GPT partition type GUIDs.
pub const EFI_TYPE: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const LINUX_TYPE: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
pub const SWAP_TYPE: &str = "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F";
pub const BASIC_DATA_TYPE: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";

/// One MiB, the unit of every `_mb` size.
pub const MIB: u64 = 1024 * 1024;

impl Role {
    /// The filesystem recpart makes for the role.
    pub fn filesystem(self) -> Filesystem {
        match self {
            Role::Efi => Filesystem::Vfat,
            Role::Swap => Filesystem::Swap,
            Role::Root | Role::RootA | Role::RootB | Role::State | Role::Home | Role::Other => {
                Filesystem::Ext4
            }
        }
    }

    /// The filesystem label recpart gives the role (`None`: the layout's own).
    pub fn label(self) -> Option<&'static str> {
        Some(match self {
            Role::Efi => "EFI",
            Role::Root => "ROOT",
            Role::RootA => "ROOT_A",
            Role::RootB => "ROOT_B",
            Role::State => "STATE",
            Role::Home => "HOME",
            Role::Swap => "SWAP",
            Role::Other => return None,
        })
    }

    /// The role's mount point in the installed system (`None`: not mounted,
    /// or for `other` the layout's own).
    pub fn mountpoint(self) -> Option<&'static str> {
        match self {
            Role::Efi => Some(ESP_MOUNT),
            Role::Root | Role::RootA => Some(ROOT_MOUNT),
            Role::RootB | Role::Swap | Role::Other => None,
            Role::State => Some(STATE_MOUNT),
            Role::Home => Some(HOME_MOUNT),
        }
    }

    /// The GPT type recpart gives a partition it creates for the role with
    /// the filesystem `fs`: the ESP's, else the filesystem's.
    pub fn gpt_type(role: Option<Role>, fs: Filesystem) -> &'static str {
        match (role, fs) {
            (Some(Role::Efi), _) => EFI_TYPE,
            (_, Filesystem::Swap) => SWAP_TYPE,
            (_, Filesystem::Vfat) => BASIC_DATA_TYPE,
            (_, Filesystem::Ext4) => LINUX_TYPE,
        }
    }

    /// The A/B slot role (`A` or `B`).
    pub fn slot(slot: char) -> Option<Role> {
        match slot.to_ascii_uppercase() {
            'A' => Some(Role::RootA),
            'B' => Some(Role::RootB),
            _ => None,
        }
    }
}

/// The partitions a mode's template creates, in order.
pub fn template_roles(mode: InstallMode) -> &'static [Role] {
    match mode {
        InstallMode::Ab => &[Role::Efi, Role::RootA, Role::RootB, Role::State],
        InstallMode::Mutable => &[Role::Efi, Role::Root],
    }
}

/// The smallest disk a mode's template fits, in MiB: the partitions at their
/// policy minimums (for A/B the roots at `MIN_AB_ROOT_MB` and the state at its
/// minimum; the template's own default root size shrinks to fit, see
/// [`ab_default_root_mb`]) and the table's own room (the first MiB and the
/// backup GPT).
pub fn min_disk_mb(mode: InstallMode) -> u64 {
    match mode {
        InstallMode::Ab => {
            u64::from(DEFAULT_EFI_SIZE_MB)
                + 2 * u64::from(MIN_AB_ROOT_MB)
                + u64::from(DEFAULT_AB_MIN_STATE_MB)
                + TABLE_ROOM_MB
        }
        InstallMode::Mutable => {
            u64::from(DEFAULT_EFI_SIZE_MB) + u64::from(remaining_min_mb(mode)) + TABLE_ROOM_MB
        }
    }
}

/// The table's own room: the first MiB and the backup GPT.
pub const TABLE_ROOM_MB: u64 = 2;

/// Mount point of a partition that is not mounted during installation (the
/// inactive A/B slot), as in fstab.
pub const NOT_MOUNTED: &str = "none";
pub const DEFAULT_EFI_SIZE_MB: u32 = 1024;

// The A/B sizes follow what a LevitateOS 1.2 desktop system takes, measured on
// 2026-12-17 from the release (levitateos-3) on disk: the root image
// (`filesystem.erofs`, which `recstrap` copies) extracts to 2,545,626,940
// bytes in 29,559 entries (2,585,313,280 bytes in 4 KiB blocks); the default
// software set Recipe then installs (the five parts' 783 packages) takes
// 2,835,835,998 bytes in 117,555 files (3,061,276,672 in blocks). Together
// 5,385 MiB in blocks (an upper bound: a package the root image already holds
// would be counted twice). EmberOS (a server without a desktop) and AcornOS
// (musl) take less, so one number serves the three systems.

/// What a root takes when it is full after the install: the 5,385 MiB above
/// and the 16 MiB a LUKS2 header takes from an encrypted slot, with the 5 % of
/// the file system Recipe keeps free when it stages a change (divided by
/// 0.95), and what `mkfs.ext4` itself takes (inode tables and journal: 229 MiB
/// of an 8,192 MiB file system, measured on an image file):
/// (5,385 + 16) / 0.95 + 229 = 5,914 MiB, taken as 6,000.
pub const AB_INSTALLED_MB: u32 = 6000;
/// Each A/B root slot's default: twice what the install takes, so that
/// Recipe can stage the new version of every file of a system change beside
/// the old one (it adds up the changed files and refuses a change that does
/// not fit), rounded up to a whole GiB.
pub const DEFAULT_AB_ROOT_SIZE_MB: u32 = 12 * 1024;
/// The smallest A/B root slot: the install, 6,000 MiB, and room to stage the
/// replacement of about 40 % of its files (2,192 MiB).
pub const MIN_AB_ROOT_MB: u32 = 8 * 1024;
/// The default root size shrinks in steps of this many MiB on a small disk.
pub const AB_ROOT_STEP_MB: u32 = 256;

// The state partition (`/var`) holds Recipe's store and Ginux's state, the
// downloads and work of a system change, the logs. What a system-wide Recipe
// install needs there, in MiB:
//   2,458  the compiler image Recipe imports once into /var/lib/recipe/ginux:
//          the 1,289,104,384-byte layer kept, and its prepared base, the same
//          size again (an ext4 has no reflink copies)
//   2,048  the free space Recipe's watchdog keeps: it cancels a run when the
//          state's free space falls below max(2 GiB, 5 %)
//   3,072  one install's downloads, unpacked sources and work folder, or a
//          system update's downloads (the base 871 MiB and the five parts
//          about 800 MiB, compressed)
//     512  Recipe's records and history, the journal, other logs
// 8,090 in all, rounded up to 8 GiB; it was 4 GiB, which the compiler image
// and the watchdog floor alone fill.
pub const DEFAULT_AB_MIN_STATE_MB: u32 = 8 * 1024;
pub const DEFAULT_MUTABLE_MIN_ROOT_MB: u32 = 8 * 1024;
/// Room one slot's kernel and initramfs take on the EFI partition.
pub const SLOT_BOOT_FILES_MB: u64 = 128;
/// Room systemd-boot and its loader entries take on the EFI partition.
pub const BOOTLOADER_MB: u64 = 8;
/// The smallest EFI partition recpart formats: FAT32 on 4 KiB-sector disks needs 260 MiB.
pub const MIN_NEW_EFI_MB: u64 = 260;
/// The smallest swap partition or file.
pub const MIN_SWAP_MB: u64 = 64;

/// Free space the EFI partition needs for the mode's kernels and the boot loader.
pub fn efi_boot_files_mb(mode: InstallMode) -> u64 {
    let slots = match mode {
        InstallMode::Ab => 2,
        InstallMode::Mutable => 1,
    };
    slots * SLOT_BOOT_FILES_MB + BOOTLOADER_MB
}

pub fn policy_defaults(mode: InstallMode) -> ResolvedLayout {
    match mode {
        InstallMode::Ab => ResolvedLayout {
            mode,
            efi_size_mb: DEFAULT_EFI_SIZE_MB,
            root_size_mb: None,
            root_a_size_mb: Some(DEFAULT_AB_ROOT_SIZE_MB),
            root_b_size_mb: Some(DEFAULT_AB_ROOT_SIZE_MB),
            state_size_mb: None,
        },
        InstallMode::Mutable => ResolvedLayout {
            mode,
            efi_size_mb: DEFAULT_EFI_SIZE_MB,
            root_size_mb: None,
            root_a_size_mb: None,
            root_b_size_mb: None,
            state_size_mb: None,
        },
    }
}

pub fn resolve_layout_request(
    mode: InstallMode,
    request: &LayoutRequest,
    disk_mb: u64,
) -> Result<ResolvedLayout> {
    validate_request_fields(mode, request)?;
    let defaults = policy_defaults(mode);

    let mut resolved = defaults;
    if let Some(efi) = request.efi_size_mb {
        resolved.efi_size_mb = validate_efi(mode, efi)?;
    }

    match mode {
        InstallMode::Ab => {
            if let Some(root_a) = request.root_a_size_mb {
                resolved.root_a_size_mb = Some(validate_ab_root("root_a_size_mb", root_a)?);
            }
            if let Some(root_b) = request.root_b_size_mb {
                resolved.root_b_size_mb = Some(validate_ab_root("root_b_size_mb", root_b)?);
            }
            // Root B is a copy of root A and must be exactly its size (the root B
            // check in `slot` refuses anything else): one size given is both.
            match (request.root_a_size_mb, request.root_b_size_mb) {
                (Some(a), Some(b)) if a != b => {
                    return Err(RecpartError::new(
                        ErrorCode::PlanGeneration,
                        "policy",
                        "root A and root B are the same size: root B is a copy of root A".to_string(),
                        format!("root_a_size_mb={a} root_b_size_mb={b}"),
                        "Give both slots the same size (root_a_size_mb and root_b_size_mb), or give only one: the other takes it.".to_string(),
                    ));
                }
                (Some(_), None) => resolved.root_b_size_mb = resolved.root_a_size_mb,
                (None, Some(_)) => resolved.root_a_size_mb = resolved.root_b_size_mb,
                _ => {}
            }
            if let Some(state) = request.state_size_mb {
                let state = validate_positive("state_size_mb", state)?;
                if state < DEFAULT_AB_MIN_STATE_MB {
                    return Err(RecpartError::new(
                        ErrorCode::PlanGeneration,
                        "policy",
                        format!("state_size_mb is at least {}", DEFAULT_AB_MIN_STATE_MB),
                        format!("state_size_mb={state}"),
                        format!(
                            "Use --state-size-mb >= {} for ab mode: Recipe's store, the compiler image and the downloads of a system change live there.",
                            DEFAULT_AB_MIN_STATE_MB
                        ),
                    ));
                }
                resolved.state_size_mb = Some(state);
            }
            // No root size given: the default, shrunk to what the disk leaves
            // after the ESP and the state partition's minimum (or its size).
            if request.root_a_size_mb.is_none() && request.root_b_size_mb.is_none() {
                let state = resolved.state_size_mb.unwrap_or(DEFAULT_AB_MIN_STATE_MB);
                let root = ab_default_root_mb(disk_mb, resolved.efi_size_mb, state);
                resolved.root_a_size_mb = Some(root);
                resolved.root_b_size_mb = Some(root);
            }
        }
        InstallMode::Mutable => {
            if let Some(root) = request.root_size_mb {
                let root = validate_positive("root_size_mb", root)?;
                if root < DEFAULT_MUTABLE_MIN_ROOT_MB {
                    return Err(RecpartError::new(
                        ErrorCode::PlanGeneration,
                        "policy",
                        format!("root_size_mb is at least {}", DEFAULT_MUTABLE_MIN_ROOT_MB),
                        format!("root_size_mb={root}"),
                        format!(
                            "Use --root-size-mb >= {} for mutable mode.",
                            DEFAULT_MUTABLE_MIN_ROOT_MB
                        ),
                    ));
                }
                resolved.root_size_mb = Some(root);
            }
        }
    }

    Ok(resolved)
}

/// What each of the two A/B roots may be at most on a disk of `disk_mb` MiB
/// with an ESP of `efi_mb` and a state partition of `state_mb`.
pub fn ab_max_root_mb(disk_mb: u64, efi_mb: u32, state_mb: u32) -> u64 {
    disk_mb.saturating_sub(TABLE_ROOM_MB + u64::from(efi_mb) + u64::from(state_mb)) / 2
}

/// The root size each A/B slot gets when none is asked for: `DEFAULT_AB_ROOT_SIZE_MB`,
/// or on a disk too small for that the most the disk leaves (rounded down to
/// `AB_ROOT_STEP_MB`), never under `MIN_AB_ROOT_MB` (a disk that cannot give even
/// that is refused by the plan, which names what it needs).
pub fn ab_default_root_mb(disk_mb: u64, efi_mb: u32, state_mb: u32) -> u32 {
    let room = ab_max_root_mb(disk_mb, efi_mb, state_mb);
    let default = u64::from(DEFAULT_AB_ROOT_SIZE_MB);
    let step = u64::from(AB_ROOT_STEP_MB);
    let size = if room >= default { default } else { room / step * step };
    u32::try_from(size).unwrap_or(DEFAULT_AB_ROOT_SIZE_MB).max(MIN_AB_ROOT_MB)
}

/// The smallest size the partition that takes the remaining space may get:
/// the same minimum an explicit size must meet.
pub fn remaining_min_mb(mode: InstallMode) -> u32 {
    match mode {
        InstallMode::Ab => DEFAULT_AB_MIN_STATE_MB,
        InstallMode::Mutable => DEFAULT_MUTABLE_MIN_ROOT_MB,
    }
}

pub fn build_templates(layout: &ResolvedLayout) -> Vec<PartitionTemplate> {
    template_roles(layout.mode)
        .iter()
        .zip(1u8..)
        .map(|(&role, index)| PartitionTemplate {
            index,
            name: role.as_str().to_string(),
            filesystem: role.filesystem(),
            label: role.label().expect("template roles have labels").to_string(),
            gpt_type: Role::gpt_type(Some(role), role.filesystem()).to_string(),
            size_mb: match role {
                Role::Efi => Some(layout.efi_size_mb),
                Role::Root => layout.root_size_mb,
                Role::RootA => layout.root_a_size_mb,
                Role::RootB => layout.root_b_size_mb,
                Role::State => layout.state_size_mb,
                Role::Home | Role::Swap | Role::Other => None,
            },
            mountpoint: role.mountpoint().unwrap_or(NOT_MOUNTED).to_string(),
        })
        .collect()
}

fn validate_ab_root(field: &str, value: u32) -> Result<u32> {
    let value = validate_positive(field, value)?;
    if value < MIN_AB_ROOT_MB {
        return Err(RecpartError::new(
            ErrorCode::PlanGeneration,
            "policy",
            format!("{field} is at least {MIN_AB_ROOT_MB}"),
            format!("{field}={value}"),
            format!(
                "Use --{} >= {MIN_AB_ROOT_MB}: a root holds the installed system ({AB_INSTALLED_MB} MiB with the default software) and room for Recipe to stage a change.",
                field.replace('_', "-")
            ),
        ));
    }
    Ok(value)
}

/// The template formats its EFI partition, so it has the same minimum as a
/// new one in an explicit layout.
fn validate_efi(mode: InstallMode, value: u32) -> Result<u32> {
    let need = efi_boot_files_mb(mode);
    let min = need.max(MIN_NEW_EFI_MB);
    if u64::from(value) < min {
        return Err(RecpartError::new(
            ErrorCode::EfiUnsuitable,
            "policy",
            format!("a new EFI partition is at least {min} MiB ({need} MiB of kernels and boot loader for {mode})"),
            format!("efi_size_mb={value}"),
            format!("Use --efi-size-mb >= {min}, or leave it out."),
        ));
    }
    Ok(value)
}

fn validate_positive(field: &str, value: u32) -> Result<u32> {
    if value > 0 {
        return Ok(value);
    }

    Err(RecpartError::new(
        ErrorCode::PlanGeneration,
        "policy",
        format!("{field} is greater than 0"),
        format!("{field}={value}"),
        format!(
            "Provide a positive value for --{}.",
            field.replace('_', "-")
        ),
    ))
}

fn validate_request_fields(mode: InstallMode, request: &LayoutRequest) -> Result<()> {
    match mode {
        InstallMode::Ab => {
            if request.root_size_mb.is_some() {
                return Err(RecpartError::new(
                    ErrorCode::PlanGeneration,
                    "policy",
                    "mutable-only root_size_mb is not set for ab mode",
                    "root_size_mb provided with mode=ab".to_string(),
                    "Use --root-a-size-mb/--root-b-size-mb/--state-size-mb for ab mode.",
                ));
            }
        }
        InstallMode::Mutable => {
            let invalid = [
                ("root_a_size_mb", request.root_a_size_mb),
                ("root_b_size_mb", request.root_b_size_mb),
                ("state_size_mb", request.state_size_mb),
            ]
            .into_iter()
            .filter_map(|(k, v)| v.map(|_| k))
            .collect::<Vec<_>>();

            if !invalid.is_empty() {
                return Err(RecpartError::new(
                    ErrorCode::PlanGeneration,
                    "policy",
                    "ab-only fields are not set for mutable mode",
                    format!("invalid fields for mode=mutable: {}", invalid.join(", ")),
                    "Use only --efi-size-mb and --root-size-mb for mutable mode.",
                ));
            }
        }
    }

    Ok(())
}
