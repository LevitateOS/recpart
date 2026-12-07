//! Is a partition root B of this install? The structural part of the answer,
//! shared by `recsetup` (its plan shows it before anything runs) and `recab
//! init` (which adds the content check and stays the authority).
//!
//! Root B must be on root A's disk, have the GPT Linux filesystem type, and be
//! exactly root A's size: both recpart's template and manual layouts make the
//! two slots that way. Everything here only reads.

use crate::policy::{BASIC_DATA_TYPE, EFI_TYPE, LINUX_TYPE, SWAP_TYPE};
use crate::preflight::whole_disk_name;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SYS_BLOCK: &str = "/sys/class/block";

/// The override flag, on `recab init` and on `recsetup apply`.
pub const ERASE_FLAG: &str = "--slot-b-erase";

/// What blkid and sysfs say about one partition.
#[derive(Debug, Clone, Serialize)]
pub struct PartitionFacts {
    pub device: PathBuf,
    /// Lower-case; `None` when it has none (not a GPT partition) or it could not be read.
    pub partuuid: Option<String>,
    /// The whole disk it is on (`/dev/sda`); `None` when it is not a partition.
    pub disk: Option<PathBuf>,
    pub size_bytes: Option<u64>,
    /// The partition table's type for it, as blkid prints it (a GPT GUID, or `0x83` on MBR).
    pub gpt_type: Option<String>,
    /// The filesystem or other signature on it, by blkid name (`ext4`, `ntfs`, `crypto_LUKS`, `swap`).
    pub filesystem: Option<String>,
    pub label: Option<String>,
    /// False when blkid could not read the partition (not root, say): the type,
    /// filesystem and label are then unknown, not absent.
    pub probed: bool,
}

/// The structural check of one root B candidate against root A.
#[derive(Debug, Clone, Serialize)]
pub struct SlotCheck {
    pub slot_a: PartitionFacts,
    pub slot_b: PartitionFacts,
    /// Why root B is not root B of this install; empty when it passes.
    pub problems: Vec<String>,
    /// The partitions on root A's disk that pass the structural check (root A left out).
    pub candidates: Vec<PartitionFacts>,
    /// `problems` is empty.
    pub passed: bool,
}

/// The facts of `device`, read with sysfs and `blkid -p` (which reads the
/// device itself, not a cache).
pub fn partition_facts(device: &Path) -> PartitionFacts {
    let canonical = fs::canonicalize(device).unwrap_or_else(|_| device.to_path_buf());
    let name = canonical.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let entry = Path::new(SYS_BLOCK).join(&name);
    let is_partition = entry.join("partition").is_file();
    let disk = is_partition
        .then(|| whole_disk_name(&canonical))
        .flatten()
        .map(|disk| PathBuf::from("/dev").join(disk));
    let size_bytes = fs::read_to_string(entry.join("size"))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map(|sectors| sectors * 512);
    let (probed, tags) = blkid_probe(&canonical);
    let tag = |key: &str| tags.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    let gpt_type = tag("PART_ENTRY_TYPE").or_else(|| lsblk_value(&canonical, "PARTTYPE"));
    let partuuid = tag("PART_ENTRY_UUID")
        .or_else(|| lsblk_value(&canonical, "PARTUUID"))
        .or_else(|| target_root::partuuid(&canonical).ok().flatten())
        .map(|v| v.to_ascii_lowercase());
    PartitionFacts {
        device: device.to_path_buf(),
        partuuid,
        disk,
        size_bytes,
        gpt_type,
        filesystem: tag("TYPE"),
        label: tag("LABEL"),
        probed,
    }
}

/// `blkid -p -o export`: whether the device could be read, and its tags.
/// Exit 2 means it was read and holds no signature; the partition entry's
/// tags are still printed then.
fn blkid_probe(device: &Path) -> (bool, Vec<(String, String)>) {
    let Ok(output) = Command::new("blkid").args(["-p", "-o", "export"]).arg(device).output() else {
        return (false, Vec::new());
    };
    let code = output.status.code();
    if code != Some(0) && code != Some(2) {
        return (false, Vec::new());
    }
    let tags = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    (true, tags)
}

/// One lsblk column of a device (from udev's database), when lsblk has it.
fn lsblk_value(device: &Path, column: &str) -> Option<String> {
    let output = Command::new("lsblk").args(["-dno", column]).arg(device).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// The partitions of a whole disk, by kernel name, in sysfs order.
fn disk_partitions(disk: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(Path::new(SYS_BLOCK).join(disk)) else {
        return Vec::new();
    };
    let mut parts: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.path().join("partition").is_file())
        .map(|e| PathBuf::from("/dev").join(e.file_name()))
        .collect();
    parts.sort();
    parts
}

fn is_linux_type(gpt_type: &str) -> bool {
    gpt_type.eq_ignore_ascii_case(LINUX_TYPE)
}

/// What the structure says against root A; empty when `b` passes.
fn structural_problems(a: &PartitionFacts, b: &PartitionFacts) -> Vec<String> {
    let mut problems = Vec::new();
    match (&b.disk, &a.disk) {
        (None, _) => problems.push("it is not a partition".to_string()),
        (Some(b_disk), Some(a_disk)) if b_disk != a_disk => problems.push(format!(
            "it is on {}, root A is on {}",
            b_disk.display(),
            a_disk.display()
        )),
        _ => {}
    }
    match &b.gpt_type {
        Some(t) if !is_linux_type(t) => {
            problems.push(format!("its partition type is {}, not Linux filesystem", type_name(t)))
        }
        None if b.probed => problems.push("it has no GPT partition type (not a GPT partition)".to_string()),
        _ => {}
    }
    if let (Some(a_size), Some(b_size)) = (a.size_bytes, b.size_bytes) {
        if a_size != b_size {
            problems.push(format!(
                "it is {}, root A is {}; the two roots are the same size",
                human_size(b_size),
                human_size(a_size)
            ));
        }
    }
    if b.partuuid.is_none() && b.probed {
        problems.push("it has no PARTUUID, which root B's boot entry needs".to_string());
    }
    problems
}

/// The structural check of `b` as root B next to root A at `a`.
pub fn slot_b_structure(a: &Path, b: &Path) -> SlotCheck {
    let slot_a = partition_facts(a);
    let slot_b = partition_facts(b);
    let problems = structural_problems(&slot_a, &slot_b);
    let a_dev = fs::canonicalize(a).ok();
    let candidates = slot_a
        .disk
        .as_ref()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .map(|disk| {
            disk_partitions(&disk)
                .into_iter()
                .filter(|p| fs::canonicalize(p).ok() != a_dev)
                .map(|p| partition_facts(&p))
                .filter(|facts| structural_problems(&slot_a, facts).is_empty())
                .collect()
        })
        .unwrap_or_default();
    SlotCheck { passed: problems.is_empty(), slot_a, slot_b, problems, candidates }
}

/// A GPT type's common name, or the type itself.
pub fn type_name(gpt_type: &str) -> String {
    const NAMES: &[(&str, &str)] = &[
        (LINUX_TYPE, "Linux filesystem"),
        (EFI_TYPE, "EFI system partition"),
        (SWAP_TYPE, "Linux swap"),
        (BASIC_DATA_TYPE, "Microsoft basic data"),
        ("E3C9E316-0B5C-4DB8-817D-F92DF00215AE", "Microsoft reserved"),
        ("DE94BBA4-06D1-4D40-A16A-BFD50179D6AC", "Windows recovery"),
        ("CA7D7CCB-63ED-4C53-861C-1742536059CC", "Linux LUKS"),
        ("E6D6D379-F507-44C2-A23C-238F2A3DF928", "Linux LVM"),
        ("A19D880F-05FC-4D3B-A006-743F0F84911E", "Linux RAID"),
        ("21686148-6449-6E6F-744E-656564454649", "BIOS boot"),
    ];
    NAMES
        .iter()
        .find(|(guid, _)| guid.eq_ignore_ascii_case(gpt_type))
        .map(|(_, name)| name.to_string())
        .unwrap_or_else(|| gpt_type.to_string())
}

pub fn human_size(bytes: u64) -> String {
    for (unit, scale) in [("TiB", 1u64 << 40), ("GiB", 1u64 << 30), ("MiB", 1u64 << 20), ("KiB", 1u64 << 10)] {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} bytes")
}

/// What a partition holds, in words: "an ntfs filesystem labelled 'Data'",
/// "no filesystem", or "unknown (blkid could not read it)".
pub fn content_words(facts: &PartitionFacts) -> String {
    if !facts.probed {
        return "unknown contents (blkid could not read it; run as root)".to_string();
    }
    match (&facts.filesystem, &facts.label) {
        (None, _) => "no filesystem".to_string(),
        (Some(fs), Some(label)) => format!("{} labelled '{label}'", article(fs)),
        (Some(fs), None) => article(fs),
    }
}

fn article(fs: &str) -> String {
    let thing = match fs {
        "crypto_LUKS" => return "a LUKS container".to_string(),
        "swap" => return "a swap area".to_string(),
        "BitLocker" => return "a BitLocker volume".to_string(),
        other => format!("{other} filesystem"),
    };
    let vowel = thing.starts_with(['a', 'e', 'i', 'o', 'u', 'A', 'E', 'I', 'O', 'U']);
    format!("{} {thing}", if vowel { "an" } else { "a" })
}

/// One line about a partition: "/dev/sda3, label ROOT_B, 20.0 GiB, ext4".
pub fn short_line(facts: &PartitionFacts) -> String {
    let mut parts = vec![facts.device.display().to_string()];
    if let Some(label) = &facts.label {
        parts.push(format!("label {label}"));
    }
    if let Some(size) = facts.size_bytes {
        parts.push(human_size(size));
    }
    parts.push(match (&facts.filesystem, facts.probed) {
        (Some(fs), _) => fs.clone(),
        (None, true) => "empty".to_string(),
        (None, false) => "contents unknown".to_string(),
    });
    parts.join(", ")
}

/// The refusal for a root B that is not root B of this install: what it is,
/// why, where the right partition is, and the override. `reasons` are the
/// problems found (structural here; recab adds its content findings).
pub fn refusal_text(check: &SlotCheck, reasons: &[String]) -> String {
    let b = &check.slot_b;
    let mut head = format!("'{}'", b.device.display());
    let mut ids = Vec::new();
    if let Some(uuid) = &b.partuuid {
        ids.push(format!("PARTUUID {uuid}"));
    }
    if let Some(size) = b.size_bytes {
        ids.push(human_size(size));
    }
    if !ids.is_empty() {
        head.push_str(&format!(" ({})", ids.join(", ")));
    }
    let mut text = format!("{head} is not root B of this install:\n");
    for reason in reasons {
        text.push_str(&format!("  {reason}\n"));
    }
    text.push_str(&format!("  it holds {}\n", content_words(b)));
    text.push_str(
        "Root B is the empty partition recpart made next to root A; `recpart apply` and disk-plan report it",
    );
    match (&check.slot_a.disk, check.candidates.as_slice()) {
        (Some(disk), []) => text.push_str(&format!(
            " (no partition on {} has root A's type and size).\n",
            disk.display()
        )),
        (Some(disk), found) => text.push_str(&format!(
            " (on {}: {}).\n",
            disk.display(),
            found.iter().map(short_line).collect::<Vec<_>>().join("; ")
        )),
        (None, _) => text.push_str(".\n"),
    }
    match &b.partuuid {
        Some(uuid) => text.push_str(&format!(
            "To erase this partition anyway and use it as root B, pass\n  {ERASE_FLAG} {uuid}"
        )),
        None => text.push_str("It has no PARTUUID, so it cannot be used as root B: pick a partition of a GPT disk."),
    }
    text
}
