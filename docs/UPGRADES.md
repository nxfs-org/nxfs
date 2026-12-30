# Upgrades and volume compatibility

**Volumes created with `v1.0.0-alpha` remain usable with every later version. Upgrading NXFS never requires
reformatting a volume or copying its data.** This document is intended for users;
[`v1/COMPATIBILITY.md`](v1/COMPATIBILITY.md) contains the exact rules.

There is one exception: encrypted subvolumes are provided for testing. Later versions will open them, but if the planned
independent review finds a weakness, it may become necessary to copy their files into a new subvolume.

## 1. Installing a new version

1. Unmount the volume and wait until `nxfs mount` has exited.
2. Install the new `nxfs`.
3. Mount the volume as before.

The volume is not converted and remains unchanged until a new feature is enabled. Until then it is also possible
to return to the previous version of `nxfs`.

## 2. New features

There are two categories:

| | Required action | Examples |
|---|---|---|
| **Available for existing volumes** | none, or a single command: `nxfs upgrade IMG FEATURE` | Zstandard, quotas, an intent log for faster `fsync` |
| **New volumes only** | create a new volume and copy the data with `nxfs send`, or continue to use the existing volume | 16 KiB tree nodes |

Features in the second category change the structure of the whole volume. They will remain rare and always optional.
Performance improvements, better repair and bug fixes do not require a feature and apply to every volume.

(`v1.0.0-alpha` has no optional features to enable yet; its `nxfs upgrade` supports only `--drop-unused`.)

## 3. Using a newer volume with an older version

If a new feature has been enabled and the volume is then opened by an older `nxfs`, the result depends on the feature:

| Feature type | Result |
|---|---|
| Not relevant to the older version | the volume works normally |
| Unsafe to modify without support for it | the volume is mounted read-only |
| Unreadable without support for it | the volume is not mounted, and the message names the missing feature |

An older version never damages a newer volume and never reports it as corrupt because of an unknown feature.

- `nxfs features IMG` lists the features that a volume requires and whether the installed version supports them. This also
  works for features of later versions.
- `nxfs upgrade IMG --drop-unused` removes features that are no longer in use, so that older versions
  can mount the volume again.

## 4. Changing drives or computers

| Change | Procedure |
|---|---|
| Larger drive | copy the whole drive (`dd`, `ddrescue`), then run `nxfs grow IMG`. Never use the copy and the original at the same time; `nxfs new-id IMG` assigns a new identity to a copy |
| Smaller drive | create a new volume and copy the data with `nxfs send` |
| Drive in a pool | `nxfs replace`, `add` and `remove` |
| Different computer architecture | connect the drive; the format is identical on x86, ARM and all other architectures |

## 5. How compatibility is ensured

- Elements that can never change (the label, the first bytes of each commit and each node, and all assigned numbers) are
  defined in the format specification. A test compares the numbers with a locked registry.
- Everything else is extensible: each volume records the features that it uses, and every structure defines how a version
  must treat parts that it does not recognise.
- The test suite creates volumes with features, items and trees that do not exist yet. The current version must either
  reject them correctly, or work with them while preserving the unknown parts.

This guarantee covers the format. It does not replace backups: keep a second copy of all data.
