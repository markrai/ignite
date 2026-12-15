import unittest

import package_private as pp

PRODUCTION = pp.CUSTOMER_HOST.read_text(encoding="utf-8")
# The pre-FT.5B.3 customer script: the production script without its two reader options.
LEGACY = PRODUCTION.replace("  --experimental-display-monitor \\\n", "", 1).replace(
    "--confirm-write --reader-display-library ", "--confirm-write ", 1
)


class PrivateHostScriptTest(unittest.TestCase):
    def test_production_script_enables_the_reader_and_is_used_unchanged(self):
        host, child = PRODUCTION.split(" -- \\\n", 1)
        self.assertIn("--experimental-display-monitor", host)
        self.assertNotIn("--reader-display-library", host)
        self.assertIn("--reader-display-library", child)
        self.assertIs(pp.private_host_script(PRODUCTION), PRODUCTION)

    def test_legacy_script_gets_only_the_reader_opt_ins(self):
        self.assertNotIn("--experimental-display-monitor", LEGACY)
        self.assertNotIn("--reader-display-library", LEGACY)
        private = pp.private_host_script(LEGACY)
        added = [line for line in private.splitlines() if line not in LEGACY.splitlines()]
        removed = [line for line in LEGACY.splitlines() if line not in private.splitlines()]
        self.assertEqual(
            added,
            [
                "# PRIVATE DEVELOPER READER BUILD: not a customer release.",
                "  --experimental-display-monitor \\",
                "  --confirm-write --reader-display-library --data-dir /mnt/us/scribe-data \\",
            ],
        )
        self.assertEqual(removed, ["  --confirm-write --data-dir /mnt/us/scribe-data \\"])
        host, child = private.split(" -- \\\n", 1)
        self.assertIn("--experimental-display-monitor", host)
        self.assertIn("--reader-display-library", child)
        for token in (
            "--sync-dir /mnt/us/scribe-app/state/sync",
            "--device-dir /mnt/us/scribe-app/state/device",
        ):
            self.assertIn(token, child)

    def test_shape_change_or_partial_options_fail_closed(self):
        with self.assertRaises(SystemExit):
            pp.private_host_script("#!/bin/sh\nexec something\n")
        partial = LEGACY.replace(
            "--confirm-write ", "--confirm-write --reader-display-library ", 1
        )
        with self.assertRaises(SystemExit):
            pp.private_host_script(partial)


if __name__ == "__main__":
    unittest.main()
