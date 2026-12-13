# Checking test phases and decorated functions

Use this optional experiment in a disposable, trusted Linux CI job on CPython
3.13 with pytest 8. It runs your project tests. It does not run from CodeFacts,
change the MCP catalog or install a plugin. Pick a few lines before the run.
From the root of the project, with the CodeFacts examples directory outside
that root, an example for Tenacity 9.1.2 is

```sh
python "$EXAMPLES/pytest_observe.py" "$OUT/observed.json" \
  tenacity/__init__.py:344 tenacity/asyncio/__init__.py:192 \
  -- -q tests/test_tenacity.py tests/test_asyncio.py
codefacts coverage --root . --report "$OUT/observed.json" --seal > "$OUT/seal"
```

Use a fresh report path and publish the digest through a trusted channel only
after success. Check out the same tree before reviewing it.

```sh
codefacts coverage --root . --report "$OUT/observed.json" \
  --expect "$(cat "$OUT/seal")" tenacity/__init__.py:344
```

* `contexts` are line events. Split on the last vertical bar for the pytest
  stage. Collection identifies the active collector, which may import another
  module. A shared fixture may run only on the first or last test. An empty
  label means no recorded stage. A point with no event is unmeasured.
* `observations.phase_counts` counts distinct labels per stage before filtering.
  `function_access` links a store instruction at the requested line to a later
  load on the same live Python function and attribute. The read site has its
  own path, line and scope. It never increases the set of covering tests.
  See the raw report if truncated (24 pairs per point, 6000 shared record bytes).
* These are instruction attempts. Failure, replacement through an unobserved
  write, deletion, and reads that make no assertion are possible. Check the
  source and run the tests before deciding on a change. The collector observes
  simple variables only, on the main thread in one interpreter. Dynamic access,
  chained receivers, rewritten bytecode, subprocesses, workers and parallel
  runs may be missed. Avoid concurrent profilers, xdist and custom importers.
* Monitoring, bytecode inspection, weak references and timing can affect tests.
  Compare with an uninstrumented run. Treat node IDs as private. A digest
  protects the selected source scope and report from later changes. It cannot
  verify the original job or account for unsealed dependencies and data.

Run `python "$EXAMPLES/test_pytest_observe.py"` for the isolated fixture.
