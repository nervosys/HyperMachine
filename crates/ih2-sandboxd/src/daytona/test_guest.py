"""Run with python3 -B test_guest.py on Linux, without a sandbox daemon."""

import os
from pathlib import Path
import tempfile
import unittest

import interpreter
import symbols


class GuestTests(unittest.TestCase):
    def test_contexts(self):
        with tempfile.TemporaryDirectory() as tmp:
            interpreter.ROOT = Path(tmp)
            names = ["a" * 32, "b" * 32]
            for name in names:
                status, info = interpreter.dispatch("create", {"contextId": name})
                self.assertEqual((status, info["id"]), (200, name))
            try:
                def run(index, code, **env):
                    return interpreter.dispatch("execute", {
                        "contextId": names[index], "timeout": 5,
                        "code": code, "envs": env,
                    })[1]

                run(0, "import os\ndef read(): return os.getenv('IH_TEST_ENV')")
                self.assertEqual(run(0, "print(read())", IH_TEST_ENV="temporary")[0]["text"],
                                 "temporary\n")
                self.assertEqual(run(0, "print(read())")[0]["text"],
                                 str(os.getenv("IH_TEST_ENV")) + "\n")
                self.assertEqual(run(1, "read()")[0]["name"], "NameError")
                listed = interpreter.dispatch("list", {})[1]["contexts"]
                self.assertEqual({item["id"] for item in listed}, set(names))
            finally:
                for name in names:
                    interpreter.dispatch("delete", {"contextId": name})
                    os.wait()
            self.assertEqual(interpreter.dispatch("list", {})[1]["contexts"], [])

    def test_partial_document(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "partial.py"
            path.write_text("# class Fake\nclass Real:\n    def method(self): pass\nobj.\n")
            found = list(symbols.symbols(path, ""))
            self.assertEqual([item["name"] for item in found], ["Real", "method"])
            self.assertEqual(found[1]["location"]["range"]["start"],
                             {"line": 2, "character": 8})
            self.assertEqual(list(symbols.symbols(path, "rea")), found[:1])


if __name__ == "__main__":
    unittest.main()
