import unittest

import package_private as pp


class PrivateHostScriptTest(unittest.TestCase):
    def test_only_reader_opt_ins_are_inserted(self):
        customer = pp.CUSTOMER_HOST.read_text(encoding="utf-8")
        private = pp.private_host_script(customer)
        added = [
            line for line in private.splitlines() if line not in customer.splitlines()
        ]
        removed = [
            line for line in customer.splitlines() if line not in private.splitlines()
        ]
        self.assertEqual(
            added,
            [
                "# PRIVATE DEVELOPER READER BUILD: not a customer release.",
                "  --experimental-display-monitor \\",
                "  --confirm-write --reader-display-library --data-dir /mnt/us/scribe-data \\",
            ],
        )
        self.assertEqual(
            removed, ["  --confirm-write --data-dir /mnt/us/scribe-data \\"]
        )
        # Host options precede the child delimiter; the reader option follows it.
        host, child = private.split(" -- \\\n", 1)
        self.assertIn("--experimental-display-monitor", host)
        self.assertNotIn("--reader-display-library", host)
        self.assertIn("--reader-display-library", child)
        for token in (
            "--sync-dir /mnt/us/scribe-app/state/sync",
            "--device-dir /mnt/us/scribe-app/state/device",
        ):
            self.assertIn(token, child)

    def test_shape_change_or_existing_options_fail_closed(self):
        with self.assertRaises(SystemExit):
            pp.private_host_script("#!/bin/sh\nexec something\n")
        customer = pp.CUSTOMER_HOST.read_text(encoding="utf-8")
        with self.assertRaises(SystemExit):
            pp.private_host_script(pp.private_host_script(customer))

    def test_customer_script_is_not_modified(self):
        text = pp.CUSTOMER_HOST.read_text(encoding="utf-8")
        self.assertNotIn("reader", text)
        self.assertNotIn("--experimental-display-monitor", text)


if __name__ == "__main__":
    unittest.main()
