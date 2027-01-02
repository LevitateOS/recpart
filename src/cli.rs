use crate::error::{ErrorCode, RecpartError, Result};
use crate::exec::execute_plan;
use crate::inspect::{inspect_disk, load_inventory, MIB};
use crate::manual::build_manual_plan;
use crate::plan::build_confirmed_plan;
use crate::preflight::list_disk_inventory;
use crate::types::{
    ApplyOptions, DiskSignature, InspectResult, InstallMode, LayoutRequest, ManualLayout,
    PartitionPlan, PLAN_SCHEMA_VERSION,
};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "recpart")]
#[command(version)]
#[command(about = "Inspect disks, preview partition changes, and prepare an installation target")]
#[command(after_help = "Start here:\n  recpart list-disks\n  recpart inspect --disk /dev/sda\n  recpart plan --disk /dev/sda --mode ab\n  recpart apply --disk /dev/sda --mode ab --dry-run\n\nplan and --dry-run leave the disk unchanged. The default layout replaces all\npartitions; --layout supplies a custom layout. Read the plan before applying.\nRun 'recpart <command> --help' for options; add --json for scripts.")]
pub struct Cli {
    /// Emit machine-readable JSON (errors too, on stderr)
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Enumerate candidate target disks (loop devices are left out; --all lists them).
    ListDisks(ListDisksArgs),
    /// Show a disk's partition table, partitions (filesystem, used space,
    /// mounts) and free gaps.
    Inspect(InspectArgs),
    /// Preview partition changes without changing the disk.
    Plan(PlanArgs),
    /// Partition, format and mount the target (requires --confirm DESTROY).
    #[command(after_help = "Preview first:\n  recpart apply --disk /dev/sda --mode ab --dry-run\n\nTo bind apply to a reviewed plan:\n  recpart plan --disk /dev/sda --mode ab --json > plan.json\n  recpart apply --disk /dev/sda --mode ab --expect plan.json --confirm DESTROY\n\nUse the same disk, mode, sizes and --layout for both commands. DESTROY authorizes\nthe changes listed in the plan, including deletion and formatting.")]
    Apply(ApplyArgs),
}

#[derive(Debug, Clone, Parser)]
pub struct ListDisksArgs {
    /// List every whole disk lsblk reports, loop and zram devices included
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Clone, Parser)]
pub struct InspectArgs {
    /// Disk block device (for example /dev/sda)
    #[arg(long)]
    pub disk: PathBuf,

    /// Show a recorded `inspect --json` document of that disk instead of
    /// reading it (free gaps and resize bounds are recomputed).
    #[arg(long, value_name = "FILE")]
    pub inventory: Option<PathBuf>,
}

#[derive(Debug, Clone, Parser)]
pub struct PlanArgs {
    /// Target disk block device (for example /dev/sda)
    #[arg(long)]
    pub disk: PathBuf,

    /// Install mode
    #[arg(long, value_enum, default_value_t = InstallMode::Ab)]
    pub mode: InstallMode,

    #[command(flatten)]
    pub layout: LayoutRequest,

    /// An explicit layout (JSON: keep, delete, create, resize and format
    /// actions with roles) in place of the mode's template; `-` reads stdin.
    #[arg(
        long = "layout",
        value_name = "FILE",
        // clap groups a flattened struct's flags under the struct's name.
        conflicts_with = "LayoutRequest"
    )]
    pub layout_file: Option<PathBuf>,

    /// Plan against a recorded `inspect --json` document instead of reading
    /// the disk (plan and dry-run only).
    #[arg(long, value_name = "FILE")]
    pub inventory: Option<PathBuf>,

    #[command(flatten)]
    pub encrypt: EncryptArgs,
}

/// Disk encryption (LUKS2): every Linux partition but the ESP becomes one
/// LUKS2 container, opened at boot after one passphrase. Without `--encrypt`
/// the install is plain, exactly as before.
#[derive(Debug, Clone, Parser)]
pub struct EncryptArgs {
    /// Encrypt the installed partitions (LUKS2): A/B encrypts root A, root
    /// B and /var; mutable encrypts the one root.
    #[arg(long)]
    pub encrypt: bool,

    /// Read the passphrase from FILE (its first line) instead of asking on
    /// the terminal. The passphrase never appears on a command line or in
    /// JSON; this file is the only way to pass one without a terminal.
    #[arg(long, value_name = "FILE", requires = "encrypt")]
    pub passphrase_file: Option<PathBuf>,

    /// Accept a passphrase shorter than 8 characters (an empty one is still
    /// refused: cryptsetup cannot unlock with it at the boot prompt).
    #[arg(long)]
    pub short_passphrase: bool,
}

#[derive(Debug, Clone, Parser)]
pub struct ApplyArgs {
    #[command(flatten)]
    pub plan: PlanArgs,

    /// Mount root used for target topology
    #[arg(long, default_value = crate::policy::DEFAULT_MOUNT_ROOT)]
    pub mount_root: PathBuf,

    /// Plan and print commands without touching disk state.
    #[arg(long)]
    pub dry_run: bool,

    /// Destructive apply confirmation token
    #[arg(long, help = format!("Destructive apply confirmation token (must be {})", crate::types::CONFIRM_TOKEN))]
    pub confirm: Option<String>,

    /// The plan the user confirmed (what `plan --json` printed for the same
    /// arguments): apply refuses (E023) unless the disk gives that exact plan
    /// again, so a swapped or changed disk is never written. New encrypted
    /// partitions take their GUIDs from it. Frontends must pass it; scripts
    /// may omit it.
    #[arg(long, value_name = "FILE")]
    pub expect: Option<PathBuf>,
}

/// recpart's JSON output; every value it prints is plain data.
pub fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).expect("recpart output types serialize to JSON")
}

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::ListDisks(args) => run_list_disks(args.all, cli.json),
        Commands::Inspect(args) => run_inspect(args, cli.json),
        Commands::Plan(args) => run_plan(args, cli.json),
        Commands::Apply(args) => run_apply(args, cli.json),
    }
}

fn run_list_disks(all: bool, json: bool) -> Result<()> {
    let inventory = list_disk_inventory(all)?;

    if json {
        println!("{}", to_json(&inventory));
    } else {
        println!("recpart candidate disks");
        if inventory.disks.is_empty() {
            println!("  No candidate disks found. Check that the target disk is connected and visible to lsblk.");
            if !all {
                println!("  Loop devices are left out; recpart list-disks --all lists them too.");
            }
        }
        for disk in &inventory.disks {
            println!("  {}", disk.target.path.display());
            println!(
                "    size: {} ({} bytes; sectors: logical {} / physical {})",
                human_size(disk.target.size_bytes), disk.target.size_bytes, disk.target.logical_sector_bytes, disk.target.physical_sector_bytes
            );
            println!(
                "    model: {} | transport: {} | read-only: {}",
                disk.model,
                disk.transport,
                if disk.read_only { "yes" } else { "no" }
            );
            println!("    serial: {} | removable: {}", disk.serial, if disk.removable { "yes" } else { "no" });
            if disk.install_medium {
                println!("    installer medium (in use, cannot be the target)");
            }
        }
        if !inventory.disks.is_empty() {
            println!("\nNext: recpart inspect --disk <DEVICE> to check a disk's existing partitions.");
        }
    }

    Ok(())
}

fn human_size(bytes: u64) -> String {
    for (unit, scale) in [("TiB", 1u64 << 40), ("GiB", 1u64 << 30), ("MiB", 1u64 << 20), ("KiB", 1u64 << 10)] {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} bytes")
}

fn run_inspect(args: InspectArgs, json: bool) -> Result<()> {
    let inventory = inventory_of(&args.disk, args.inventory.as_deref())?;
    if json {
        println!("{}", to_json(&inventory));
        return Ok(());
    }
    let mib = |bytes: u64| bytes / MIB;
    println!(
        "{}: {} MiB, {:?} table{}",
        inventory.disk.target.path.display(),
        mib(inventory.disk.target.size_bytes),
        inventory.table,
        inventory.table_id.as_deref().map(|id| format!(" {id}")).unwrap_or_default()
    );
    println!("  NUM DEVICE           START (MiB)       SIZE (MiB)  FS     LABEL        USED       MOUNTS");
    if inventory.partitions.is_empty() {
        println!("  No partitions found.");
    }
    for part in &inventory.partitions {
        println!(
            "  {:>3} {:<16} start {:>8} MiB  size {:>8} MiB  {:<6} {:<12} used {:<10} {}",
            part.number,
            part.device,
            mib(part.start_bytes),
            mib(part.size_bytes),
            part.filesystem.as_deref().unwrap_or("-"),
            printable(part.fs_label.as_deref().or(part.label.as_deref()).unwrap_or("-")),
            part.used_bytes.map(|u| format!("{} MiB", u.div_ceil(MIB))).unwrap_or("?".into()),
            printable(&part.mountpoints.join(","))
        );
    }
    for gap in &inventory.free {
        println!(
            "      free             start {:>8} MiB  size {:>8} MiB",
            mib(gap.start_bytes),
            mib(gap.size_bytes)
        );
    }
    if !inventory.signatures.is_empty() {
        println!("  on the whole disk: {}", describe_signatures(&inventory.signatures));
    }
    Ok(())
}

/// `text` from the disk (a name, a label, a mount path) with its control
/// characters escaped, so it stays on its line of the listing.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { c.escape_default().to_string() } else { c.to_string() })
        .collect()
}

fn describe_signatures(signatures: &[DiskSignature]) -> String {
    signatures
        .iter()
        .map(|s| {
            let label = s.label.as_deref().map(|l| format!(" {l:?}")).unwrap_or_default();
            format!("{}{label} at byte {:#x}", s.kind, s.offset_bytes)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn run_plan(args: PlanArgs, json: bool) -> Result<()> {
    let plan = plan_for(&args, None)?;

    if json {
        println!("{}", to_json(&plan));
    } else {
        println!("recpart plan");
        println!("  Preview only: no changes made.");
        println!("  mode: {}", plan.mode);
        if let Some(encryption) = &plan.encryption {
            let roles = encryption
                .roles
                .iter()
                .map(|r| r.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            println!("  encryption: luks2 ({roles})");
        }
        println!("  disk: {}", plan.disk.path.display());
        println!("  size: {} ({} bytes)", human_size(plan.disk.size_bytes), plan.disk.size_bytes);
        println!("  serial: {}", plan.disk_serial);
        if plan.wipes_disk {
            println!("\nWARNING: applying this plan replaces the partition table and erases all existing partitions on {}.", plan.disk.path.display());
        }
        println!("\nPartitions:");
        for change in &plan.summary {
            println!(
                "  {:>3} {:<16} {:<9} {}",
                change.number,
                change.device,
                format!("{:?}", change.change).to_lowercase(),
                change
                    .role
                    .map(|r| format!("{} {}", r.as_str(), change.mountpoint.as_deref().unwrap_or("")))
                    .unwrap_or_default()
            );
            let state = |s: &crate::types::PartitionState| format!("{}, {}", human_size(s.size_bytes), s.filesystem.as_deref().unwrap_or("no filesystem"));
            println!("      {} -> {}", change.before.as_ref().map(state).unwrap_or_else(|| "absent".into()), change.after.as_ref().map(state).unwrap_or_else(|| "absent".into()));
        }
        if let Some(file) = &plan.swap_file {
            println!("  swap file {} ({} MiB)", file.path, file.size_mb);
        }
        if !plan.erased_signatures.is_empty() {
            println!("\nErased from the whole disk: {}", describe_signatures(&plan.erased_signatures));
        }
        println!("\nGenerated sfdisk script:\n");
        print!("{}", plan.sfdisk_script);
        println!("\nNext: use 'recpart apply' with the same options and --dry-run to preview commands.");
    }

    Ok(())
}

fn invalid_layout(path: &std::path::Path, observed: String) -> RecpartError {
    RecpartError::new(
        ErrorCode::InvalidLayout,
        "layout",
        format!("'{}' is a recpart layout (JSON)", path.display()),
        observed,
        "See the layout format in recpart's README.",
    )
}

const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;

fn read_bounded_json(path: &std::path::Path) -> std::result::Result<String, String> {
    use std::io::Read as _;
    let mut text = String::new();
    let reader: Box<dyn std::io::Read> = if path.as_os_str() == "-" {
        Box::new(std::io::stdin())
    } else {
        Box::new(std::fs::File::open(path).map_err(|e| e.to_string())?)
    };
    reader
        .take(MAX_JSON_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > MAX_JSON_BYTES {
        return Err(format!("exceeds maximum JSON size of {MAX_JSON_BYTES} bytes"));
    }
    Ok(text)
}

fn read_layout(path: &std::path::Path) -> Result<ManualLayout> {
    let text = read_bounded_json(path).map_err(|err| invalid_layout(path, err))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|err| invalid_layout(path, err.to_string()))?;
    let actions = value.get("actions").and_then(|a| a.as_array());
    for (index, action) in actions.into_iter().flatten().enumerate() {
        let (Some(name), Some(fields)) = (
            action.get("action").and_then(|a| a.as_str()),
            action.as_object(),
        ) else {
            continue;
        };
        let Some(allowed) = crate::types::LayoutAction::fields(name) else {
            continue;
        };
        if let Some(unknown) = fields.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(invalid_layout(
                path,
                format!("actions[{index}] ({name}) has unknown field `{unknown}`; it takes {}", allowed.join(", ")),
            ));
        }
    }
    serde_json::from_value(value).map_err(|err| invalid_layout(path, err.to_string()))
}

fn inventory_of(disk: &std::path::Path, recorded: Option<&std::path::Path>) -> Result<InspectResult> {
    let Some(path) = recorded else {
        return inspect_disk(disk);
    };
    let inventory = load_inventory(path)?;
    if inventory.disk.target.path != disk {
        return Err(RecpartError::new(
            ErrorCode::InvalidInventory,
            "inspect",
            format!("the inventory describes {}", disk.display()),
            format!("'{}' describes {}", path.display(), inventory.disk.target.path.display()),
            "Pass the --disk the inventory was recorded for.",
        ));
    }
    Ok(inventory)
}

/// The GUIDs `expected` assigns to new encrypted partitions, by partition
/// number. Only well-formed GUIDs that occur once, and on no partition of the
/// disk, are taken; a partition left without one gets a new GUID, so the
/// comparison with `expected` then fails.
fn confirmed_guids(expected: &serde_json::Value, inventory: &InspectResult) -> BTreeMap<u32, String> {
    let well_formed = |guid: &str| {
        guid.len() == 36
            && guid.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
    };
    let rows: Vec<(u32, &str)> = expected["summary"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["change"] == "created" && row["encrypted"] == true)
        .filter_map(|row| Some((u32::try_from(row["number"].as_u64()?).ok()?, row["part_uuid"].as_str()?)))
        .filter(|(_, guid)| well_formed(guid))
        .collect();
    rows.iter()
        .filter(|(_, guid)| {
            rows.iter().filter(|(_, other)| other.eq_ignore_ascii_case(guid)).count() == 1
                && !inventory
                    .partitions
                    .iter()
                    .any(|p| p.part_uuid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(guid)))
        })
        .map(|(number, guid)| (*number, guid.to_string()))
        .collect()
}

/// The plan the arguments give for the disk as it is now; `expected` is the
/// plan `apply --expect` was given.
fn plan_for(args: &PlanArgs, expected: Option<&serde_json::Value>) -> Result<crate::types::PartitionPlan> {
    let inventory = inventory_of(&args.disk, args.inventory.as_deref())?;
    // A passphrase file is checked now, so `plan` refuses a bad one before
    // anything is reviewed; `plan` never asks on the terminal.
    if let Some(path) = &args.encrypt.passphrase_file {
        let passphrase = crate::passphrase::read_from_file(path)?;
        crate::passphrase::validate(&passphrase, args.encrypt.short_passphrase)?;
    }
    let guids = expected.map(|plan| confirmed_guids(plan, &inventory)).unwrap_or_default();
    match &args.layout_file {
        Some(path) => build_manual_plan(&inventory, args.mode, read_layout(path)?, &args.encrypt, &guids),
        None => build_confirmed_plan(&inventory, args.mode, args.layout.clone(), &args.encrypt, &guids),
    }
}

/// The plan fields that identify the disk, then those that come from apply's
/// arguments alone, then the summary of the disk's partitions: a mismatch is
/// reported at the first of these (then any other field) that differs.
const IDENTITY_FIELDS: &[&str] = &["disk_serial", "disk", "table_id", "erased_signatures"];
const ARGUMENT_FIELDS: &[&str] = &["mode", "layout_request", "manual_layout", "encryption"];

/// The `apply --expect` file: a plan document of this schema version.
fn read_expected_plan(path: &std::path::Path) -> Result<serde_json::Value> {
    let invalid = |observed: String| {
        RecpartError::new(
            ErrorCode::InvalidExpectedPlan,
            "apply",
            format!("'{}' is a recpart plan document (`plan --json`)", path.display()),
            observed,
            "Pass the file 'recpart plan ... --json' printed for this disk and arguments.",
        )
    };
    let text = read_bounded_json(path).map_err(invalid)?;
    let expected: serde_json::Value = serde_json::from_str(&text).map_err(|err| invalid(err.to_string()))?;
    if !expected.is_object() {
        return Err(invalid("the JSON is not an object".to_string()));
    }
    match expected.get("schema_version").and_then(|v| v.as_u64()) {
        Some(version) if version == u64::from(PLAN_SCHEMA_VERSION) => {}
        other => {
            return Err(invalid(format!(
                "schema_version {}, expected {PLAN_SCHEMA_VERSION}",
                other.map(|v| v.to_string()).unwrap_or_else(|| "missing".to_string())
            )))
        }
    }
    Ok(expected)
}

/// `apply --expect`: the plan built from the disk now is the one the user
/// confirmed, compared as JSON values (whitespace and key order aside).
fn check_expected_plan(plan: &PartitionPlan, expected: &serde_json::Value, path: &std::path::Path) -> Result<()> {
    let expected = expected.as_object().expect("read_expected_plan returns an object");
    let fresh = serde_json::to_value(plan).expect("recpart output types serialize to JSON");
    let fresh = fresh.as_object().expect("a plan serializes to a JSON object");

    let first: Vec<&str> = [IDENTITY_FIELDS, ARGUMENT_FIELDS, &["summary"]].concat();
    let mut fields = first.clone();
    let mut rest: Vec<&str> = fresh
        .keys()
        .chain(expected.keys())
        .map(String::as_str)
        .filter(|k| !first.contains(k))
        .collect();
    rest.sort_unstable();
    rest.dedup();
    fields.extend(rest);
    let Some(field) = fields.into_iter().find(|f| fresh.get(*f) != expected.get(*f)) else {
        return Ok(());
    };

    let now = fresh.get(field);
    let then = expected.get(field);
    let shown = |v: Option<&serde_json::Value>| match v {
        None | Some(serde_json::Value::Null) => "none".to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let disk_value = |v: Option<&serde_json::Value>, key: &str| shown(v.and_then(|d| d.get(key)));
    let observed = match field {
        "disk_serial" => format!(
            "the disk's serial is {}, the confirmed plan is for serial {}",
            shown(now),
            shown(then)
        ),
        "disk" => {
            let key = ["path", "size_bytes", "logical_sector_bytes", "physical_sector_bytes"]
                .into_iter()
                .find(|k| now.and_then(|d| d.get(*k)) != then.and_then(|d| d.get(*k)))
                .unwrap_or("size_bytes");
            format!(
                "the disk's {key} is {}, the confirmed plan has {}",
                disk_value(now, key),
                disk_value(then, key)
            )
        }
        "table_id" => format!(
            "the disk's partition table id is {}, the confirmed plan is for table {}",
            shown(now),
            shown(then)
        ),
        "erased_signatures" => "the signatures on the whole disk differ from the confirmed plan's".to_string(),
        "summary" => "the disk's partitions differ from the confirmed plan's summary".to_string(),
        other => {
            let scalar = |v: Option<&serde_json::Value>| !matches!(v, Some(serde_json::Value::Object(_) | serde_json::Value::Array(_)));
            if scalar(now) && scalar(then) {
                format!("the plan's {other} is {}, the confirmed plan's is {}", shown(now), shown(then))
            } else {
                format!("the plan's {other} differs from the confirmed plan's")
            }
        }
    };
    let remediation = if ARGUMENT_FIELDS.contains(&field) {
        "Pass apply the --mode, sizes, --layout and --encrypt the confirmed plan was made with, or confirm a new plan."
    } else {
        "The disk changed since this plan was made, or the plan was made without root, which sees less of some disks: inspect it again as root and confirm a new plan."
    };
    Err(RecpartError::new(
        ErrorCode::DiskChanged,
        "apply",
        format!(
            "{} still gives the plan confirmed in '{}'",
            plan.disk.path.display(),
            path.display()
        ),
        observed,
        remediation,
    ))
}

fn run_apply(args: ApplyArgs, json: bool) -> Result<()> {
    if args.plan.inventory.is_some() && !args.dry_run {
        return Err(RecpartError::new(
            ErrorCode::InvalidInventory,
            "apply",
            "a recorded inventory is only planned and dry-run",
            "--inventory without --dry-run",
            "Drop --inventory so apply reads the disk itself, or add --dry-run.",
        ));
    }
    // Read before planning: planning takes the encrypted partitions' GUIDs from it.
    let expected = args.expect.as_deref().map(read_expected_plan).transpose()?;
    let plan = plan_for(&args.plan, expected.as_ref())?;
    if let (Some(expected), Some(path)) = (&expected, &args.expect) {
        check_expected_plan(&plan, expected, path)?;
    }

    let result = execute_plan(
        &plan,
        &ApplyOptions {
            dry_run: args.dry_run,
            skip_disk_checks: args.plan.inventory.is_some(),
            confirm_token: args.confirm,
            mount_root: args.mount_root,
            json,
        },
        &args.plan.encrypt,
    )?;

    if json {
        println!("{}", to_json(&result));
    } else {
        println!("recpart apply");
        println!("  mode: {}", result.mode);
        println!("  disk: {}", result.disk.path.display());
        println!("  dry-run: {}", result.dry_run);
        if plan.encryption.is_some() {
            let roles = plan
                .encryption
                .as_ref()
                .map(|e| {
                    e.roles
                        .iter()
                        .map(|r| r.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            println!("  encryption: luks2 ({roles})");
        }
        if result.dry_run {
            println!("  Preview only: no changes made; the install target below is not mounted by this run.");
        } else {
            println!("  Partition changes completed and target filesystems mounted.");
        }
        println!("\nSteps:");
        for step in &result.steps {
            println!("  [{}] {}", step.phase, step.command);
        }
        if result.disk_checks_skipped {
            println!("\nPlanned from a recorded inventory: the live-disk checks did not run.");
        }
        if !result.warnings.is_empty() {
            println!("\nApply would refuse this disk:");
            for warning in &result.warnings {
                println!("  {warning}");
            }
        }

        println!("\nInstall target: {}", result.handoff.install_target);
        for mount in &result.handoff.mount_map {
            println!("  {} <- {}", mount.path, mount.device);
        }
        if let Some(encryption) = &result.encryption {
            use crate::passphrase::show_recovery_key;
            let shown = show_recovery_key(encryption.recovery_key.as_bytes());
            println!("\n+----------------------------------------------------------------------+");
            println!("| Recovery key (type the letters without the spaces at the boot prompt): |");
            println!("|   {shown}   |");
            println!("+----------------------------------------------------------------------+");
            println!("Write this recovery key down now and keep it away from the computer. It opens the disk if the passphrase is lost. It is not stored anywhere.");
            if let Some(key_file) = &encryption.key_file {
                println!("Disk key for 'recab init --disk-key': {key_file}");
            }
        }
    }

    Ok(())
}
