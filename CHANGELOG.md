# Changelog

## 0.5.0 — 2026-12-14

- Read multiple definitions with `codefacts defs` or MCP `explore.definition_names`.
  Use exact dotted names such as `Client.send` to filter same-named methods.
  Results show source ranges, alternatives and truncation within the byte budget.
- Find candidate calls by spelling with `sites`, inspect Python instance fields
  with `state`, and list or read test functions matching several terms with
  `tests`. These views are also available through `explore`. The default MCP
  tool list stays the same.
- Resolve supported Python overload families to their implementation. Review
  additional call sites, optional language-server references and conditional
  base-method matches in `impact`. Review sites never extend confirmed
  traversal or test selection. Use `--lsp off` to skip provider launches.
- Query recorded coverage.py contexts with the CLI-only `coverage` command.
  It checks the report and source snapshot against a previously saved digest.
- Rootless MCP servers now mark `repository_root` as required. Ambiguous
  symbol lookups suggest an exact ID when a file path cannot disambiguate.
- Extraction version 13 causes a one-time source reindex for existing stores
  on the first refresh. Old snapshot cursors expire after that refresh.

## 0.4.1 — 2026-11-15

- Store default indexes in `<repository_root>/.codefacts/index.sqlite` for CLI
  and MCP queries, and always exclude `.codefacts/` from source indexing.
  Preserve `--state` and `CODEFACTS_STATE_DIR` overrides; existing global
  indexes are left untouched. See README storage and migration guidance. (#43)

## 0.4.0 — 2026-11-05

- Query exploration groups admitted Rust methods by their exact impl source
  range and pools only those members' source shares, returning fitting impls
  once or an explicit bounded preview with the original method anchor.
- Rust impl methods expose optional `rust_impl.owner_ref` in symbol facts.
  Its response-local key selects one record in the root `rust_impl_owners`
  dictionary, containing the file, exact receiver and trait spellings and actual
  syntactically complete impl block's half-open range (1-based lines,
  0-based UTF-8 byte columns).
  File plus impl range identifies one syntactic block; these spellings do not
  resolve types or dispatch. Method definition ranges, qualified names and
  existing IDs are preserved, including same-line collision disambiguation.
  These dictionary keys are not symbol selectors. Extraction shares each owner
  in memory; SQLite stores each owner once outside the symbol graph.
- Extraction version 11 triggers one full source reindex to populate membership
  for existing databases. The successful refresh advances the generation and
  invalidates earlier snapshot cursors; failed refreshes retain prior facts
  and the pending rebuild marker atomically.
- Preserve tree-sitter row and UTF-8 byte-column coordinates for CRLF sources
  and parser spans ending on the final empty row. Exploration no longer
  panics on these ranges, including C preprocessor macros. (#38)
- Give Windows LSP process-tree cleanup a one-second budget so real Pyright
  descendants can terminate, and report taskkill startup, exit and timeout
  failures explicitly. (#39)

## 0.3.1 — 2026-10-23

- Preserve verified explicit source ranges when an `explore.reads` batch also
  contains unindexed inputs. Report unavailable input indexes and bounded
  details while retaining EOF notices, source order, existing containment
  deduplication and byte budgets. Invalid ranges, paths outside the repository
  and actual file-read failures remain explicit errors.
- Make the benchmark's silent outer-MCP job fixture deterministic with release
  gates and actual process-close events. Keep pending polls, incremental output,
  nonzero exits and cleanup checks without depending on fixed process delays.

## 0.3.0 — 2026-10-22

- Add optional semantic-reference providers for Python, Go, C/C++ and Bash,
  alongside Rust and JavaScript/TypeScript. Provider discovery, protocol support
  and actual reference results remain distinct; servers are user-installed.
- Handle read-only server requests, enforce bounded LSP sessions and frames,
  preserve UTF-16 positions and exact source-symbol selection, and clean up
  provider process trees on failure. Semantic references remain separate from
  the static graph. Prime a bounded, hash-verified indexed document set, wait for
  provider readiness where required, and verify returned indexed source ranges.
- Explain heuristic receiver/name candidates and expose bounded direct
  relationship witnesses for returned test-associated symbols. Test association
  is not execution or coverage; relationship confidence remains explicit.
- Return attributed single-line AST column previews in exploration when the
  original whole-line preview is empty and the complete column range fits its
  existing card share. Whole-line reads and multi-line previews retain their
  contracts and source budgets.
- Record the first invalid final source region's index, original parsed range
  fields, available line count and rejection reason in benchmark diagnostics,
  retaining invalid/null scoring and historical results.
- Keep the default three MCP tools and offline static workflows. These changes
  establish no new complete-runtime-graph, task-speed or performance claim.

## 0.2.3 — 2026-10-22

- When unrelated declarations at the start of a long line consume the source
  budget, `expand` and context search return the selected definition's first-line
  column fragment. Zero-based UTF-8 byte columns, omitted leading context and
  truncation remain explicit; ordinary line excerpts and byte budgets are unchanged.
- Relationship endpoints expose exact follow-up selectors, and qualified symbol
  labels retain usable selectors, including exact IDs for ambiguous methods.
- Exploration includes explicitly named non-local JavaScript/TypeScript variable
  owners, such as styled components and forwardRef definitions, without promoting
  unmentioned or function-local variables. Read failures identify the failed item,
  and mixed discovery/read arguments receive actionable recovery guidance.
- Filesystem traversal failures preserve existing indexed facts instead of
  treating unseen files as deleted. Parsing reuses immutable per-language queries
  while preserving independent extraction cursors and the fact contract.
- Development benchmark fixes preserve command exits, no-match search outcomes,
  process lifecycle evidence and provider/tool compatibility. These correctness
  changes establish no new cold-index, disk-use or agent task performance claim.
- The default MCP catalog remains `explore`, `impact` and `expand`; opt-in profiles
  and explicit machine formats retain their contracts.

## 0.2.2 — 2026-10-16

- MCP queries default to readable Markdown, matching direct CLI queries.
  Consumers needing JSON or `structuredContent` must request `format: "compact"`
  or `format: "full"`; those explicit machine formats retain their contracts.
- Default text removes source fingerprints, repeated symbol endpoints and
  routine metadata. Source verification, freshness, relationship uncertainty,
  precise locations, graph cutoffs and section continuations remain available.
- Exploration prints each candidate locator once and returns complete small
  definitions when they fit, using the remaining budget for useful source.
  Partial previews and source omissions remain explicit.
- Qualified method and heading labels retain an accepted selector; ambiguous
  symbols retain exact IDs for follow-up queries. Implementation and measured
  response bytes are recorded in the
  [output validation](docs/OUTPUT-DESIGN-VALIDATION-2026-10-16.md).

## 0.2.1 — 2026-10-16

- Restore static type-use references in Go, Rust, Java, C and C++ by fixing
  their per-match query capture contract. Real type uses retain source
  locations and enclosing owners; declaration names do not create references.
  Ambiguous types and external short names without indexed identity remain
  unresolved instead of selecting an arbitrary namesake.
  The extraction version advances to 10, so existing indexes make one full
  source pass to replace incomplete facts even when source files are unchanged.
- Default `explore` text reports partial-index omissions by reason, including
  too-large, unreadable, parse-failed and extract-failed files, within the
  existing response byte budget. Unchanged files are not omissions.
- Partial indexes return to incremental refresh after the forced extraction
  pass. Unchanged valid files are reused while omitted files are retried.
  Unverifiable old-version facts are removed atomically before completing a
  migration, so a persistent oversized file no longer forces every query to
  rebuild all valid source files.
- Active distribution and improvement documents describe the shipped
  three/default, seven/all and one/explore MCP profiles and completed 0.2.0
  delivery. Historical experiment and performance results retain their original
  outcomes and evidence boundaries.
- A follow-up 18-attempt study observed each actual 7/3/1 menu before free
  tool choice. All answers met the frozen source rubric and all navigation
  used ordinary source commands, so no optimal MCP menu or product-value gain
  is established. Restored type facts increased the candidate Go index's
  fresh disk use by 13.22%; bounded contended-host cold observations and the
  once-only extraction upgrade cost are retained in the
  [repair validation](docs/POST-DELIVERY-REPAIR-2026-10-16.md).

## 0.2.0 — 2026-10-16

- MCP startup exposes `explore`, `impact`, and `expand` by default.
  `--tools default` selects that same catalog, `--tools all` exposes all seven
  workflows, and `--tools explore` exposes one. Discovery and execution enforce
  the same profile. Configurations using `map`, `search`, `outline`, or `path`
  over MCP must add `--tools all` and restart the server.
- All ten direct CLI query names remain available, including `node`, `callers`,
  and `callees`. Native/npm help and configuration guidance describe the new
  default.
- Typed storage writes avoid duplicate edge location metadata and node body
  prefixes, while readers reconstruct the existing fact contract. Legacy
  metadata retains its original interpretation. A redundant edge index is
  removed, and indexing borrows immutable nodes while preserving order.
- The actual published Windows comparison observed 9.6467% lower Go cold
  median and a 19.0488% smaller fresh closed Go database. **53/57 native
  gates passed, overall FAIL**: the 10% cold target and three globset warm
  P95 targets were missed (map +10.1385%, outline +17.6143%, context search
  +33.0579%). A new public-artifact decision accepts those four exceptions.
  Historical CI4 remains separately recorded as 56/57 FAIL. See
  [performance details](docs/PERFORMANCE.md) and the
  [delivery record](docs/V020-DELIVERY-2026-10-16.md).

- A fixed 72-attempt navigation study completed with 69 accepted and 49 fully
  correct answers, zero critical errors, and zero observed MCP calls. Its
  7/3/1 profile results describe source-command navigation; they do not
  establish MCP-use benefits or an optimal menu. Full quality, token and
  exposure details are in the
  [validation record](docs/MCP-SIMPLIFICATION-VALIDATION-2026-10-16.md).

GitHub and all six npm packages are published; registry signatures and
provenance passed for all six. Fresh isolated Windows installation passed
262 runtime checks. Plugin 0.2.1 is merged and verified in fresh Codex and
Claude hosts using native package 0.2.0; the delivery record preserves the
accepted Claude call-count deviation and original failed assertion.
