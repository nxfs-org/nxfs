#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# listing.sh ROOT : one line per path (busybox and GNU compatible)
cd "$1" || exit 1
find . | sort | while IFS= read -r p; do
  m=$(stat -c '%f %s %h %u %g %Y %b %i' "$p")
  if [ -L "$p" ]; then x="L:$(readlink "$p")"
  elif [ -f "$p" ]; then x="F:$(sha256sum "$p" | cut -d' ' -f1)"
  else x="-"; fi
  echo "$p|$m|$x"
done
