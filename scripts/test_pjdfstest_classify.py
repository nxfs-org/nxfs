#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""Unit tests for scripts/pjdfstest_classify.py."""
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import pjdfstest_classify as clf  # noqa: E402


class TestPjdfstestClassify(unittest.TestCase):
    def _run_tap(self, content, uid, filename="chmod.tap"):
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, filename), "w") as f:
                f.write(content)
            return clf.classify(d, uid=uid)

    def test_root_mode_reports_uid_switch_failure_and_cascades(self):
        tap = """\
/tmp/tests/chmod/05.t ..
1..5
ok 1
not ok 2 - tried '-u 65534 -g 65534 create d/f 0644', expected 0, got EACCES
not ok 3 - tried '-u 65534 -g 65534 chmod d/f 0642', expected 0, got EACCES
not ok 4 - tried 'stat d/f mode', expected 0642, got ENOENT
ok 5
Result: FAIL
"""
        res = self._run_tap(tap, uid=0)
        self.assertEqual(res["exit_code"], 1)
        self.assertEqual(res["sums"]["ok"], 2)
        self.assertEqual(res["sums"]["privilege"], 0)
        self.assertEqual(res["sums"]["other"], 1)
        self.assertEqual(res["sums"]["after"], 2)
        self.assertEqual(len(res["findings"]), 1)
        self.assertIn("-u 65534 -g 65534 create d/f 0644", res["findings"][0][2])

    def test_root_mode_never_excludes_chown_mknod_or_group_failures(self):
        tap = """\
/tmp/tests/chown/00.t ..
1..2
not ok 1 - tried 'chown f 65534 65533', expected 0, got EPERM
/tmp/tests/mknod/00.t ..
1..1
not ok 1 - tried 'mknod cdev b 1 3 0644', expected 0, got EACCES
/tmp/tests/granular/00.t ..
1..1
not ok 1 - not root
"""
        res = self._run_tap(tap, uid=0, filename="mixed.tap")
        self.assertEqual(res["exit_code"], 1)
        self.assertEqual(res["sums"]["privilege"], 0)
        self.assertEqual(res["sums"]["other"], 3)
        self.assertEqual(res["sums"]["after"], 0)

    def test_non_root_mode_preserves_privilege_exclusions_and_cascades(self):
        tap = """\
/tmp/tests/chmod/05.t ..
1..5
ok 1
not ok 2 - tried '-u 65534 -g 65534 create d/f 0644', expected 0, got EACCES
not ok 3 - tried '-u 65534 -g 65534 chmod d/f 0642', expected 0, got EACCES
not ok 4 - tried 'stat d/f mode', expected 0642, got ENOENT
ok 5
Result: FAIL
"""
        res = self._run_tap(tap, uid=1000)
        self.assertEqual(res["exit_code"], 0)
        self.assertEqual(res["sums"]["ok"], 2)
        self.assertEqual(res["sums"]["privilege"], 2)
        self.assertEqual(res["sums"]["after"], 1)
        self.assertEqual(res["sums"]["other"], 0)
        self.assertEqual(res["findings"], [])

    def test_non_root_mode_still_fails_on_unprivileged_primary_failure(self):
        tap = """\
/tmp/tests/open/00.t ..
1..3
ok 1
not ok 2 - tried 'open f O_CREAT,O_WRONLY 0644', expected 0, got EIO
not ok 3 - tried 'unlink f', expected 0, got ENOENT
Result: FAIL
"""
        res = self._run_tap(tap, uid=1000, filename="open.tap")
        self.assertEqual(res["exit_code"], 1)
        self.assertEqual(res["sums"]["ok"], 1)
        self.assertEqual(res["sums"]["privilege"], 0)
        self.assertEqual(res["sums"]["other"], 1)
        self.assertEqual(res["sums"]["after"], 1)

    def test_todo_trivial_dubious_and_hidden_fail_handling(self):
        tap = """\
/tmp/tests/chflags/00.t ..
1..1
ok 1
/tmp/tests/chown/00.t ..
1..3
ok 1
ok 2 # TODO expected pass
not ok 3 - tried 'chown d 0 0', expected 0555, got 06555 # TODO Linux behavior
Result: PASS
"""
        for uid in (0, 1000):
            res = self._run_tap(tap, uid=uid, filename="chown.tap")
            self.assertEqual(res["exit_code"], 0)
            self.assertEqual(res["sums"]["ok"], 3)
            self.assertEqual(res["sums"]["todo"], 1)
            self.assertEqual(res["trivial"]["chown"], 1)

        dubious_tap = """\
/tmp/tests/open/00.t ..
1..1
ok 1
Dubious, test returned 1 (wstat 256, 0x100)
Result: FAIL
"""
        self.assertEqual(self._run_tap(dubious_tap, uid=0)["exit_code"], 1)

        hidden_fail_tap = """\
/tmp/tests/open/00.t ..
1..1
ok 1
Result: FAIL
"""
        self.assertEqual(self._run_tap(hidden_fail_tap, uid=0)["exit_code"], 1)
        self.assertEqual(self._run_tap(hidden_fail_tap, uid=1000)["exit_code"], 1)


if __name__ == "__main__":
    unittest.main()
