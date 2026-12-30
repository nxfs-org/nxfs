#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# build-fsx.sh XFSTESTS/ltp/fsx.c OUT : fsx as one static program for the
# initrd, without libaio and io_uring. global.h stands in for the header that
# xfstests' configure makes.
set -euo pipefail
src=$(realpath "$1"); out=$2; t=$(mktemp -d)
trap 'rm -r "${t:?}"' EXIT
cat > "$t/global.h" <<'H'
#define _GNU_SOURCE
#include <assert.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <getopt.h>
#include <linux/falloc.h>
#include <linux/fs.h>
#include <sys/ioctl.h>
#include <sys/param.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/types.h>
#include <unistd.h>
#define roundup_64(x, y)	roundup(x, y)
#define rounddown_64(x, y)	((x) - (x) % (y))
H
"${CC:-gcc}" -O2 -w -static -I"$t" -I"$(dirname "$src")/../src" -o "$out" "$src"
