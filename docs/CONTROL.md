# Control socket protocol

`nxfs mount` listens on a Unix socket through which the subvolumes of a mounted volume can be listed,
snapshotted, sent and deleted. `nxfs … --mount DIR` is the client. This document is intended for developers of
other clients. The protocol can change until version 1.0.0.

## Location

`$XDG_RUNTIME_DIR/nxfs/<id>.sock`, or `/run/nxfs/<id>.sock` for root if the variable is not set. `<id>` is the
SipHash-2-4 of the canonical path of the mount point with the key `NXFSCTL1-MNTID00`, written as 16 hexadecimal
digits. If the default path cannot be used, the mount continues without a socket and reports this.
`-o control=PATH` selects a different path; if that cannot be used, the mount fails. `-o nocontrol` disables the
socket. The socket is removed on unmount.

## Access control

The directory has mode 0700 and the socket mode 0600. The directory is rejected if it is a symbolic
link, belongs to a different user, or is writable by its group or by others. The daemon verifies the identity of
each client (`SO_PEERCRED`) and accepts only its own user and root.

## Requests and responses

Each connection carries one request. All integers are little-endian.

**Request:** the 9 bytes `NXFSCTL1\n`, `argc: u32` (1 to 16), then for each argument `len: u32` (at most
4096) followed by the bytes in UTF-8.

| Arguments | Notes |
|---|---|
| `subvols` | |
| `snapshot <name> [--read-only]` | snapshots the mounted subvolume. On a writable volume, requests the kernel to write back its cached pages, and commits before responding. If this fails or takes longer than two minutes, no snapshot is created. Returns `EROFS` if the volume itself is mounted read-only. |
| `delete-subvol <name or number>` | returns `EBUSY` if currently mounted or pinned by an active `send`, `EINVAL` if default, `ENOENT` if missing or already being deleted, and `EROFS` if the volume itself is mounted read-only. |
| `send <snapshot> [--parent <snapshot>] [--lz4]` | snapshots are specified by name or number |

**Response,** except for `send`: `errno: u32` (0 on success), `len: u32` (at most 1 MiB), followed by the text. A
subvolume list that exceeds this limit returns `E2BIG`.

**Response to `send`:** chunks of `len: u32` (at most 16 MiB) followed by the bytes; then `0: u32`; then a response as
above. If an error occurs during transmission, the chunks end and the response contains the error number. The data
received up to that point is not a complete stream.

A `send` operation locks the volume only while it produces a chunk of about 4 MiB, never while it waits for the
client. Its snapshots cannot be deleted during the transfer (`EBUSY`). At most two transfers can run at the same time.
Unmounting terminates them with `ENODEV`.

At most 16 connections are served at the same time; further ones receive `EBUSY`. A request must arrive within 10 seconds,
and a transfer ends if the client accepts no data for 120 seconds.
