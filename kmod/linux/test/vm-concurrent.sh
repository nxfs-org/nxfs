# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade
#
# /listing.sh is added to the initrd by run-tests.sh
insmod /nxfs.ko && mkdir -p /mnt/n && mount -t nxfs -o ro /dev/vda /mnt/n || exit 1
for i in 1 2 3 4; do (/listing.sh /mnt/n | LC_ALL=C sort | md5sum > /tmp/c$i) & done
(for k in 1 2 3; do cat /mnt/n/bin/rand_10485760 /mnt/n/bin/compressible_3M /mnt/n/bin/sparse > /dev/null; echo 3 > /proc/sys/vm/drop_caches; done; echo readers-done) &
wait
cat /tmp/c1 /tmp/c2 /tmp/c3 /tmp/c4 | sed 's/^/conc /'
umount /mnt/n && rmmod nxfs && echo clean-exit
