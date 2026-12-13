"""Run in a disposable Python 3.13 pytest environment, see pytest_observe.md."""
from pathlib import Path
import json
import os
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("pytest_observe.py").resolve()
MODULE = """def a(): pass
def b(): pass
def hit(): return 1
a.flag = True
b.flag = True
a.alias = True
a.another = True
"""

TEST = """import pytest
from app import a as receiver, b, hit
import app
@pytest.fixture
def res():
    hit()
    yield
    hit()
def test_one(res):
    assert hit()
    assert receiver.flag
    assert app.b.flag
    receiver.alias = False
    assert not receiver.alias
    del receiver.another
    try:
        receiver.another
    except AttributeError:
        pass
def test_two():
    assert b.flag
def test_no_extra_read():
    class Trap(dict):
        def get(self, name, default=None):
            raise AssertionError("unexpected .get()")
    exec(compile("def check(): return f.flag\\nassert check()", __file__, "exec"), Trap(f=b))
"""


class TestObserver(unittest.TestCase):
    def test_phases_and_direct_receivers(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root / "app.py").write_text(MODULE)
            (root / "test_a.py").write_text(TEST)
            out = root / "observed.json"
            env = dict(os.environ, PYTEST_DISABLE_PLUGIN_AUTOLOAD="1")
            cmd = [sys.executable, str(SCRIPT), str(out)]
            cmd.extend(f"app.py:{n}" for n in range(3, 8))
            cmd.extend(["--", "-q", "-p", "no:cacheprovider", "test_a.py"])
            subprocess.run(cmd, check=True, cwd=d, env=env)
            row = json.loads(out.read_text())["files"]["app.py"]
            self.assertEqual(row["contexts"]["3"],
                             ["test_a.py::test_one|" + p for p in ("call", "setup", "teardown")] + ["test_a.py|collect"])
            links = row["function_access"]
            self.assertEqual(set(links), {"4", "5"})
            for n, name in [("4", "one"), ("5", "two")]:
                self.assertEqual(len(links[n]), 1)
                self.assertEqual(links[n][0]["store"], "test_a.py|collect")
                self.assertEqual(links[n][0]["load"], f"test_a.py::test_{name}|call")


if __name__ == "__main__":
    unittest.main()
