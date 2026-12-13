"""Opt-in, targeted pytest observations for CodeFacts. Use only in trusted CI."""
import ast
import dis
import json
import os
from pathlib import Path
import sys
import threading
import types
import weakref

import pytest


class Observer:
    def __init__(self, root, targets):
        if sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 13):
            raise RuntimeError("requires CPython 3.13")
        self.prefix = str(Path(root).resolve()) + os.sep
        self.targets = set(targets)
        self.names = set()
        self.paths = set()
        for path, line in self.targets:
            p = Path(root, path)
            if not (p.suffix == ".py" and str(p.resolve()) == self.prefix + path):
                raise ValueError("expected a canonical relative .py path")
            self.paths.add(path)
        for path in self.paths:
            text = Path(root, path).read_bytes()
            for node in ast.walk(ast.parse(text, filename=path)):
                if isinstance(node, ast.Attribute) and isinstance(node.ctx, ast.Store):
                    if (path, node.lineno) in self.targets:
                        self.names.add(node.attr)
        self.main = threading.get_ident()
        self.phase = ""
        self.lines = {}
        self.links = set()
        self.seen = {}
        self.codes = {}
        self.tool = sys.monitoring.PROFILER_ID

    def _phase(self, scope, phase):
        old = self.phase
        self.phase = scope + "|" + phase
        try:
            yield
        finally:
            self.phase = old

    @pytest.hookimpl(hookwrapper=True, tryfirst=True)
    def pytest_make_collect_report(self, collector):
        yield from self._phase(collector.nodeid, "collect")

    @pytest.hookimpl(hookwrapper=True, tryfirst=True)
    def pytest_runtest_setup(self, item):
        yield from self._phase(item.nodeid, "setup")

    @pytest.hookimpl(hookwrapper=True, tryfirst=True)
    def pytest_runtest_call(self, item):
        yield from self._phase(item.nodeid, "call")

    @pytest.hookimpl(hookwrapper=True, tryfirst=True)
    def pytest_runtest_teardown(self, item):
        yield from self._phase(item.nodeid, "teardown")

    def _line(self, code, line):
        if threading.get_ident() != self.main:
            return
        key = self.codes[id(code)][1], line
        if key in self.targets:
            self.lines.setdefault(key, set()).add(self.phase)
        else:
            return sys.monitoring.DISABLE

    def _instruction(self, code, offset):
        if threading.get_ident() != self.main:
            return
        _, path, sites = self.codes[id(code)]
        if offset not in sites:
            # Disable only offsets with no structural match. At a matching
            # offset the next receiver or pytest scope may be different.
            return sys.monitoring.DISABLE
        op, name, line, load, variable = sites[offset]
        frame = sys._getframe(1)
        if frame.f_code is not code:
            raise RuntimeError("unexpected monitoring frame")
        if load == "LOAD_GLOBAL":
            if type(frame.f_globals) is not dict:
                return
            obj = frame.f_globals.get(variable)
        elif load == "LOAD_NAME" and type(frame.f_locals) is not dict:
            return
        else:
            obj = frame.f_locals.get(variable)
        if type(obj) is not types.FunctionType:
            return
        key = id(obj), name
        if op != "LOAD_ATTR":
            self.seen.pop(key, None)
            if op == "STORE_ATTR" and (path, line) in self.targets:
                self.seen[key] = weakref.ref(obj), (path, line, name, self.phase)
        elif key in self.seen:
            ref, origin = self.seen[key]
            if ref() is obj:
                self.links.add(origin + (path, line, self.phase))

    def _start(self, code, offset):
        # Code objects can be structurally equal. Local events belong to an
        # individual object, so retain it for the lifetime of the monitor.
        if id(code) in self.codes:
            return
        if not code.co_filename.startswith(self.prefix):
            return sys.monitoring.DISABLE
        path = code.co_filename[len(self.prefix):]
        if not path.endswith(".py") or ".." in Path(path).parts:
            return sys.monitoring.DISABLE
        events = sys.monitoring.events
        flags = events.LINE if path in self.paths else 0
        sites = {}
        if self.names.intersection(code.co_names):
            ops = list(dis.get_instructions(code))
            for prev, ins in zip(ops, ops[1:]):
                if ins.opname not in ("LOAD_ATTR", "STORE_ATTR", "DELETE_ATTR"):
                    continue
                if ins.argval not in self.names or ins.is_jump_target:
                    continue
                var = prev.argval
                if prev.opname == "LOAD_FAST_LOAD_FAST" and isinstance(var, tuple):
                    var = var[-1]
                elif prev.opname not in ("LOAD_GLOBAL", "LOAD_FAST", "LOAD_DEREF", "LOAD_NAME"):
                    continue
                line = ins.positions.lineno
                if line:
                    sites[ins.offset] = ins.opname, ins.argval, line, prev.opname, var
        self.codes[id(code)] = code, path, sites
        if sites:
            flags |= events.INSTRUCTION
        if flags:
            sys.monitoring.set_local_events(self.tool, code, flags)
            return
        return sys.monitoring.DISABLE

    def __enter__(self):
        m = sys.monitoring
        m.use_tool_id(self.tool, "codefacts-observe")
        try:
            m.register_callback(self.tool, m.events.LINE, self._line)
            m.register_callback(self.tool, m.events.INSTRUCTION, self._instruction)
            m.register_callback(self.tool, m.events.PY_START, self._start)
            m.set_events(self.tool, m.events.PY_START)
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *exc):
        m = sys.monitoring
        m.set_events(self.tool, 0)
        for code, _, _ in self.codes.values():
            m.set_local_events(self.tool, code, 0)
        for ev in (m.events.LINE, m.events.INSTRUCTION, m.events.PY_START):
            m.register_callback(self.tool, ev, None)
        m.free_tool_id(self.tool)
        self.codes.clear()
        self.seen.clear()

    def report(self):
        # Only line events. Neither statement coverage nor inferred test hits.
        files = {}
        for (path, line), labels in sorted(self.lines.items()):
            row = files.setdefault(path, dict(executed_lines=[], missing_lines=[],
                                              contexts={}, function_access={}))
            row["contexts"][str(line)] = sorted(labels)
        for path, line, name, before, dest, n, after in sorted(self.links):
            if (path, line) in self.lines:
                rows = files[path]["function_access"].setdefault(str(line), [])
                rows.append(dict(attribute=name, store=before, path=dest, line=n, load=after))
        return dict(meta=dict(show_contexts=True, codefacts_observer=1), files=files)


def main(argv):
    if "--" not in argv or argv.index("--") < 2:
        raise SystemExit("pytest_observe.py OUTPUT FILE.py:LINE [...] -- [pytest options]")
    out, *locations = argv[:argv.index("--")]
    targets = []
    for loc in locations:
        path, n = loc.rsplit(":", 1)
        targets.append((path, int(n)))
    if Path(out).exists():
        raise SystemExit("choose a new output file")
    with Observer(Path.cwd(), targets) as observer:
        status = pytest.main(argv[argv.index("--") + 1:], plugins=[observer])
    if status == 0:
        with open(out, "x", encoding="utf-8") as f:
            json.dump(observer.report(), f, sort_keys=True)
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
