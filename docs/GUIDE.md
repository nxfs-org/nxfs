# User guide

This guide covers NXFS on Linux. All commands that operate on image files have been run exactly as shown.
[`MOUNT.md`](MOUNT.md) and `nxfs help` describe all options.

> NXFS is alpha software. Keep a second copy of all data stored on it.

## 1. Installation

Requirements: Rust ([rustup.rs](https://rustup.rs)) and `fusermount3` (package `fuse3`).

```bash
cargo install nxfs --version 1.0.0-alpha --locked --features fuse
# or, in the source directory: cargo install --locked --path . --features fuse
nxfs version
```

Working with drives requires `sudo`, which does not search `~/.cargo/bin`. Install the program system-wide:

```bash
sudo install -m 755 ~/.cargo/bin/nxfs /usr/local/bin/
```

## 2. Creating a volume

A volume can be stored in a regular file. This is the recommended way to evaluate NXFS, because it requires no spare
drive and puts no existing data at risk.

```bash
nxfs mkfs disk.img 262144            # 262144 blocks of 4 KiB = 1 GiB
nxfs name disk.img photos            # optional volume name
```

For a drive or partition, the size must also be specified. `blockdev` reports it in bytes:

```bash
lsblk                                                    # identify the correct device
sudo nxfs mkfs /dev/sdX1 $(( $(sudo blockdev --getsize64 /dev/sdX1) / 4096 ))
```

Verify the device name carefully before running `mkfs`. The command stops if the device contains data and reports what
it found. `--force` overrides this check, and **all existing data on the device is lost.**

## 3. Mounting and unmounting

```bash
mkdir -p ~/nxfs
nxfs mount disk.img ~/nxfs           # runs in the foreground; use a second terminal
```

```bash
cp -r ~/Documents ~/nxfs/            # use it like any other directory
df -h ~/nxfs
fusermount3 -u ~/nxfs                # unmount
```

**Wait until the `nxfs mount` process has exited** before disconnecting the drive or shutting down. If it exits with an
error, some changes could not be saved.

Written data reaches the drive after about 5 seconds, or immediately when a program calls `fsync`. Changes made through
a memory map can take about 35 seconds unless the program calls `msync` or `fsync`. The `sync` command has *no* effect on
NXFS ([`MOUNT.md`](MOUNT.md) 1).

**Physical drives** are mounted with `sudo`. The root directory of a new volume belongs to root; change its owner once:

```bash
sudo mkdir -p /mnt/photos
sudo nxfs mount /dev/sdX1 /mnt/photos       # in a second terminal:
sudo chown "$USER" /mnt/photos
sudo umount /mnt/photos
```

Volumes mounted by root are accessible to all users, subject to the usual permissions. Volumes mounted by a regular user
are visible to that user only, unless `--allow-other` is given.

## 4. Snapshots

```bash
nxfs mount disk.img ~/nxfs                           # in a second terminal:
nxfs snapshot --mount ~/nxfs monday --read-only
nxfs subvols --mount ~/nxfs                          # list subvolumes with their IDs
nxfs delete-subvol --mount ~/nxfs monday
```

For an unmounted volume, specify the image instead: `nxfs snapshot disk.img monday --read-only`. The following examples
use this snapshot. IDs are never reused, so the numbers on your volume can differ.

**Restoring a file from a snapshot.** A mount exposes the default subvolume. To access a snapshot, make it the default
temporarily while the volume is unmounted:

```bash
nxfs subvols disk.img
#    256 default  parent 0
#    257 read-only  parent 256 monday
nxfs set-default disk.img 257
nxfs mount disk.img ~/nxfs           # second terminal: cp ~/nxfs/lost.txt ~/ ; fusermount3 -u ~/nxfs
nxfs set-default disk.img 256
```

**Rolling back permanently.** Create a writable snapshot *of the snapshot* and make it the default:

```bash
nxfs set-default disk.img 257
nxfs snapshot disk.img main          # prints the new ID, for example 258
nxfs set-default disk.img 258
nxfs delete-subvol disk.img 256      # remove the discarded state
```

## 5. Backups

A backup is a read-only snapshot replicated to another volume. Subsequent backups transfer only the changes.

```bash
nxfs mkfs backup.img 262144

nxfs snapshot disk.img day1 --read-only
nxfs send disk.img day1 | nxfs receive backup.img

nxfs snapshot disk.img day2 --read-only
nxfs send disk.img day2 --parent day1 | nxfs receive backup.img
```

- Keep `day1` on both volumes until `day2` has been received. It can then be deleted on both.
- To a file: `nxfs send disk.img day2 -o day2.nxfs`. From a file: `nxfs receive other.img -i day2.nxfs`.
- From a mounted volume: `nxfs send --mount ~/nxfs day2 …`.
- To another computer: `nxfs send disk.img day2 | ssh server nxfs receive /srv/backup.img`.

**Restoring from a backup.** If the original is lost, continue with the backup volume, using the same procedure as for a
permanent rollback:

```bash
nxfs subvols backup.img              # in this example, day2 has the ID 258
nxfs set-default backup.img 258
nxfs snapshot backup.img main        # creates ID 259
nxfs set-default backup.img 259
```

## 6. Pools

```bash
nxfs mkfs a.img,b.img 262144 --profile mirror2                 # two copies of all data
nxfs mkfs r1.img,r2.img,r3.img,r4.img 262144 --profile raidz1  # tolerates one drive failure
nxfs mount a.img,b.img ~/nxfs
```

| Profile | Drives | Tolerated failures | Usable capacity |
|---|---|---|---|
| `mirror2` | 2 or more | 1 | 1/2 |
| `mirror3` | 3 or more | 2 | 1/3 |
| `raidz1` | 3 or more | 1 | all but one drive |
| `raidz2` | 4 or more | 2 | all but two drives |

A new pool requires drives or partitions of equal size. Larger drives can be added later.

**Regular scrubbing.** `scrub` reads all copies and repairs damaged ones. `fsck` alone verifies only one valid copy of
each block.

```bash
nxfs scrub a.img,b.img
# scrub: 18 blocks, 36 copies, 1 bad, 1 healed, 0 unrecoverable, 0 unverifiable mismatches
```

**Replacing a failed drive.** The mount output and `members` show its member number:

```bash
nxfs members a.img
# member 1: missing, 262144 blocks, device 5525e632-…, not here
nxfs replace a.img 1 new.img 262144
nxfs mount a.img,new.img ~/nxfs
```

The pool remains readable in the meantime. A two-way mirror with one remaining drive accepts new data only when mounted
with `-o degraded`. If the old drive is still partly functional, include it in the command:
`nxfs replace a.img,b.img 1 new.img 262144`.

**Adding capacity:** `nxfs add a.img,new.img c.img 262144`, with the pool unmounted. Plan drive purchases accordingly:
**existing data is not redistributed,** and new data requires free space on as many drives at once as the profile uses.

| Change to a full two-way mirror | Additional capacity |
|---|---|
| one additional drive of the same size | **none** |
| two additional drives | yes |
| both drives replaced by larger ones, one after the other (`replace`) | yes |
| one *larger* drive added, one old drive removed and added again with `--force` | yes |

RAID-Z behaves similarly: in tests, a full three-drive `raidz1` gained little capacity from one additional drive of the
same size, and the full capacity from three. Add drives before the pool is full. `nxfs statfs` reports the available
space.

**Removing a drive:** `nxfs remove a.img,new.img,c.img 0`, with the pool unmounted. Its data is first moved to the
remaining members.

**"the pool was used in parts, separately"**: this message appears when members of a pool were modified independently of
each other, so that each contains changes that the other lacks. In rare cases, a loose cable combined with power
failures can have the same effect. NXFS mounts neither part until one has been selected. First inspect each part on its
own; this does not modify the volume:

```bash
nxfs mount a.img ~/nxfs -o ro,degraded    # inspect, unmount, then repeat with b.img
```

Copy any required data from the part that will be discarded. Then continue with the other part:

```bash
nxfs mount a.img,b.img ~/nxfs -o part=b.img
```

Changes that exist only on `a.img` are then **permanently discarded**, and the member is rebuilt from `b.img`.

## 7. Troubleshooting

```bash
nxfs fsck disk.img                   # read-only
# CORRUPT: block 97: checksum mismatch
# note: damaged file: /docs/CONTROL.md (subvolume 256, 1 block)
```

A program that accesses a damaged block reports "Input/output error" or "Invalid or incomplete multibyte or wide
character". In both cases the damage was detected, and no incorrect data was returned.

1. **Run `fsck` first.** It does not modify the volume and lists the affected files.
2. **Check the drive for read errors** in `dmesg`. If there are any, copy the drive to a healthy one first (`ddrescue`)
   and work on the copy.
3. **If only files are damaged,** delete them and restore them from a backup. If a snapshot also contains the damaged
   block, `fsck` continues to report it until that snapshot is deleted.
4. **If the damage is more extensive,** run `nxfs repair disk.img`. It corrects only what can be determined with
   certainty, and reports which option would allow further repairs.
5. **As a last resort,** `nxfs repair disk.img --salvage` recovers all readable data and prints a `LOST:` line for
   everything else. Run it on a copy of the image.

If a volume can only be mounted read-only, `nxfs mount` and `nxfs statfs` report the reason.

## 8. Growing a volume

```bash
nxfs grow disk.img 524288            # image file: grow to 2 GiB
sudo nxfs grow /dev/sdX1             # enlarged partition: use all available space
```

## 9. Encrypted subvolumes (for testing only)

```bash
nxfs crypt create disk.img vault --passphrase      # displays a recovery key; store it safely
nxfs mount disk.img ~/nxfs --unlock vault --passphrase    # in a second terminal: fusermount3 -u ~/nxfs
nxfs fsck disk.img --unlock vault --passphrase
```

In scripts, use `--passphrase-fd N` instead of `--passphrase`, and `--recovery-key-out FILE` to store the recovery key.
If both the passphrase and the recovery key are lost, the data cannot be recovered. [`MOUNT.md`](MOUNT.md) 6 lists the
limitations.

## 10. Evaluating NXFS with your own data

Practical use is the most valuable form of testing. [`TESTING.md`](TESTING.md) 5 describes a procedure that does not put
your data at risk, and lists the information to include in a report.
