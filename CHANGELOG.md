# Changelog

## Unreleased

## 0.6.0 — 2026-12-25

### Highlights

- Follow more receiver calls in Python, Go, JavaScript, TypeScript and Rust.
  Inspect source positions and binding rules, including repeated calls on
  the same line. Review conditional and language-server matches separately
  from the confirmed static graph.
- Trace tests to one or more changed files with `impact --file`,
  `impact --files` or `impact --head`. Follow Go call paths or explicit
  Python and JS/TS imports. For a Python symbol, use `--detail test_paths`
  to inspect the calls from named tests.
- Inspect outgoing calls with `callees --check-calls` or MCP `expand` with
  `section=checked_callees`. The default MCP tools remain `explore`,
  `expand` and `impact`.
- Include Linux and macOS ARM64 in the release dependency license check
  alongside the three x86-64 targets. Read the embedded license and
  dependency notices with `codefacts --licenses`.

### Upgrade and limits

Existing 0.5 indexes require a full refresh once for extraction version 174.
Use separate `--state` paths when comparing versions or downgrading.

Dynamic dispatch, ambiguous bindings and bounded searches can still miss
call sites. A test path shows a source dependency.
Actual test coverage requires separate measurement.
Indexing and query costs vary by project. The release has no validated
end-to-end agent accuracy or token advantage over other tools.

### Detailed changes

- Show matching operations and their surrounding lines in long function
  previews. Keep each candidate’s byte allocation and explicit gaps.

- Preserve Rust associated calls across plain lint lists while retaining
  local import, macro, shadow and conditional attribute checks.

- Follow Rust owned fields into sibling library modules. Retain both
  declaration targets and token positions in nested same-name calls.
  Recheck library layout and trait conflicts after edits.

- Retain Rust methods beside valid `where (): Trait` clauses, recognize
  matching by-value receivers before trait autoref, and check parent and
  child macro scopes for asserted concrete associated calls.

- Check direct shared Rust receivers before trait conflicts and distinguish
  local nominal types from imported or aliased specializations. Refresh
  inferred associated calls when a sibling file changes or cannot be read.

- Keep Rust method and function calls visible beside same-named variables.
  Each result retains its exact caller without resolving the ambiguity.

- Require a lexical binding for Rust free calls. Support explicit parent
  imports in child modules and direct library module functions. Treat
  unresolved cross-file names as candidates and reject shadowed values.
- Resolve Rust `Self::name()` in the current inherent impl, including
  generic and const-generic receivers. Require one eligible declaration.
- Show bounded static calls by exact caller for same-named Rust and Go
  methods in one file, while keeping the caller selection ambiguous.
- Add Rust to `callees --check-calls` and MCP `expand` with
  `section=checked_callees`. Check current name tokens and source hashes,
  distinguish nested closures and async blocks, and retain exact impl owners.

- Index structurally valid Lua with byte strings or comments without decoding
  the file as text. Verify raw hashes and decline unreadable excerpts.
- Exclude Go files whose names begin with `_` or `.` from package call
  resolution while retaining indexed files for source navigation. Keep
  possible build-tag conflicts when checking a concrete receiver.

- Follow a named receiver through a directly declared field inside a Go
  anonymous struct. Check both selectors on a source change.
- Resolve fresh values from Go two-result map lookups, including
  `if` initializers. Recheck the map and its value after edits.
- Follow Go field values through two collection projections or an
  explicit dereference before indexing. Require each access in order.
- Allow one Go method body to be checked beside a same-name interface
  when the query asks for the calls from a function.
- Check explicit Go factory instantiations and built-in `make` in generic
  bodies, including their result owners and shadowing declarations.
- Respect conflicting Go platform suffixes when the calling file explicitly
  excludes that platform. Keep the build condition on the reported binding.
- Resolve Go calls through fresh local bindings, unwritten named value
  results and fields storing explicit generic elements in a named array
  or slice. Recheck both container and element after a declaration edit.
- Show static Go callees with current call lines, target declarations and
  unresolved counts in `expand` with `section=checked_callees` and in
  `callees --check-calls`. Keep calls in function literals separate.
  A clipped Go impact review now samples more source files and callers.
- Follow unambiguous Go promoted fields, local type assertions, selected
  typed loop and receiver updates. Recheck declarations after edits,
  including a final declaration without a trailing newline. Older indexes
  rebuild automatically.

- Resolve flat Rust type imports from conventional integration-test helpers
  with explicit module ownership. Recheck entry points and competing files
  after edits. Keep TypeScript wildcard imports through sibling interfaces
  whose overloads use implicit semicolons, checking all competing exports.

- Ask `impact` about a name with `detail=context` to compare direct calls
  across matching methods in different files. Keep exact declaration IDs,
  static and semantic evidence separate. Name-only lookups still require
  explicit selection before traversal. Include verified receiver syntax for
  semantic definition matches within the existing total source budget.
  With no provider, the same explicit view can show conditional JS/TS
  receivers alongside static calls. Check the annotated type, owner and
  binding before relying on them.

- On a large JS/TS homonym query, check receiver evidence before
  unrelated local calls. A failed definition lookup after partial progress
  can be retried with the returned cursor, including previously unshown
  matches. No interrupted lookup confirms a call.

- Inspect outgoing Python and JS/TS calls with `expand` and
  `section=checked_callees`, or `callees --check-calls`. Check exact
  invocation tokens in one local definition session. Keep static bindings,
  semantic matches, and outstanding checks separate. Preserve unsupported,
  incomplete and ambiguous results.
- When a local provider is disabled or missing, pair unresolved `self` or
  `this` calls with same-class source declarations for review. Keep them
  separate from verified calls and preserve every existing result.

- Check the named base of Python `super()` calls when following method
  definitions across files. Show the branch and call site if a conditional
  class makes the selected implementation uncertain.
- Keep accessor references and explicit Python abstract declarations out
  of checked call chains. Mark JS/TS construction inside a callback so it
  cannot silently extend a path through its lexical owner. Existing indexes
  rebuild once for this scope change.

- For a question like `How does start reach finish?`, show source locations
  around both endpoints and relevant calls in Python and JS/TS. Keep
  ambiguous definitions and possible receivers separate from any complete
  static path. Preserve regular lexical search for two plain keywords.

- Trace named Python tests to a function or method with `impact` and
  `detail=test_paths`. Inspect the call site and destination at every step,
  including any exact Pyright definition matches. Unverified calls cannot
  connect a test. An empty or limited search leaves coverage unknown.

- Discover Python packages under `src/` even when their names coincide with
  common build output directories. Respect ignores and package boundaries.

- Show definitions and possible calls together for short caller questions
  about one identifier in English or Chinese. Keep lexical fallback for
  unknown names and complex queries. Calls matched by spelling are labeled
  as candidates.

- For an offline Python or JS/TS path query, show matching `self` or `this`
  lines in a single class as `source_review` when static search is empty.
  Keep dispatch unverified and recheck source hashes on every request.

- Include short, hash-verified source lines with call paths. Keep the path
  intact when previews do not fit. Respect shadowed JS and TS parameters
  and named imports in callbacks.
- Bind selected direct Python `self` calls in a class with a single simple
  mixin or a standard `typing.Generic` base. Recheck visible writes,
  overrides and partial source snapshots after edits.

- Find Python, JS and TS call paths through a local language server when static
  lookup has no route. Keep checked paths separate, with per-call source
  evidence. Exclude deferred Python expressions, argument defaults and
  nested script callbacks from intermediate steps. Tolerate
  unrelated unreadable files only when every checked path step is verified.

- Locate private JS and TS method calls in their declaring class, including
  calls inside arrow fields. Keep decorated targets separate from static
  calls. Preserve original coordinates in resource iteration loops.

- Trace static call paths from Go test functions to one or more changed
  files, including local HEAD changes. Inspect the call lines, target
  declarations and simple build conditions. Skip conflicting declarations
  and calls hidden by local bindings. Recheck generated test data with a
  bounded parser and full source hashes.

- Trace test paths to one Python, JS or TS file, a set of files or current
  changes against local HEAD. `impact --files` and `impact --head` list
  each test once and keep one shortest import path per reachable change.
  Use `--list` to request just the names and a cursor for the evidence.
  MCP `impact` accepts `file_path`, `file_paths` or `changes` with optional
  `test_listing`. File pages support up to 250 tests and report scan limits.

- Bind selected JS and TS `new` expressions to class and explicit
  constructor declarations. Check local scopes, relative imports and
  re-exports for shadowing and conflicting bindings.

- Resolve selected Rust library-qualified calls in Cargo tests, benches
  and examples. Keep configuration and generic-bound checks separate
  from static traversal.

- Follow explicit FastAPI router imports and their literal prefixes. Cite
  each registration, mark configurable defaults as conditional, and
  distinguish test URL templates from literal requests. Refresh package
  shadowing checks after edits without executing project code.

- Locate Python HTTP declarations with `explore --route 'POST /auth/login'`
  or MCP `explore` with `route`. Show the verb, decorator, handler, local
  prefix and possible test requests separately. Keep ordinary text queries
  available and preserve the boundary between declarations and live dispatch.
  Older indexes refresh once to include the new endpoint facts.

- Resolve Go receiver calls under matching, single-tag build constraints.
  Show the condition on the binding. Mutually exclusive files cannot
  supply a receiver proof, and mismatched build directives remain opaque.

- Recheck Go tree traversals that advance a method receiver through a
  collection of its own concrete type. A changed element type, opaque write
  or assignment in a closure invalidates the proof.

- Distinguish calls in Go function literals from direct calls by the enclosing
  function. Keep these locations in caller and impact evidence with a scope
  label. Exclude them from static paths and explain exclusions on misses.

- Resolve a Go path endpoint by its file and only function or method when
  local variables or type aliases share its name. Exact IDs still win.

- Follow concrete Go method receivers from map lookups and type assertions
  in short declarations, including scoped `if` initializers. Keep the
  boolean result, interface assignments and ambiguous writes unbound.

- Resolve exported Go package functions in same-module external tests and
  calls on concrete named value results before assignment. Recheck package
  imports and target declarations on refresh.

- Trace calls between two symbols in the default MCP profile with `expand`
  and `to`. Each hop keeps its source evidence and available binding details.
  Missing paths report whether the visit limit stopped the search.

- Continue ambiguous Go and Rust static calls across pages, preserving each exact declaration and the shared per-page limit.

- Resolve Rust associated functions on lifetime-only types and in direct
  child modules with unambiguous parent imports. Edits to the parent type,
  module redirects and a competing binary can invalidate the binding.
  Reindex once when opening an older graph.

- Recover conditional Rust assertion operands in files with unrelated data
  macros. At the eight-site cap, show distinct callers before repeated
  assertions. Macro syntax alone does not create static call or test edges.

- Resolve Go calls through fields promoted from a unique local embedded
  struct. Competing methods, equal-depth paths and unknown embeddings can
  prevent a match. Recheck saved indexes on first use.

- In TypeScript impact context, show conditional examples for unresolved
  call tokens under Node module resolution when the root config package
  is missing and the server supports an in-memory project. Preserve all
  project replies and keep these examples outside confirmed results.

- Preserve one test witness where available in the changed function review.
  Show both call lines for a test reaching the function via one caller.
- Locate changed functions and their direct static callers using
  `codefacts changes --head` or `explore` with `changes: "HEAD"`. Compare
  current indexed files with local Git objects, including edits after
  staging and untracked source. Alternatively accept an explicit full-ID
  patch on stdin or in `explore.patch` without invoking Git. Report omitted
  lines and unverified paths. Keep test scope distinct from coverage.
- Find definitions and same-spelling call sites together with
  `codefacts explore --name` or `explore.name`. Single names filtered out
  as query filler now have a literal fallback. Spelling is a clue only.

- On a partial index, retain individually checked JS/TS calls grouped by
  same-file method even below the candidate limit. Report the incomplete
  scope without selecting a method or inferring tests.

- With `impact` context, show examples of JS/TS calls resolving to other
  methods and separately identify checked calls back to the selected
  method inside their bodies. Continue large ambiguous JS/TS call lists
  using the returned cursor. Keep ambiguous groups outside graph traversal.
- Resolve a verified Python method and its duplicate decorator record
  together for a single unshadowed `@staticmethod` or `@classmethod`.
  Include the decorator location. Recognize ordinary method bindings in
  a restricted set of simple dataclasses.
- Bound traversal of deeply nested JS/TS syntax and retain a regression
  for long selector chains.

- Distinguish writes to a fresh per-instance dictionary from replacement
  of a JavaScript or TypeScript method. Recheck both names when a local
  consumer changes, retaining conditional evidence on uncertain dispatch.
- Show the assignment, field origin and optional factory behind a copied
  Python field as a conditional lead. Suppress that trail on a partial
  index. Reject asynchronous, generator and unreachable initializations
  when binding fields.
- Index Python module and relative imports for conditional receiver review.
  Trace explicit `super()` calls across package levels when the selected
  method has a single module-qualified base. Keep these out of the graph.
- Identify the enclosing function on direct calls to ambiguous Go and
  JS/TS declarations when the index provides a matching source anchor.
  Preserve per-token conditional TypeScript hints for empty lookups,
  with a separate target ID for each ambiguous method.
- Continue JS/TS method definition checks from `impact` using
  `review.next_cursor`. Keep semantic matches and per-token conditional
  hints out of graph traversal and test inference. When all TypeScript
  definitions are empty, report relevant directory navigation when a
  spare lookup verifies it. Keep project settings unchanged.
- Resolve selected calls on locally constructed TypeScript instances,
  including direct arguments to private helpers in the same module.
  Preserve conditional leads on extracted readonly fields through a
  later context copy. Older indexes rebuild on first use.
- Group repeated ES owner imports in Markdown impact reports. Keep each
  import location and distinguish dependencies from calls.

- Narrow JavaScript and TypeScript import edges to the bindings named in
  the import and their top-level exports. Keep calls on closed arrow
  records out of unrelated methods' candidate lists.
- Recognize selected CommonJS class imports, TypeScript private methods,
  local super calls and immediately used named imports. Keep factory and
  readonly field leads conditional. Show conditional leads separately on
  ambiguous requests and support continuation in JS/TS impact reviews.
- Reuse unchanged import facts across eligible body-only edits after
  source validation. Refresh derived edges when their inputs change.

- Resolve direct calls on selected TypeScript instances constructed in
  separate function scopes. Preserve same-class calls on a private local
  instance when an unrelated class has a computed getter.
- Show conditional TypeScript leads for a direct base method on an
  annotated receiver and for concrete methods in abstract classes.
  Recover lexical review sites across a specific generator overload
  separator error without enabling static traversal.

- For partial TypeScript definition results, keep annotation trails at
  tokens that individually returned an empty result. Prefer typed candidates
  among equally ranked checks when the provider budget is full. These
  leads stay separate from static calls, semantic matches and tests.
- Check the schema on reopen with a single catalogue scan. Use up to
  four workers to revalidate small indexes when no override is set.

- For a direct JavaScript `Object.assign` of a literal into a parameter,
  allow unrelated lexical `this` calls only under the existing write and
  override guards. Dynamic sources and computed keys still veto binding.
- Keep conditional TypeScript parameter evidence when the class also
  defines an unshadowed well-known symbol. Other computed keys and
  competing declarations still veto the corresponding hints.
- Show a conditional source trail for a direct `this.method()` call
  in a function installed on a named ES import's prototype. Recheck
  the caller and target when the import or a competing write changes.
  These sites stay outside traversal and test recommendations.
- Keep optional JavaScript calls out of direct receiver proofs and test
  registration labels, including the optional call after a property name.

- Trace Go methods through explicitly instantiated fields, method results
  and collection elements. Preserve matching release guards in the evidence
  and retract affected receiver bindings on incomplete package reads.
- Distinguish own methods on separate TypeScript EventTarget subclasses.
  Account for JS/TS overrides and prototype changes through relative
  re-exports and intermediate subclasses. Existing indexes refresh once.
- Give JS/TS call reviews a shared five-second language-server budget when
  candidate calls are available. Keep the same cap on definition checks.

- Bind Go method calls on selected instantiated struct receivers, unique
  generic factory results and grouped package variables. Distinguish sibling
  callback scopes and reject competing assignments or build variants.
- Follow selected TypeScript private fields initialized by imported classes
  or empty subclasses. Check symbol keys, prototype writes and overriding
  fields across files. Keep recursive JS/TS calls in the bounded review.
- On a file-scoped ambiguous JS/TS method, show bounded direct call sites
  by declaration ID. When supported, check for multiple implementations
  of matched definitions within the same language-server deadline.
  An ambiguous result still requires a choice to traverse dependents.

- Select methods by indexed owner and name in Go, JavaScript and TypeScript
  as well as Python. For Go, use `Buffer.Write` for a pointer receiver.
  The selected definition keeps the bare Go method label in Markdown.
  Duplicate declarations still require the file path or an exact ID.
- Resolve more Go calls on concrete collection elements, fields, conversions,
  shallow selector chains and unambiguous promoted methods. Preserve exact
  targets in file-scoped ambiguous reviews. Show recursive call sites and
  use spare review slots for direct calls cut off by the affected node limit.
- Verify TypeScript and JavaScript semantic method references against the
  definition when supported. Show conditional receiver locations separately
  when semantic verification is unavailable. Literal test registrations on
  review sites describe surrounding syntax and do not imply execution.
- Support selected TypeScript singleton imports and function-local classes
  with symbol keys. Recognize a Python subclass initializer's direct call
  to its own method through a simple imported base when unshadowed.
- Batch index work and reuse unchanged Go and JS/TS binding projections on
  eligible edits. Each refresh still checks the source bytes.

- Include conditional Python calls on inline constructions and receivers
  bound within a loop. Keep unrelated lambdas and literal decorator
  arguments from hiding local evidence. Preserve existing sites first.

- Show conditional Python constructor evidence in impact review when
  semantic verification is unavailable. Check imported local receivers,
  same-file fields and direct subclasses without an overriding method.
  Keep previous review rows first and leave confirmed traversal unchanged.

- Preserve Python semantic callers when showing conditional inherited
  call sites. Separate verified child `super()` syntax from potential
  callers of the override and expose exact parent call positions.

- Review calls to a Python override inside an inherited method of a
  same-file base class. The conditional evidence identifies both classes
  and the call token without inferring graph edges or runnable tests.
- Keep calls on outer receivers in single-clause Python comprehensions when
  the loop variable also has method calls. The first iterable sees the outer
  binding. Generator bodies remain deferred.
- Show conditional Python receiver evidence for direct `self` calls in
  single-loop comprehensions. A definition file up to 128 KiB can borrow
  one external file slot from the same review budget. Check
  `review.truncated` for omissions.

### Receiver evidence and semantic review

- Resolve more receiver calls in Python, Go, JavaScript, TypeScript and Rust.
  Direct call evidence includes the binding rule when known. Distinct calls
  on one line retain their called-token positions. Expand pages put static
  calls ahead of same-name suggestions.
- Review additional call sites, including file-level calls and anonymous
  callbacks, without adding synthetic file or test edges. CommonJS method
  delegation can show conditional evidence from an export, its delegation
  declaration and the corresponding object wiring.
- Prioritize relevant documents within the existing language-server budget.
  Complete Pyright setup and show exact Python semantic call locations with
  enclosing test anchors when available. Keep these references out of static
  traversal and test selection.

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
