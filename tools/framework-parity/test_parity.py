import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import parity


class ParityTests(unittest.TestCase):
    def test_regression_is_per_resource_even_if_total_is_constant(self) -> None:
        baseline = {"qb-core": "passed", "es_extended": "conflict preflight"}
        self.assertEqual(parity.regressions(baseline, baseline), set())
        swapped = {"qb-core": "conflict preflight", "es_extended": "passed"}
        self.assertEqual(parity.regressions(swapped, baseline), {"qb-core"})
        self.assertEqual(parity.regressions({"qb-core": "passed"}, baseline), {"es_extended"})
        for failure in ("timeout", "container error", "missing dependency"):
            self.assertEqual(parity.regressions(dict(baseline, es_extended=failure), baseline),
                             {"es_extended"})

    def test_inventory(self) -> None:
        names = [name for source in parity.sources() for name in source.names]
        self.assertEqual(set(names), set(parity.baseline()))
        self.assertEqual(len(names), 50)
        self.assertEqual(len(set(names)), 50)
        self.assertTrue({"es_extended", "qb-core", "qbx_core", "ox_lib"} <= set(names))

    def test_reject_short_pin_and_traversal(self) -> None:
        for line in ("org/repo abcdef0 repo", "org/repo " + "a"*40 + " ../repo"):
            with self.assertRaises(ValueError):
                parity.source(line)

    def test_requires_executable_lua(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp) / "demo"
            root.mkdir()
            (Path(tmp) / "outside.lua").write_text("print(1)")
            for script in ("", "empty.js", "missing.lua", "../outside.lua", "real.lua"):
                with self.subTest(script=script):
                    (root / "resource.toml").write_text(
                        '[resource]\nname="demo"\n[scripts]\nclient=["' + script + '"]')
                    (root / "real.lua").write_text("print(1)")
                    self.assertEqual(parity.has_lua(root), script == "real.lua")

    def test_positive_exit_evidence(self) -> None:
        ok = "PASS: 'demo' (0 test file(s), 20 ticks, loaded=[lib, demo], leaks=0/0)"
        parity.check_receipt("demo", ok)
        for receipt in ("", ok.replace("demo", "other"), ok.replace("20", "0"),
                        ok.replace("lib, demo", "lib"), ok.replace("0/0", "0/1"),
                        ok + "\nFAIL: runtime"):
            with self.assertRaises(ValueError):
                parity.check_receipt("demo", receipt)

    def test_docker_has_no_checkout_or_network(self) -> None:
        command = parity.boot_command(Path("/tmp/sample"), "demo")
        self.assertIn("--network=none", command)
        self.assertIn("--cap-drop=ALL", command)
        self.assertIn("--read-only", command)
        self.assertIn("--user=65534:65534", command)
        self.assertFalse(any(".git" in item or "TOKEN" in item for item in command))
        self.assertTrue(all(item.endswith(":ro") for item in command if ":/" in item))

    def test_converter_isolated_from_host(self) -> None:
        with patch.object(parity.os, "getuid", return_value=1001, create=True), patch.object(
            parity.os, "getgid", return_value=1001, create=True
        ):
            command = parity.import_command(Path("/tmp/sample/demo"))
        self.assertIn("--network=none", command)
        self.assertIn("--pull=never", command)
        self.assertIn("--read-only", command)
        self.assertIn("--user=1001:1001", command)
        self.assertIn(str(Path("/tmp/sample/demo").resolve()) + ":/import/demo:rw", command)
        self.assertEqual(command[-3:], ["/cli", "import-fivem", "/import/demo"])

    def test_continue_after_timeout_and_fail_closed(self) -> None:
        with patch.object(parity, "boot", side_effect=[
            subprocess.TimeoutExpired("test", 60), None
        ]):
            results = parity.run_boots(Path("/tmp"), ["bad", "good"])
        self.assertEqual(results, {"bad": "timeout", "good": "passed"})


if __name__ == "__main__":
    unittest.main()
