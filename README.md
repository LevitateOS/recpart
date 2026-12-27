# recpart

Prepare a disk for LevitateOS, EmberOS or AcornOS: see what is on it, preview every change, then partition, format and mount it.

`apply` writes nothing without `--confirm DESTROY`, and every change can be previewed first. recpart can take a whole disk, or keep what is there: it can shrink a Windows (NTFS) or ext4 partition and install next to it, reuse an existing EFI partition, and encrypt the new system with LUKS2.

It makes one of two layouts:

- `ab` (the default): two root partitions. The one you run is locked and changes go into the other one, so you can go back to the root you came from.
- `mutable`: one ordinary writable root.

recpart is on the live ISOs, so to install a system you do not need this repository. The live ISOs also have `disk-plan`, a guided screen that uses recpart; use one or the other.

## Use

Run these as root:

```sh
recpart list-disks
recpart inspect --disk /dev/sda
recpart plan --disk /dev/sda --mode ab
recpart apply --disk /dev/sda --mode ab --dry-run
```

These four change nothing. To write to the disk, save the plan you read and apply exactly that one:

```sh
recpart plan --disk /dev/sda --mode ab --json > plan.json
recpart apply --disk /dev/sda --mode ab --expect plan.json --confirm DESTROY
```

Without `--layout` this erases the whole disk. With `--expect`, `apply` refuses when the disk no longer gives the same plan. Afterwards the new system's partitions are mounted at `/mnt`, ready for [`recstrap`](https://github.com/LevitateOS/recstrap).

Every command takes `--json` for scripts and `--help` for its options.

## Requirements

- Linux on x86_64, and root for reading used space and for `apply`
- util-linux (`lsblk`, `sfdisk`, `wipefs`, `blkid`, `mount`, `swapon`, `mkswap`, `fallocate`), `udevadm`, e2fsprogs and dosfstools
- ntfs-3g's `ntfsresize` to resize a Windows partition, cryptsetup for `--encrypt`

## Building

recpart is built inside the LevitateOS repository, with the crates it shares (Linux x86_64, Rust 1.93 or newer):

```sh
git clone --recurse-submodules https://github.com/LevitateOS/LevitateOS.git
cd LevitateOS
cargo build --release -p recpart
```

The program is `target/release/recpart`.

## Non-Goals

- Choosing which root boots, or copying one root to the other (recab owns both).
- Booting: apply leaves a mounted target, not an installed system. The boot files and verification come later (`recsetup`, `recab`).
- Integrity policy enforcement (dm-verity, signature verification, measured boot).
- Full install automation (rootfs extraction, chroot config, service enablement).

## How It Works

`inspect --disk <disk>` reports what is on the disk: the table (GPT, MBR or
none), every partition (number, start, size, type GUID, name, filesystem,
filesystem label and UUID, used space, mounts, and the sizes recpart could
resize it to, or why it can't: XFS only grows, swap holds nothing to keep,
a mounted filesystem isn't resized) and the free gaps. recpart resizes ext2/3/4
and NTFS, unmounted. Used space of an unmounted filesystem needs root
(dumpe2fs, `fsck.fat -n`, `ntfsresize --info`).

`signatures` lists what is written on the whole disk itself, outside any
partition: a LUKS container, a filesystem or an LVM PV on the bare disk, which
shows as table `none` with no partitions. Each is
`{ "kind": "crypto_LUKS", "offset_bytes": 0, "uuid": "...", "label": null }`
(`kind` is wipefs's TYPE: `crypto_LUKS`, `btrfs`, `LVM2_member`, ...). They
come from `wipefs --no-act --json` (root); without it, from lsblk's FSTYPE of
the disk, with `offset_bytes` 0. The table's own signatures (`gpt`, `PMBR`,
`dos`) are not listed. A recorded document without the field reads as none.

`plan` builds the layout one of two ways:

- **A template** (`--mode ab|mutable`, sizes from `--efi-size-mb` and the
  like): the whole disk is erased and gets the mode's partitions. In `ab`
  mode EFI is 1 GiB, each root 12 GiB and `/var` (state) the rest, at least
  8 GiB: on a smaller disk the roots shrink (in steps of 256 MiB, never under
  8 GiB each), so the smallest disk is 25 GiB (25,602 MiB; "32 GB" on a box).
  `--efi-size-mb` is at least 260 MiB (264 in `ab` mode). `--root-a-size-mb`
  sets both roots (root B is a copy of root A, so it is the same size); a size
  that leaves `/var` under 8 GiB is refused with the most each root can be.
  The numbers and what each is measured from are in
  `src/policy.rs`.
- **An explicit layout** (`--layout <file>`, `-` for stdin): actions on the
  disk `inspect` reported. Partitions no action names stay untouched.

```json
{
  "table_id": "7D3B1C5E-2A4F-4E8B-9C61-0F2E8A4D5B10",
  "actions": [
    { "action": "keep", "partition": 1, "role": "efi" },
    { "action": "resize", "partition": 3, "size_mb": 102400 },
    { "action": "create", "role": "root_a", "size_mb": 20480 },
    { "action": "create", "role": "root_b", "size_mb": 20480 },
    { "action": "create", "role": "swap", "size_mb": 4096 },
    { "action": "create", "role": "state" }
  ]
}
```

  Actions: `keep`, `delete`, `create` (`size_mb`, or the rest of a gap
  without it; `start_mb` picks the gap, and partitions with one are placed
  before the others), `resize` (with its filesystem,
  keeping the start; without `size_mb` it grows into the gap after it) and
  `format` (`filesystem` `ext4`, `vfat` or `swap`, and `label`). `role` says
  what the installed system uses a partition for: `efi` (/boot), `root`,
  `root_a`, `root_b`, `state` (/var), `home`, `swap`, or `other` with a
  `mountpoint`. `new_table: true` replaces the table with an empty GPT one
  (a disk with no table gets one either way, but one holding `signatures`
  needs `new_table` said explicitly, E014);
  `table_id` makes the plan refuse a disk whose table changed; `swap_file`
  (`size_mb`, `location` `root` or `var`) adds a swap file. Sizes are MiB.
  The schema is `docs/frontend-handoff/schemas/layout.schema.json`.

  The layout is checked against the mode: `ab` needs one each of `efi`,
  `root_a`, `root_b` (the same size) and `state`; `mutable` needs `efi` and
  `root`. Roots and state are always formatted; the minimum sizes, mount
  points used twice, 4 KiB alignment, and the EFI partition (FAT, an EFI
  system partition, with room for the mode's kernels: 128 MiB per root plus
  8 MiB) are checked too. A kept EFI partition (dual boot) is mounted, not
  formatted. Resizes: ext4 (`e2fsck -f` + `resize2fs`, offline)
  and NTFS (`ntfsresize`, which refuses a hibernated or unclean
  Windows volume); a shrink keeps the used space plus 10% and 64 MiB.

Either way the plan holds the exact `sfdisk` script (an explicit layout's
writes every partition back with its own start, size, type, UUID, name and
attributes), the partitions the installed system uses, and `summary`: every
partition's change (`erased`, `created`, `resized`, `formatted`, `untouched`)
with its state before and after, for the confirm page. It names the disk it
was made for: `disk` (path, size, sector sizes), `disk_serial` and `table_id`
(`inspect`'s). When it erases the whole disk (`wipes_disk`: a template, or
`new_table`), `erased_signatures` lists the disk's `signatures` that go with
it, so the confirm page can say "a LUKS container on the whole disk is
erased"; otherwise it is empty. `apply` runs it:
shrink, write the table (after `wipefs -a` when the whole disk is erased),
grow, format, mount at `<mount-root>` (`/mnt` by default; the EFI partition with
`-o umask=0077`, so only root can read it, as recfstab then writes it), then `swapon` the swap
partitions and swap file so recfstab finds them; it reports a structured
handoff (install target, mounts, swaps, the devices of root A and root B). `apply --dry-run`
lists the steps and what apply would refuse.

Disk encryption (LUKS2): `plan` and `apply` take `--encrypt`, with the
passphrase from `--passphrase-file <file>` (its first line) or asked twice on
the terminal. The passphrase never appears on a command line or in JSON. An
encrypted install makes every Linux partition but the ESP one LUKS2
container: A/B encrypts root A, root B and `/var`; mutable encrypts the one
root. Each container opens at boot as `/dev/mapper/luks-<partuuid>` (the
mapping the install mounts); the GPT partition GUIDs are pinned in the plan,
so the mapping names are known before apply runs. The plan carries
`encryption: { "format": "luks2", "roles": [...] }` and each summary row
whether it `encrypted` is; `apply` reports the `recovery_key` (shown once, at
the end, and stored nowhere), the `key_file` kept for `recab init
--disk-key` (A/B only) and the `devices`. A passphrase shorter than 8
characters needs `--short-passphrase` (an empty one is always refused). A
manual layout with `--encrypt` refuses a `swap` partition (keep swap in a
`swap_file` inside the encrypted filesystem), a formatted `home` or `other`
partition (the initramfs opens only the root, `/var` and the other root) and,
in mutable mode, a `state` partition (only the root is encrypted there, so
`/var` stays on it). Without `--encrypt` the install is plain, exactly as before.
`apply` keeps its own copies of the key files in `/run/recpart`, readable by root alone and
named for the target disk, and deletes them when it ends; only the disk key of a finished
A/B install stays. A passphrase file that others can read, or that lies on a disk, is
reported in the result's `advice`; apply does not refuse for it.

SIGINT, SIGTERM and SIGHUP stop a real `apply` before its next step: it unmounts and closes
what it made, deletes the key files and ends with that step's error code.

`apply` plans again from the disk as it is now. `--expect <file>` ties it to
the plan the user confirmed: the file is what `plan --json` printed for the
same arguments, and before anything runs (dry run too) apply compares the new
plan with it as JSON values (whitespace and key order don't matter). Any
difference refuses with E023, naming the first that differs: the disk's
serial, path or size, its table id, its whole-disk signatures, the mode or
layout arguments, the partitions (`summary`), or another plan field. A file
that is not a plan document is E027. With `--encrypt`, the new partitions take
their GUIDs from that file (`part_uuid`, by partition number), since `plan`
assigns new random ones each run. `--expect` is optional for scripts, but
frontends must pass it: without it a disk swapped since the confirm page (a
USB stick plugged in, `/dev/sdb` now another disk) is what gets erased.

`--inventory <file>` plans and dry-runs against a saved `inspect --json` document instead of the disk, so you can try a layout without the disk or without root. The checks of the live disk are skipped and the dry run says so; a real `apply` refuses it.

## Integration Contract

- Input: selected disk + mode + optional layout request values (policy
  defaults apply when omitted), or an explicit layout.
- Output: mounted target topology + machine-readable summary (JSON Schemas in
  `docs/frontend-handoff/schemas/`, generated from `src/types.rs`).

## Error Codes

Every failure reports an `E0NN` code (also the exit status and the JSON `code`) and a remediation. The codes are defined once, in [`src/error.rs`](src/error.rs); E014 to E026 cover the explicit layout, resizes and swap; E023 also covers `apply --expect` finding a different plan, E027 is an unreadable `--expect` file, E028 a passphrase that is empty, cannot be typed at the boot prompt, is too short or cannot be read, and E029 a wrong command line.

## License

MIT OR Apache-2.0, at your choice: [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE).
