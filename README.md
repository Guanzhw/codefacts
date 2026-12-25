# CodeFacts

> Local, verifiable code facts for coding agents.

CodeFacts is a local, verifiable code-facts service for coding agents. It
answers compact structural questions from a SQLite fact store built from the
repository source; it is not a repository chatbot, RAG product, agent, or
automatic context injector.

> The model decides what to do. CodeFacts supplies the source-backed facts
> needed to decide safely.

## Why CodeFacts exists

Coding agents routinely need a small set of repository facts before they can
make a good decision: where a symbol is defined, which callers reach it, which
files form a boundary, and whether a claimed relationship is actually present
in source. General chat, grep dumps, and semantic retrieval are all useful in
their places, but none is a dependable authority for those structural claims.
They can be stale, broad, unauditable, or simply plausible rather than true.

CodeFacts treats a repository more like a database than a document collection.
It parses source into attributable, source-backed facts and returns only a
bounded answer with evidence. That gives an agent enough ground truth to plan
well without trying to replace the agent's judgment.

## Inspiration and philosophy

CodeFacts began as a deliberately subtractive implementation inspired by
[CodeGraph](https://github.com/suatkocar/codegraph). It retains the useful
foundation—parsing, normalized facts, incremental indexing, SQLite, FTS, and
stdio MCP transport—while rejecting the broad product surface that would turn
it into another autonomous coding agent or repository chatbot.

Its philosophy is intentionally narrow:

- **Facts before prose.** Structural claims come from indexed source spans,
  not embeddings or generated summaries.
- **Models reason; tools prove.** CodeFacts supplies evidence and relationships.
  The calling model keeps responsibility for decisions and edits.
- **Small tools compose better.** Seven stable, read-only MCP workflows are
  easier to learn, test, and trust than a long catalog of overlapping actions.
- **Uncertainty is data.** Static analysis does not imply runtime certainty;
  unresolved or heuristic relationships are labeled rather than overstated.
- **Local and non-invasive by default.** No account, daemon, watcher, hook,
  generated instruction file, or repository mutation is required.
- **Freshness is part of correctness.** Source hashes drive incremental refresh,
  and every response reports fresh evidence rather than silently serving a
  stale index.

## Direct CLI navigation

```sh
codefacts search CodeFacts --detail context --root /path/to/repository
codefacts node CodeFacts --file src/service.rs --root /path/to/repository
codefacts callers <symbol-or-id> --root /path/to/repository
codefacts callees <symbol-or-id> --root /path/to/repository
codefacts defs Client.send AsyncClient.send --path-prefix src --root /path/to/repository
codefacts sites send send_async --path-prefix src --root /path/to/repository
codefacts tests addfinalizer raise --path-prefix testing --root /path/to/repository
codefacts explore "refresh graph" --root /path/to/repository
codefacts explore --route 'POST /auth/login' --root /path/to/repository
codefacts explore --file src/service.rs --start-line 1 --end-line 80 --root /path/to/repository
codefacts impact <symbol-or-id> --max-depth 3 --limit 20 --root /path/to/repository
codefacts impact send --detail context --root /path/to/repository
codefacts impact --file lib/response.js --max-depth 5 --limit 50 --root /path/to/repository
codefacts impact --file mask.go --max-depth 5 --root /path/to/repository
codefacts impact --files src/client.py src/auth.py --max-depth 5 --root /path/to/repository
codefacts impact --head --path-prefix src --list --root /path/to/repository
```

Direct queries default to the current directory and readable Markdown; use
`--format compact` or `--format full` for JSON. `explore` returns bounded text.
`node` uses the existing `expand` workflow; `callers` and `callees` select its
corresponding paged section. `map`, `outline`, `expand`, and `path` also work
directly. Index state defaults to `<repository_root>/.codefacts/index.sqlite`. Exact IDs or
`--file` disambiguate same-name symbols; a name with multiple matches returns
the candidates rather than choosing an implementation. Run any command with
`--help` for its options.

## MCP surface

MCP defaults to three read-only workflows: `explore` for source discovery and
reads, `expand` for a confirmed symbol, and `impact` for symbol dependents
or tests connected to Go, Python, JavaScript or TypeScript files.
`--tools default` selects the same menu. Use `--tools all` to enable all seven
workflows, or `--tools explore` for exploration alone. Every workflow remains
available as a direct CLI command.

| Tool | MCP profiles | Purpose |
| --- | --- | --- |
| `explore` | default, all, explore | Review changed functions, definitions, candidate calls, test scopes, Python HTTP declarations, field operations and exact source ranges, or search for code terms within a byte budget. |
| `expand` | default, all | One definition with a verified bounded source excerpt, plus callers, callees with explicit confidence, references, test-associated symbols, Markdown section text, and optional semantic references. With `to`, a shortest static call path or a separate Python or JS/TS path checked by a local language server. |
| `impact` | default, all | Trace a symbol to static dependents and test-associated symbols. Follow Python calls from named tests with `detail=test_paths`. Trace tests to a file, a set of files or local HEAD changes through static Go calls or explicit Python and JS/TS imports. |
| `map` | all | Repository structure, explicit language file/symbol counts, deferred LSP-provider status, and bounded unresolved-reference evidence. |
| `search` | all | Indexed symbols, endpoints, and Markdown documentation headings through FTS; optionally narrow by kind, path prefix, or local-detail scope, or request bounded context for the highest-ranked candidates, and continue on one snapshot. |
| `outline` | all | Symbols or headings in one file, with optional kind/local-detail filtering and snapshot-bound continuation. |
| `path` | all | A shortest static call path, with the same optional Python or JS/TS check as `expand`. Narrow each endpoint by file. |

Configurations that previously used `map`, `search`, `outline`, or `path` over
MCP should append `--tools all` to their server command. Restart the server so
the client receives its selected catalog; unavailable tools are rejected on
calls as well as omitted from discovery.

Every result is bounded, includes source/hash evidence, and refreshes the incremental index before answering. Symbols and relationships include source spans. Exact-fact and impact responses have a `freshness` object with the canonical `repository_root` and fact-store `generation`; exploration reports these in its text header. `freshness.status` is `partial` when a source file could not be read, parsed, extracted, or accepted because it exceeded the indexing limit; the accompanying `files_failed` and reason counters make that gap explicit. JSON modes return serialized JSON `TextContent` and an equivalent `structuredContent` object. Opt-in Markdown and exploration return one text body. A `no_static_path` result never claims that runtime execution is unreachable.

All seven tools accept a `repository_root` project directory. It
selects (and, on first use, indexes) that project's independent SQLite
fact store for the current call. A server started with `--root` uses that root
when the field is omitted; a rootless server requires `repository_root` on
every call and never guesses from its working directory. File paths such as
`file_path`, `path_prefix`, and `from_file_path` remain relative to the
selected project. Results never merge unrelated projects: each response's
`freshness.repository_root` identifies the source snapshot, and `path` only
traverses static relationships within that selected project.

`explore` without arguments gives a repository orientation. A `query` selects
source lexically, including documentation and package manifests, and returns
bounded source cards and static relationships. In a long function, a
`[preview]` can show the signature and separated lines matching the query,
including calls inside conditions and assignments to named members.
Distinct member operations can take priority over a repeated match. When
asked about construction, a preview can also include an assignment or
return that uses `new`.
These are lexical hints. For example, a line containing `if cache.get(key)`
can match a request about `get` even when the receiver is unresolved.
Read across any marked gaps before drawing conclusions about control flow.
If a question names a method such as `Buffer.commit`, unused space can
show its declaration and one step of related source. This supplement checks
up to four literal qualified names, skips ambiguous declarations in the
selected scope and leaves the ordinary results intact. A spelling match
alone does not establish which receiver was called. With no dotted name,
adjacent identifiers such as `PacketQueue drainData` or `Queue drain_all`
can contribute a unique method declaration under the same space and scope
limits. This form uses case-sensitive spellings with a type-like first word
and a mixed-case or underscore method. It adds no inferred neighbors.
`file_path`/`start_line` or a
`reads` array selects up to eight explicit ranges from indexed source or
`package.json`/`Cargo.toml` for follow-up. Mixed batches retain verified ranges
and identify unindexed or past-EOF inputs as unavailable; a single-range request
with an unavailable input or a batch with no readable ranges returns an error.
Verified ranges can still be incomplete or omitted by the response budget, as
the text reports.
Its `max_bytes` is a total UTF-8 response budget from 2,000 through 32,000 bytes
(default 24,000), including metadata. Read source and hashes are checked against
current disk content.
For JavaScript and TypeScript, a literal identifier or its separated words
(`maxRetries`, `max retries`) can surface up to 64 object entries or initialized
class fields in the retrieved implementation files. A `property initializer
(lexical)` preview groups matching source lines by file. A multiline value
can continue beyond the preview. When a key is found, up to four dotted
accesses in simple value expressions can also appear. These can refer to
unrelated objects. Neither view changes the call graph or test selection.
Lexical matching can miss a paraphrased task; use concrete identifiers or paths.

For a Python API, `explore` accepts `{"route":"POST /auth/login"}`. A matching
declaration gives the decorator, the attached function, the receiver constructor
and its literal prefix. With `{"query":"POST /auth/login"}` and at least 4,000
bytes available, matching declarations can also appear above ranked source.
The `route` selector accepts only `path_prefix`, `max_bytes` and
`repository_root` alongside it. The prefix filter scopes both parts of the lookup.

- Use the pattern as declared, including a local `url_prefix` or `prefix`,
  e.g. `POST /blog/<int:id>/delete`. A concrete URL may differ. Look for an
  imported Flask or Quart app or blueprint, FastAPI app or router, or aiohttp
  route table directly constructed in the module or in a top-level factory.
  Named imports and simple aliases are supported. Only literal paths and
  methods are indexed. Implicit HEAD and OPTIONS are excluded.
- For FastAPI, try a composed pattern such as `GET /users/{id}` when
  `include_router` adds `/users`. A `mounted` record traces explicit
  module-level imports and registrations, with the local pattern and
  each registration line. An intermediate router can be mounted again.
  Conflicting modules or a package initializer shadowing the submodule
  can block this check. Factory-local and fully dynamic mounts are outside
  this lookup.
- A `conditional` path may depend on a literal class setting such as
  `settings.API_PREFIX` defaulting to `/api`. Check the cited default and
  any environment overrides. An unresolved outer prefix leaves the inner
  route available for inspection. Neither a matched decorator nor an
  `include_router` expression establishes live traffic. Check wrappers,
  conditional startup and deployment configuration in source.
- `route` also looks for literal requests such as
  `client.post("/blog/2/delete")` in Python test files. It checks the verb and
  path segments, including simple string, integer, float and UUID slots, and
  ignores query strings and fragments. An unrelated client or an overlapping
  route can match. Read the test or fixture before inferring a relationship.
  Some f-strings with the same outer prefix spelling and whole-segment
  placeholders also appear as template leads. Helpers, computed strings,
  custom converters and unusual client names can be
  missed. Only spelling evidence is shown. These rows never affect the call
  graph, inferred tests or coverage.
- Declarations, mount checks and test files each have a 128-file and 4 MiB
  source budget. Mount checks stop after six hops or 4,096 steps.
  A truncated scan, an empty result or an unsupported pattern cannot rule out
  a route. Narrow the scope or check source directly.

For Python, Go, JavaScript and TypeScript methods, `expand` and `impact`
accept the indexed qualified name (e.g. `HTTPAdapter.send`) as well as a bare
name or an exact ID. The same resolver handles `path` endpoints. For a Go
receiver such as `*b[T]`, use `b.Get`. This selects the declaration on `b`
and does not follow promotions or infer runtime dispatch. IDs and literal
names take precedence. Use `file_path` for duplicate owners or a scoped
Python overload family. If several definitions remain, copy the desired ID
from the matches.

For Rust, use the exact receiver spelling in the indexed impl, for example
`Version::parse` or `Metadata<'a>::level`. For a trait impl, include its
trait path as written, such as `<Level as fmt::Display>::fmt`. These select
declarations only. Aliases, elided generics and trait dispatch are not resolved
by these selectors. Use a file or an exact ID for duplicate declarations.

For calls such as `Version::parse()`, a matching name alone cannot identify
a Rust method. Static evidence can come from an inherent impl in the same
module, including a type with a single unconstrained lifetime. In the same
inherent impl, matching owned receivers (`self` or `mut self`) and matching
shared receivers (`&self`) take precedence over a same-named trait method.
This check does not extend to a different borrow or a dereference. For `Store::open()` inside `impl Store<u8>`,
omitting the type argument can leave multiple specializations in play.
The index checks for competing declarations, including imported and aliased
owners. A separate file's own top-level `struct Store` is a different type.
A missing Rust source file or unresolved rival prevents this inference.
A call like `self.queue.push()` can also bind across sibling modules
(`rust_sibling_field`). The caller and target must use `&self`. This check
requires a plain owned field, an explicit `use crate::inbox::Queue` or
flat group, an accessible inherent method, and two direct file modules
under one conventional `src/lib.rs`. It can match that layout inside a
subdirectory. Conflicting module files, a sibling binary, incomplete source
or a same-named trait method in the index prevent the binding. This is
source evidence, without Cargo feature resolution, external trait analysis
or macro expansion.

An assertion in the same block may itself define a type, even after a call.
Only plain `assert!` and `debug_assert!` in a direct library child with
checked imports and a concrete receiver have a narrow exception. Unknown
statement macros stay unresolved. These checks inspect source syntax
without compiler or macro expansion. An inline
child with one unshadowed `use super::*` can call an associated function
on a type in the same file. A direct child such as `src/parse.rs` can define
an inherent function on a nominal type imported explicitly from `src/lib.rs`
(`rust_parent_type`). The index rechecks the root declaration, the file
module and competing `src/main.rs` before using that binding. A prior macro
can still leave a call unresolved. A separate rule handles a direct test
import of a public associated function from the root of a conventional
Cargo library (`rust_library_import`). The import can name a single type
or a flat group such as `use example::{Client, Error}`. For a helper in
`tests/support/mod.rs`, the index also needs an active `tests/*.rs` target
with a plain `mod support;` and a unique module file. This check requires
a conventional 2018 or newer package without target overrides. The index
rechecks the library name in `Cargo.toml` and declaration in `src/lib.rs`. Workspaces, custom library paths, nested test packages and
ambiguous imports are outside this check. No builds or Cargo commands run.
A separate check covers selected library-qualified paths in Cargo targets,
including declared tests, benches and examples. Inspect `rust_library_path`
for a static binding. A `rust_cargo_path` site with conditions in `verify`
needs review of the build or type constraints before use.
When a name in one file matches multiple Rust declarations, `impact` can
return direct static sites for the individual impl methods on a fresh
snapshot. Join `direct_calls.sites[].target_id` to `matches[].id`. The
shared limit rotates among methods. The query remains ambiguous, with no
selected target, traversal or test inference.

When a source location is known, pass `line` with `file_path` to `expand` or
`impact` (CLI `--file src/lib.rs --line 573`, including `node`, `callers` and
`callees`). The one-based line must be inside the current indexed declaration,
including its first and last lines. A mismatched location returns `not_found`
even for an exact ID. Overlapping ranges remain ambiguous. A declaration
line may select a Python overload signature directly.

One Python method can produce two index records, one for the decorator
and one for the method. When a fresh source check identifies a single
unshadowed `@classmethod` or `@staticmethod` and its matching method,
a name lookup can select the body. `method_decorator` gives the syntax
and location. Distinct methods still require disambiguation. Exact IDs
continue to refer to their original records.

For JavaScript and TypeScript, a source token in `new Client()` can bind
to both a class and its explicit constructor. Count the same position once
when reviewing both declarations. Local classes and named, default or
aliased relative imports are eligible, including selected re-exports.
Competing exports, a shadowed name and reassignment can block a match.
For TypeScript siblings with generic interface overloads separated by
newlines, a checked parse can rule out export collisions. It cannot supply
a new call site or a target for that sibling.

### Tests that depend on a changed file

Omit `symbol` for file dependencies. Use indexed Go, Python, JS or TS files,
excluding `.d.ts` and `.min.js`. These modes have no `line` or `detail`
selector. The examples assume an MCP server with a configured root. On a
rootless server add `repository_root` to each request.

| Target | MCP arguments for `impact` | CLI |
| --- | --- | --- |
| One module | `{"file_path":"lib/response.js","max_depth":5}` | `impact --file lib/response.js --max-depth 5` |
| Go test functions | `{"file_path":"mask.go","max_depth":5}` | `impact --file mask.go --max-depth 5` |
| A set of up to 32 files | `{"file_paths":["src/client.py","src/auth.py"]}` | `impact --files src/client.py src/auth.py` |
| Local changes in a trusted Git checkout | `{"changes":"HEAD","path_prefix":"src"}` | `impact --head --path-prefix src` |

For one Python or JS/TS file each `test_files` row carries one shortest `witness`.
For example, `[0,1]` means the test imports an intermediate module at
`imports[0]`, which imports `changed_file` at `imports[1]`. Inspect the
source line, literal specifier, target and hash in JSON. A package manifest
is cited when its main entry participates.

With `file_paths`, `changes` or a Go file, each test file appears once with
its minimum distance. Python and JS/TS `routes` include one shortest import
path per reachable change.
For example, `{"test":2,"changed":0,"witness":[3,1]}` links
`test_files[2]` through `imports[3]` and `imports[1]` to `changed_files[0]`.
All three tables start at zero on each page. A changed test includes itself
at distance zero with an empty witness. The batch stops there for that
change. For a Python or JS/TS test helper, use `file_path` alone to look up
other files that import it.

For Go, each route connects a named test to an implementation file through
static calls. Follow its `calls` indexes in order. The first entry points
to the call in `function`, declared at `start_line` in the test file. Each
entry gives the caller file, hash, declaration and call line, plus the
callee's name, file and declaration line. One test can reach several changed
files. Several tests in a file can have different paths to the same change.

For example, in [Gorilla WebSocket v1.5.3](https://github.com/gorilla/websocket/tree/v1.5.3),
`impact --file mask.go --max-depth 5` can show the following route on
the files selected for Linux amd64.

```text
client_server_test.go:186   TestProxyDial -> sendRecv
client_server_test.go:136   sendRecv -> WriteMessage
conn.go:770                 WriteMessage -> flushFrame
conn.go:606                 flushFrame -> maskBytes   [!appengine]
```

The last hop applies only when that body is built. Read the branch at
`conn.go:606` to check when masking takes place. A route shows a possible
source dependency. It cannot establish test execution or coverage.

Go roots are top-level tests in `*_test.go` with one `*testing.T` argument,
including simple import aliases. A changed Go test file includes itself.
Callbacks, function literals, interface dispatch and build selection can
all leave gaps. CodeFacts does not run Go or pick active files. Competing
definitions in a full checkout can block bindings visible in a single
build. Check `scan.go` for skipped files, scan limits and any
`build_combinations_skipped` before relying on an empty result.

`changes` uses the same [local HEAD comparison](#reviewing-changed-functions)
and limits as `explore`, including untracked indexed files. Only up to 32
eligible changes can be traced at once. An optional `path_prefix` filters
changes and keeps tests outside the prefix. Check `skipped_changes` for
unsupported indexed changes and `notice` for paths without current entries,
including deletions. Use Git for those paths. No test execution is required.

To see only the test paths, set `test_listing: true` (CLI `--list`).
`test_files` then contains strings. To inspect a nonempty page later, omit
`test_listing`, repeat the target and depth and pass `evidence_cursor` as
`cursor`. This starts with that page's first test. Full evidence may need
more pages. When reviewing every link, the default already includes them.

Python follows explicit modules in `import` and `from` statements under
the project root or `src`, with regular packages. For `from pkg import x`
only `pkg` is explicit. `x` may be an attribute. Conflicting module roots,
implicit parent loads, namespace packages and custom search paths can leave
gaps. JS/TS follows literal relative imports and re-exports (including types)
and direct unshadowed literal `require` calls. It checks unambiguous file
extensions, directory indexes and simple `package.json` main entries.
Build outputs, custom loaders, aliases and runtime resolution are outside
this model.

Test paths include `test`, `tests` and `__tests__` directories, JS/TS
`.test.*` and `.spec.*` files, and Python `test_*.py` and `*_test.py`.
These include helpers and guarded imports. Inspect source to determine
which names are used. A path alone cannot tell which tests a runner collects,
executes or covers. Read `scan.unresolved`, `scan.shadowed`, `scan.truncated`
and `scan.skipped_examples` before relying on an empty page. Work is limited to
2,000 files, 1 MiB per file, 16 MiB of source, 32,768 literal sites and
256 package checks. `max_depth` defaults to 3 and accepts 1 through 10.
Pages default to 20 test files. Request up to 250 explicitly. A byte budget
can shorten a page while keeping witnesses together. Repeat the request
with `next_cursor` as `cursor` to continue. Restart without the cursor on
`stale_cursor`. A partial scan can persist after the last page.

### Python tests that call a symbol

For a question like “Which tests call this method, including through a
helper?”, use `impact` with a Python function or method and
`detail=test_paths`. This opt-in view keeps the default symbol walk intact.

```json
{"symbol":"Client.send","file_path":"src/client.py","detail":"test_paths","format":"full","max_depth":3,"limit":20}
```

The CLI equivalent is
`codefacts impact Client.send --file src/client.py --detail test_paths --format full`.
A bare name may return several definitions. Select one by ID or supply its
file and definition line. On a rootless server include `repository_root`.

- Read `test_paths.tests` first. Each entry gives a file, definition line,
  name and one shortest chain **among the calls found**. For `steps: [2,3]`,
  read `test_paths.calls[2]` then `calls[3]` from the test toward the symbol.
  Calls can be shared by tests. Inspect the caller, file, call position
  (one-based line and zero-based UTF-16 column), destination and confidence.
  Source previews are optional. Check hashes in full or compact JSON.
- `static` uses indexed bindings. In auto mode a local Pyright server can
  verify a candidate token against one exact destination. These `semantic`
  steps last only for this response. Unverified candidates never form steps.
  With `--lsp off` only static steps qualify.
- Scope is limited to `test_*` functions at module level or directly inside
  `Test*` classes in recognized Python test files. The search stops at each
  such entry. It cannot establish collection, runtime dispatch or coverage.
  A name or import by itself provides no call evidence.
- Depth is 1–10 (default 3), with up to 50 tests (default 20), no cursor,
  and up to 64 provider checks. Inspect `reason`, `definition_checks` when
  present, `search_limited` and `result_limit_reached`. Increase `limit` for
  a clipped list or narrow the depth for a limited search. An empty result,
  including `no_verified_test_path`, leaves test impact unknown.

### Symbol impact

`impact` selects one confirmed symbol with `symbol` and optional `file_path`.
It traverses incoming stored calls, references, inheritance, implementations
and imports, plus outgoing stored members of containers. Every transition is
one graph hop; `max_depth` is 1 through 10 (default 3). `limit` bounds affected
entities to 50 (default 20), and edge work is capped at 5,000 occurrences.
Each affected entry includes distance, an original-direction witness and the
traversal direction. Import dependencies may reach a `kind: "file"` snapshot
anchor with a source hash; a snapshot alone supplies no invented line span.
Use `explore` with `file_path` to read a reached file anchor. File membership
is traversed only where the index stores that relationship.
`tests` selects reached test-associated symbols from those same witnesses.
The traversal flags distinguish exhaustion, depth, node and work cutoffs.

For methods, a file that imports the owning class can be affected even
if it never calls that method. When a Markdown page consists entirely of
three or more such direct ES imports with no associated tests, the
`file_imports` table gives each import location and resolution. Check
`es_type_imported_owner` for type-only imports. Call witnesses and
test selection keep their own evidence. JSON uses the usual
`affected` array.

In default Markdown, `review_page` counts displayed rows by evidence
level. Two calls in one test contribute two rows. Test association does
not establish execution or coverage. Empty `affected` and `tests` describe
the static walk alone. Read the review's own truncation and provider
scope before interpreting absence. Full and compact JSON keep the
individual facts, limits and source hashes.

Optional `review.sites` lists additional direct call lines omitted by shortest-witness
deduplication and, under `--lsp auto`, provider references matching a heuristic call.
File-scoped direct calls without an indexed enclosing function also appear
in the review. They do not create a file dependency or a test witness.
For Go methods, remaining review slots can show precise direct calls beyond
the affected-node limit and self calls marked `recursive`. These sites leave
the traversal and test selection unchanged. The same review can include
direct recursive calls to JavaScript and TypeScript methods. A clipped Go method review
prefers new source lines over more columns of an already represented line.
For additional indexed caller symbols, use `expand` with `section=callers`
on the definition ID, passing `next.callers` as `cursor` until exhausted.
Check confidence on each edge. File-scoped calls can be absent from this
section. The review has its own
`limit` and `truncated` flag.
On a fresh JavaScript or TypeScript snapshot without a successful provider
query, a conditional `lexical_this` site identifies a direct `this.method()`
token in the selected class. In a class expression, `receiver_line` identifies
the enclosing class expression even if it has no name. Only the same
body's instance method counts. Nested functions and other receivers do
not supply this evidence. Check for receiver substitution, overriding or
computed writes. For JavaScript a separate `jsdoc_parameter` hint locates a
call on a parameter documented as the enclosing class. `receiver_line`
identifies the tag. A stale annotation can point at another receiver.
For a named ES import, `javascript_prototype_this` traces a direct
`this.method()` call inside a function assigned through a local
`const p = ImportedClass.prototype`. Read `receiver_binding` for the
import, alias and assigned member, and `receiver_line` for the assignment.
Check module loading, later replacements and the actual value of `this`.
For an immediate `new Local(...).method()`, `javascript_commonjs_new`
identifies a literal relative CommonJS import of a directly exported
class. Its plain constructor can initialize separate data fields. The
called method must be on that class. This static lookup assumes ordinary
module loading. It cannot establish runtime execution or exclude external
patches. Aliasing the instance, returning another object or inheriting the
method falls outside this check.
For a CommonJS `super.method()` where a class or constructor was
passed to another call, `javascript_super_review` gives the extends
line, relative imports, classes and handoff. Inspect the helper before
assuming the prototype survived. This lead never expands callers or
tests. When there are more than 32 candidates, a verified source trail
can occupy the last candidate slot while the list remains truncated.
For a local `const` initialized by an imported CommonJS factory,
`javascript_factory_result` links a method token to a factory returning
a new instance. Inspect the receiver binding, the module export and any
mocks or replacements. For `const item = new Child()` in a CommonJS module,
`javascript_inherited_instance` traces a top-level binding to its local
class, the immediate `extends` clause, and a literal relative `require`.
The child must use an implicit constructor, ordinary methods, and a
file-level const receiver used only for direct calls. The parent must
declare the method itself and end its module with `module.exports = Base`.
A shadowed slot, visible prototype mutation, or escaped binding can hide
the lead. Check the parent, loader and later changes before relying on
dispatch.
The hints above do not add affected symbols or tests.
On a partial index, some file-local hints remain available. Check the
snapshot warnings before interpreting any missing cross-file sites.

When more than 32 definitions share a name, some member calls may have
no stored candidate for a method. If none of the requested JS/TS methods
has a candidate, a definition provider can check the original call tokens
against the selected declarations. Each result requires a single matching
definition at the exact name range. On a partial index, JS/TS ambiguities
in one file or across files can still show individually verified calls. An indexed
caller and declaration must both pass source validation. Check the reported
gaps and expect no continuation for these lookups.
Each displayed method is a navigation target, even when the provider returns
only one definition. Check `implementation_lookup` and the receiver source
before drawing conclusions about runtime dispatch. This evidence adds no
static edges or tests.

When a direct static call has no enclosing symbol, its source can be a
file. Such calls have no symbol to visit in a caller graph. Pass
`review.file_cursor` unchanged as `cursor` (CLI `--cursor`) with the same
target for more of these locations. Keep the first traversal and tests.
File pages do not infer test execution or add graph edges. Follow the two
cursors independently if both occur. Restart after source changes.
In Markdown, repeated test titles and receiver bindings can refer to a
previous row in the same table. Count data rows from 1. Each call keeps its
own source location and token column. Full JSON repeats the original fields.

For more JS/TS method evidence, pass `review.next_cursor` unchanged as
`cursor` (CLI `--cursor`) with the same method and repository. Keep the
initial response for traversal, tests and static sites. Later pages contain
only review evidence. With definition support, each page reopens a bounded
workspace and checks the next candidate tokens. An empty page can still
have a continuation. If a definition request fails after progress, the
cursor includes that position for another attempt. An interruption on
the first lookup yields no new cursor. A batch with no matches can
recheck empty replies
when the conditional hints did not fit. On mixed pages, definition matches
take priority and some hints may be omitted. Without a provider the cursor
continues conditional hints only. Restart without the cursor after a source
or candidate order change. Check `review.truncated` separately from
`traversal.exhausted`. No cursor does not guarantee full coverage.

A static or definition-checked JS/TS review site may include `test_context`
with the literal title, registration line and syntax (`test`, `it` or
`t.test`) of its enclosing callback. In Markdown, `test@50 title` refers
to the registration at line 50 in the call's file. This works on selected
test paths for a direct callback with a short, unescaped title. Check the
runner, setup and assertions in source. The location alone establishes
neither execution nor coverage and does not add a test to the graph.

On Python, `python_own_initializer` identifies a direct `self.method()`
statement in a subclass's `__init__`. CodeFacts checks the method on the
subclass and a single imported base with no further bases. A matching
name on the base, a visible subclass, conflicting writes or unsupported
class structure can prevent a binding. This rule does not resolve inherited
methods, method resolution order in general or runtime monkey patches.

Two other Python receiver bindings cover ordinary methods declared by
the calling class. `python_own_method` checks one simple base with a
known body, no constructor and no method occupying the target slot.
`python_generic_self` covers a narrow `typing.Generic[T]` base with an
explicit TypeVar. Both require a direct `self.name()` call and an
undecorated target. Visible overrides, writes, conflicting imports,
unsupported bases and Python source gaps can prevent these proofs.
They do not establish the runtime type of a different receiver.

Python semantic sites require an exact UTF-16 called-name range
(`match_kind=called_token`). When indexed, the enclosing `caller` includes
its definition line and `test_associated` records whether it is a test or
test helper. This flag stays in the review. It never adds a static test
witness. For JavaScript and TypeScript methods, a server with definition
support can make up to 64 definition requests per page for indexed call
tokens in already opened files. If more than 64 positions are eligible for one
method, a checked TypeScript annotation breaks ties after reference
membership and locality. When several methods share a name and there
are more than 64 calls to check, a receiver hint for any of those methods
ranks after references and before locality. Hints order lookups only.
The returned definition must still match the exact declaration.
If a first JS/TS page has more verified sibling calls than available
slots, it shows distinct target methods and caller files before repeats.
This only selects among checks already completed. Use
`direct_calls.next_cursor` to recheck remaining tokens.
`skipped` includes positions the server could
not check. A JavaScript or TypeScript review with candidate calls, or a
Python review checking calls to multiple same-file declarations, has
five seconds total for startup, references and follow-up checks. The
focused JS/TS reviews described below share a six-second budget. Other
queries keep their four-second budget. CodeFacts reserves time to stop the
server and recheck sources. If a definition request fails, the batch stops.
The attempted lookup counts as unknown and both `interrupted` in
`definition_checks` and `truncated` in the report are true. Completed
matches still have to pass source validation. CodeFacts asks typescript-language-server to use the semantic server during project loading.
A `call_definition` site requires one exact
definition range on the selected name. This can exclude a reference to a
sibling implementation or recover a token omitted by the reference search.
See `review.semantic.definition_checks` for checked, matched, other, unknown
and skipped counts. When present, `empty` counts null or empty definition
replies already included in `unknown`. If every checked definition was
empty, the semantic report flags this and suggests checking imports and
receiver types. For TypeScript, check that the workspace has the base
configurations named by `tsconfig.json`'s `extends` and uses the expected
`moduleResolution`. Missing configuration can change how imports such as
`./client` resolve to `client/index.ts`. This is a troubleshooting hint.
CodeFacts does not diagnose configuration errors or override project
settings. A successful request can still leave callers unresolved.
For ambiguous methods these counts live in `direct_calls.semantic`.

For a selected JS or TS method, `impact` with `detail: "context"` can
show which *other* methods the language server found on the first page.
In `review.semantic.other_definitions.examples`, each `call` is paired
with a `definition` in the current sources. At most eight examples fit,
or fewer if `limit` is smaller. `not_shown` counts omitted examples.
An alternative method can itself contain a call to the selection.
Compare `calls_to_selected[].method_line` and `method_column` with that
definition's line and column in the same file and source hash. The row's
`line` and `column` identify the inner call. Lines start at 1 and UTF-16
columns at 0.

For example, in node-tar at `bef7b1e`, looking up `warn` in
`lib/warn-mixin.js` can lead to `Unpack.warn` in `lib/unpack.js:232`.
The call to `super.warn` at line 236 points back to the selected method.
Read the body to see how the arguments can change. These examples do not
establish runtime dispatch, expand the graph or select tests. There may
be other paths even when the list is empty.

If any TypeScript definition lookup returns null or an empty list,
`semantic.project_config` can identify a simple `extends` package missing from the root
`node_modules`. It includes a hash and JSON pointer into the root
`tsconfig.json`. This checks strict JSON up to 64 KiB, with no dependency
installation or config changes. Other configs, parent directories and
alternative resolvers can still work. Some definitions can succeed while
others remain unresolved. The observation changes no call evidence or
provider status.

For an initial `impact` with `detail: "context"` on a fresh, selected
TypeScript method, `review.semantic.node_resolution` can give up to eight
**conditional** examples. These are precise call tokens where the project
returned no definition and there was no indexed annotation hint. When
the root package gap above persists and the server advertises
`typescript.tsserverRequest`, CodeFacts can retry them in a temporary
in-memory project using the same opened documents as roots. This assumes
strict ES2018, CommonJS and Node module resolution. A different resolver,
path mapping or `moduleSuffixes` can change the target. Check the real
project before acting. Each example needs a unique definition at the
exact selected method name and a rechecked source hash. These examples
remain separate from provider matches, graph traversal and tests.
`checked` and `truncated` describe the optional retry only.

The check runs last in the same server process, with automatic type
acquisition disabled for the external project. It uses spare definition
slots inside the existing deadline and at most 1.4 seconds of provider
time. No config or package is written. An older server or a lack of time
or evidence can omit the entire field. The default `facts` skips this
check. Use `--lsp off` to disable all optional provider queries.

If a TypeScript page has only empty definition replies, the server may
still know where an import leads. On the first page, one unused check
can inspect a relative named import from the receiver annotation.
`semantic.import_check` appears only when the server points to the exact
directory containing the index file used by that hint. Check the listed
import and the project's configuration. Navigation to a directory alone
cannot establish a configuration error, an unresolved import or a call.
The check uses at most 100 ms of provider time inside the existing deadline.
It never changes the workspace or the call counts.

A `typescript_declared_field` row points to a direct `this.output.put()`
where the class declares `output: Sink` and assigns it once in the
constructor. `field_evidence` locates the declaration and `assignment_line`
locates that assignment in the same file. The value can come from options
or dependency injection and can be replaced later. Check the assignment
and the actual receiver. This is conditional evidence only.

A `typescript_chain` site traces up to three calls on a typed receiver
or the enclosing class's `this`. For `item.mark().save()`, check the
starting binding and `via` for the `mark` token and its declared return
type in the target file. Each step must return `this` directly or delegate
to one private helper that does. Calls through aliases, arbitrary
factories and untyped callbacks may be absent. Check actual arguments,
overrides and mutations. The chain only supplies conditional evidence.
The static graph and test selection stay unchanged.

A TypeScript review may include `typescript_parameter` and
`typescript_readonly_field` sites if no provider is available, semantic
checking is off, or the server returns an empty definition for that
exact token. A different, ambiguous, malformed or skipped
lookup cannot qualify through this rule. Semantic rows take priority.
CodeFacts follows a simple annotation on a parameter, a destructured
readonly field or a direct readonly field such as `context.client.put()`.
A later call with a plain spread such as `forward({...context, name})`
can preserve a lead on an already extracted `const {client} = context`.
A direct assignment to a different field such as `context.count = 1`
can preserve this hint too. Dynamic keys and replacements of the receiver
or its field still block it. No binding is inferred inside `forward`.
A supported single
base interface can supply the field type. CodeFacts checks local
declarations and named relative imports
against indexed files. For example, if `c: Child` calls `c.put()` and
`class Child extends Base` declares no `put`, the binding can name both
`Child` and `Base.put`. This follows one direct extends clause within the
declaration file. Visible overrides, parameter properties, ambiguous
keys and writes can suppress the hint. `receiver_line` and `receiver_binding` locate the annotation
and its declarations. Full JSON includes `field_evidence` for intermediate
fields. Markdown refers repeated bindings to the first matching row.
Structural typing, custom module resolution, mutation and overrides can
change the actual receiver. These conditional leads never populate
`affected` or `tests`. They only cover existing heuristic candidates.
The review inspects at most 50 such sites, 32 source files and 1 MiB total.
An empty list cannot establish that there are no callers.

If the provider also supports implementation lookup, matched tokens can
include `implementation_lookup`. CodeFacts checks these after definitions
within the same deadline, reserving time for cleanup and source checks.
If an implementation lookup stalls, later ones are skipped. Only definitions
that still pass source validation are returned as semantic matches.
`multiple` means the provider found alternatives. For an ambiguous script
query, `implementation_lines` can list their declaration lines in `matches`.
The list requires every returned range to match a method name in the same
verified file, with unique start lines. The `target_id` is the definition
reported for the token. It may be just one member of a union. Check the
receiver and the alternatives before changing an implementation.
`one_returned` describes a single result and does not prove unique dispatch.
`unknown` includes incomplete or skipped lookups. These labels never add
dependencies or tests.
Line-only providers use `match_kind=same_line` and leave the caller
unspecified. Module-level sites may also lack an enclosing symbol.
When at least one candidate matches the provider,
up to eight further unresolved receiver lines with one indexed candidate may
appear as `heuristic` after the matches. They can refer to unrelated external objects. Check the
confidence on each site. A line can contain
multiple receivers. A semantic match does not prove dispatch, and a missing
match does not rule it out. These sites never seed traversal or test selection.
When the static walk is exhausted with no affected entries, Markdown can
group consecutive review sites by file, confidence, extractor, match kind
and test association. Each row gives the call line, zero-based UTF-16
column or range, and caller with its definition line. For conditional
bindings, `B1@55` gives the first binding in that group at line 55.
Another `B1@62` reuses its text at line 62. Numbers restart at every
group heading. Use `format: "full"` for self-contained evidence per site.

Use `impact --detail context` (MCP `"detail": "context"`) on a selected
Python, JavaScript, TypeScript, Go or Rust method to inspect the receiver
at direct call positions on the initial page. The default is `facts`.
The receiver can be shown for an exact semantic call token (`called_token`
or `call_definition`). A `same_line` reference cannot identify a receiver.
For ambiguous methods in one file on a fresh snapshot, each snippet
keeps the original site’s `target_id` and confidence. Join the ID to
`matches`. Multiple competing IDs for one position suppress its snippet.
There is no automatic selection or impact traversal.
Match each spelling such as `ctx.client.send`, `open(…).send` or
`Version::parse` to its original row by file and position. Spelling
alone does not identify the implementation. Dynamic keys, optional
calls, large files and complex receivers may have no snippet.
For Python, `client.send @18 client = Client(…)` gives the
local assignment line. The optional origin can also be a single field
assignment in `__init__`. `isinstance_line` and `isinstance_syntax` can point
to a nearby `assert isinstance(receiver, Class)` with simple names. This
records source spelling only. Assertions can be disabled, names can be
shadowed and other code can change the object. An inline constructor may have one nearby
same-name call marked unclassified. Check the surrounding source for
both calls. Neither spelling nor proximity establishes dispatch.
Arguments are elided. Positions use one-based lines and zero-based
UTF-16 columns. `receiver_context` checks up to eight caller files within
512 KiB total and 256 KiB per file. The first 20 positions share the
budget across their files. When you explicitly raise `limit`, JavaScript
and TypeScript can show up to 50 distinct snippets, using remaining
bytes for later files. Other languages keep a 20-snippet cap. Direct
static witnesses come first. Markdown can put the receiver syntax next
to a checked call and use page-local labels such as `M2` for a target.
For a follow-up query copy its exact ID from `matches`. `omitted` counts eligible positions
on this page without snippets, including unsupported syntax and size
cutoffs. A missing origin does not imply an unbound name.

With no earlier sites or successful provider, context also extends the
eight-row conditional Python review below to at most `min(limit, 20)`.
It can add a call via zero-argument `super()` with one earlier local base
or a construction in a top-level function. Check the actual method
resolution order and runtime replacements. These sites never change
graph traversal or test selection.

The review uses its own `limit` and `truncated` flag. Check `review.semantic`
for provider status and workspace omissions. Use `--lsp off` to prevent provider
launches. When calls point only at Python overload declarations, the implementation
can use their candidate lines after validating the overload family against source.
If there are no review sites and no successful provider result, Python
methods can show up to eight `conditional` sites marked `python_receiver`.
Check `call_position` (one-based line, zero-based UTF-16 column) and
`receiver_line` in the caller file. It points to the class for `self`, the
import for a single base used by `super()`, or a direct assignment to
`self.field`. A relative import can cross package levels. The selected
base can itself inherit from one module-qualified class. Verify the method
resolution order on the actual instance. The assignment can be outside
`__init__`. Verify that it ran, the import resolves to the selected file
and nothing overrides the method.

A top-level function that constructs a local object through an explicit
package re-export can show a `python_constructed` site even without a
language server. For `import pkg as api`, `s = api.Signal()`, then
`s.send()`, check the call, the assignment, the import and the
`pkg/__init__.py` line in `receiver_binding`. This bounded check needs
a complete index and a unique import path. It skips observed replacements
and escaping receivers. Verify the runtime import, object construction
and any dynamic changes. A test file here identifies a place to inspect,
without extending static traversal or asserting test coverage.

On a complete index, a conditional row can also trace a copied field like
`self.input = api.Box().slot` to a later `self.input.read()` in another
method. Look for the assignment line, package initializer, field origin
and optional factory in `receiver_binding`. This requires a single module
import, a no-argument construction and a direct assignment in the owner
initializer or its setup method. Check that the outer setup actually ran.
All contributing sources share the review file budget. A test caller
stays a lead and adds nothing to `tests` or graph traversal.

When that review would be empty, a `python_override` row can identify
a direct `self.method()` in a caller inherited from a single base class
in the same file. For example, a parent serializer can call a different
formatter on a subclass instance. Check `receiver_line` for the subclass,
the inherited caller and the concrete receiver at runtime. This evidence
is conditional. It does not change graph traversal or test selection.
Multiple inheritance, class decorators and longer chains are skipped.

With room left after these rows, `python_constructed` can point to a
local constructor assignment or an inline call like `Client().send()`.
This includes assignments inside a top-level `with` block and calls after
a direct assignment within the same `for` body. An unrelated lambda
or a decorator factory with literal arguments need not hide local calls.
Verify the declared body actually runs. These additional sites fill
unused slots after earlier evidence and use the same eight-row cap.
The check can follow an explicit class import or
`from package import module` with an empty indexed package initializer.
For fields assigned in the same file as the selected class it also
checks a single subclass that inherits the method unchanged. For
example, `self.cache = Temp()` followed by `self.cache.get()` can be
a conditional site for `Cache.get` if `Temp(Cache)` inherits `get`.
Check the construction at `receiver_line`, import or class location in
`receiver_binding`, and actual runtime replacements. A constructor
may fail or return another type. These rows share the same review budget
and never create confirmed callers or select tests.

This bounded check considers the same file, package siblings and named
importers. It checks at most 48 candidate calls in eight caller files.
Each external caller file can use up to 64 KiB. A definition file larger
than 64 KiB can use up to 128 KiB, leaving room for at most seven external
files. Check `review.truncated` before interpreting an empty result.
For a comprehension with one ordinary loop, the iterable sees the outer
receiver even if the loop target reuses its name. A call on a loop
variable in the body does not establish an outer `self` binding.
A partial index stays partial. These hints do not add graph edges or tests.
For Rust trait implementations on a fresh index, when no semantic site was
returned, `review.sites` can include up to eight `conditional` receiver hints.
Check the call position and `receiver_line` against the local initializer or
inline adapter. `receiver_binding` lists compatible indexed declarations.
This checks simple associated factories and a single default trait adapter
returning a wrapper over `Self`. A row with `assertion` locates a direct operand
of a statement-level `assert!`, `assert_eq!` or `assert_ne!`. It assumes standard
macro behavior. A new plain local binding can supersede a previous one in
the same block. At the eight-site cap we retain a first operand from separate
functions before repeats. A differently named
macro definition does not by itself hide these sites. Check the enclosing
scope and any custom macros. The review
does not expand macros or inspect formatting arguments for calls. It can skip
an entire search if more than 12 indexed function bodies match the assertion
and method tokens, or when the caller file exceeds 64 KiB. A standard assertion
can also be skipped when another indexed symbol shares its name.
Imports, overloads, feature flags and trait selection remain uncertain. For repeated type names a factory hint
requires a matching type, both impls and a calling function at the outer
level of one hash-verified file of at most 64 KiB. Large bodies and complex
flows can be skipped. An empty review does not rule out callers. These rows
never enter the dependency graph, affected results or inferred tests.
After normal refresh, the same service may reuse these hints for up to 16
methods within the same repository and index generation.

For a Python method with heuristic callers but no direct review sites, a successful
provider lookup may trigger one more lookup on a single direct base method.
This requires a simple earlier class or an explicit relative sibling import.
Check `review.contract` for the base definition and provider status.
A `base_contract` token is a conditional lead. An unshadowed `super()`
call in the child can appear separately in `review.contract.base_calls`.
It bypasses the selected override under normal Python lookup.
A `python_override` witness can accompany semantic calls at other positions,
or explain a conditional parent token. Verify the concrete receiver.
All rows share the review limit. Inspect `review.truncated` for omissions.
Aliases, multiple inheritance and possible shadowing can prevent this lookup.
The call occurrence key now preserves distinct tokens on the same line.
Opening a 0.5 index requires one rebuild. Use separate `--state` files for
older binaries and this version because the SQLite uniqueness key changed.

For CommonJS objects, `delegation.sites` may connect a literal
`delegates(...).method(...)` declaration to an exported method and its
`Object.create` wiring. Each site identifies both supporting files and
their hashes. This conditional evidence remains outside static paths,
affected symbols and test selection. Check the runtime object for overrides.

The graph excludes heuristic and unresolved bindings, and static extraction gaps or
runtime dispatch may omit dependencies. Go uses static Tree-sitter facts;
unknown receivers retain heuristic confidence. For a local pair such as
`x := New()`, `y := x.Begin()`, `x = y.End()`, the analysis checks that both
methods are declared on the concrete owners and the last result returns
to the original owner. Both declarations must be in one block. Captured
writes, shadows, ambiguous declarations and unsupported assignments
block this inference. The check covers at most 32 writes and eight distinct
return constraints, including updates on the original receiver. Test association includes
helpers in test files and does not imply a runnable test list.

`search` accepts optional `kind`, `path_prefix`, `scope`, non-negative
`offset`, and `detail`. `detail: "facts"` is the compact default. For a single,
bounded structural exploration, use `detail: "context"` with an optional
`context_limit` from 1 through 3: the regular `results` array remains unchanged
and a separate `context_entries` array adds the verified definition excerpt plus
direct static callers, callees, references, and test-associated symbols for the
highest-ranked candidates. Each excerpt is capped at 4 KiB and is returned only
when its current on-disk file hash still matches the fact evidence; otherwise
the entry states that the source changed during the query. A mixed query that
contains an exact CamelCase, PascalCase, or snake_case identifier ranks that
confirmed identifier ahead of broad FTS matches. Two-identifier queries such as
`Router dispatch` put exact callable matches before the named container,
including lowercase members. Exact whole-query names retain priority; same-name
candidates remain distinct, and ordering alone does not establish membership.
`outline` accepts `kind`,
`scope`, and `offset`. `scope` defaults to
`top_level`, which suppresses variables declared inside functions or methods;
use `scope: "all"` for implementation detail. Both return an opaque `next_cursor` when another
bounded page exists. Supplying that cursor prevents mixed-snapshot pagination:
if source changes between pages, the server returns `stale_cursor` and asks the
client to restart. `next_offset` remains available for legacy clients, but it
cannot provide that snapshot guarantee. `path` accepts `from_file_path` and `to_file_path`
to distinguish same-named symbols. For a Go file, a unique function or method
can be selected over same-name variables and type aliases in that file.
In JS and TS a unique callable in the specified file also takes precedence
over unrelated local variables.
Multiple callables stay ambiguous. Explicit IDs and lines take precedence.
If the shortest confirmed path is longer
than the requested response limit, it returns `path_too_long` with its length
instead of sending an oversized path or claiming that no static path exists.
For a successful path, `relationships[i].evidence` locates the static call
from `path[i]` to `path[i + 1]`. A hop can also carry a `call_position` and
`receiver_binding`. These describe the indexed expression. A callback may
never execute, and dispatch may differ at runtime. In Go, calls inside a
function literal are excluded from paths out of its enclosing function.
This also excludes immediately invoked literals. Inspect
`call_scope: "go_func_literal"` in caller, callee and impact evidence for the lexical
owner. On a miss, `nested_calls_excluded` counts nested calls skipped
during the search, including calls unrelated to the requested destination.

JS and TS calls inside nested functions are excluded as intermediate steps.
A direct static call inside a callback may be shown with a `scope_note` when
no other path is found. Its source symbol identifies the lexical owner.
Check how the callback is registered and invoked. In Python, paths through
the enclosing function exclude calls in lambdas, generator expressions and
function signatures. A generator may never run, and a default argument is
evaluated when the function is defined.

The default MCP profile can answer the same question with `expand`.
For example, in gorilla/mux a router's `Host` calls a route's `Host` before
reaching `uniqueVars` through `addRegexpMatcher`.

```json
{"symbol":"Host","file_path":"mux.go","to":"uniqueVars","to_file_path":"mux.go"}
```

With `to`, the response contains the path only. Use `line` inside
`file_path` or `to_line` inside `to_file_path` to narrow a declaration.
Pass an exact ID for an ambiguous endpoint. The limit counts nodes.
Omit section filters and cursors. A missing path includes the visited count
and `search_limited` for the graph visit bound. Even a completed search
can miss unindexed or dynamically resolved calls. Use `format: "full"`
if an intact path exceeds the Markdown or compact text budget.

When available, `relationships[i].call_source` shows the entire source line
at that step, excluding the line ending. The line is checked against the
file hash. Read the surrounding code to check its conditions and arguments,
especially for multiline calls. Static and checked paths use the same
preview limits of 384 UTF-8 bytes per line, 2,048 bytes per route and the
first eight distinct call files up to 2 MiB each. A long or unverified line
is omitted. Compact and Markdown `expand` may omit previews to preserve
the path within the response budget.

For Python, JS and TS, a completed static search can return `no_static_path` along
with a separate `checked_path`. For example, to investigate whether two
methods in different files are connected, send `expand` these arguments.

```json
{"symbol":"begin","file_path":"entry.ts","to":"finish","to_file_path":"sink.ts","limit":6,"format":"full"}
```

With `--lsp auto` and a local `pyright-langserver` for Python or
`typescript-language-server` for JS and TS, the fallback uses candidate names to choose which call tokens to check. Each `semantic`
step must resolve to a single matching declaration at that exact token.
For a call destructured from CommonJS, the index must first match a
specific module, shorthand export and local declaration. A possible
external replacement can leave it marked `? check import` in an outline.
A fresh exact definition can corroborate the name but cannot rule out
replacement at runtime.
Read `checked_path.path` and `checked_path.relationships` together. Each
step includes a source line and confidence. A `static` step comes from the
index. When the index is partial, every step of a checked path requires a
fresh semantic match. Additional definitions may be missing.

The check considers up to five hops, 768 source symbols and 8,192 candidate
pairs. It can check up to 64 call sites against 128 targets in one six-second
session, opening at most 64 documents and 2 MiB of source. When present,
`path_check` reports limits, provider outcome and checked sites. Missing
dependencies, incomplete project settings and dynamic dispatch can change
the answer. A checked path establishes neither execution nor shortest length.
It lasts for one response and cannot seed impact traversal or test selection.

With an ambiguous source and one resolved destination, a query with
two bare Python or JS/TS names may return `caller_routes`. Check each
`routes[].path[0].id` against `matches` before using the route. The reply
stays ambiguous. No source is chosen. For example, two classes may define
`begin`, with only one having a visible call to `finish`. An exact
definition match can still refer to a base class overridden at runtime.
Specify an exact source ID to investigate that declaration.

At most 32 source matches share the search and definition budgets above.
Up to four routes to the same declaration are shown on a fresh index.
`limited`, `caller_route_check` or `routes_omitted` can indicate incomplete
results. Absence never rules out other paths. File, line, qualified
and ID queries bypass this supplement. With LSP off only static steps
can appear.

For Python paths or `checked_callees` across files, CodeFacts can use up
to eight remaining requests in the same 64-request budget to inspect
simple receivers or a single named base of `self` or zero-argument
`super()`. If the selected class is
declared in a module-level conditional, `receiver_checks.excluded` links
the call to the guard and the class. Verify the active branch before
following that call. See `path_check` for a resolved source, or
`definition_checks` in `checked_callees` and under `caller_routes` or
`caller_route_check` for alternatives. Lines start at one and UTF-16 columns at zero. A missing
warning never proves the receiver is fixed.

Use `--lsp off` to skip the provider. When it is disabled or unavailable
and the static search finishes without a path, `source_review` can show
up to five `self.method()` or `this.method()` lines from a single class.
For example, ask for `symbol="Client.get"` and `to="Client.send"` with
the same file for both endpoints. Check each caller, call position
(one-based line, zero-based UTF-16 column) and local declaration against
the source. These matches are conditional. An override or a write to the
receiver could change dispatch. The result stays `no_static_path` and
supplies no edges to impact or test selection. A provider rejection cannot
trigger this fallback. The review needs a fresh index, an unambiguous
top-level class, a clean parse of at most 256 KiB and 768 methods in the
file, and complete lines of at most 384 bytes. It skips nested callbacks,
computed calls and ambiguous slots. Empty results do not rule out calls.

In the default MCP profile, `explore` locates source and `expand` and
`impact` inspect symbols. With `--tools all` or direct CLI, `search` accepts
a symbol or code term and `map` gives an overview. FTS query words are prefix
matches joined by AND, so use short code terms rather than full questions. If no facts match,
shorten to one distinctive term or use ordinary text search to discover an
identifier. Request `detail: "context"` when the definition and its direct
relationships are needed together.

`map.unresolved_references` reports the count plus at most 20 source-backed
unresolved import/reference samples. It describes a static-analysis gap; it
does not establish that a target is absent at runtime.

`expand` includes a verified, 4 KiB-bounded definition excerpt
for its single resolved symbol in the overview (`section: "all"`). Check each relationship's confidence: receiver
calls without type binding remain heuristic candidates, including when only one
same-named definition exists. Semantic references retain their separate
availability/status contract.

### Interpreting relationship evidence

JavaScript `javascript_imported_super` and TypeScript `typescript_imported_super`
identify a direct `super.method()`
in an exported subclass. It requires a direct relative import of the base
class and a single ordinary instance method on that class. JavaScript
requires an explicit relative `.js` or `.mjs` class import. The class
can be exported inline or by a later `export default ClassName`.
The immediate parent must define the method itself. It may extend a
relative class import, but this lookup never searches past that parent.
A method of the same name on the child does not change it. A TypeScript
abstract base can provide the concrete method body. Abstract signatures
and fields do not qualify. The check excludes competing indexed modules
and detected prototype changes. It
assumes ordinary relative source resolution. Runtime patching, custom
loaders and hidden modules may change dispatch. It does not imply that a
particular subclass instance reaches the call.

For JavaScript CommonJS, `javascript_commonjs_super` identifies a direct
`super.method()` on an immediate parent. Both files must export a local
class via `module.exports`. The child names the base with a top-level
`const Parent = require("./base")` or an explicit relative `.js` file.
A single top-level `let` initializer also qualifies if its only other
use is the identifier in `extends`. Reassignment, aliasing, shadowing,
destructuring or a second use disqualifies it. This does not make other
`let` values proof of construction.
Reading a separately assigned scalar lookup table on the subclass
can retain a super binding. This requires a single ordinary object or
array literal and a fallback lookup, direct assignment to an instance
field, or a for-of loop. The super check distinguishes Object.keys on
a local identifier and Object.assign into a fresh data object from a
write to an existing target. Aliases,
computed writes and accessor tables do not qualify.
The static check requires a unique module and an own instance method.
For a method inherited through an intermediate class, the
`javascript_commonjs_ancestor` binding shows the relative imports,
classes and lines, up to four links from the caller. The first own
instance slot stops the search, including an accessor or ambiguous
declaration. Static class methods live on a different object.
A class passed to a helper or an exposed constructor argument
can give a `javascript_super_review` trail only. It cannot add a
static path or test. A top-level registration may also pass a flag or
a flat array of flags. Where an exported class has a further parent
loaded via `const Base = require("./module").Base`, its own method
can appear for review with the unresolved parent's import line.
The lookup stops there. Neither case extends construction evidence.
Both checks exclude computed calls, missing declarations, ambiguous
files and detected writes to the selected prototype slot. A lexical
arrow inside the instance method keeps its home class. A nested class
has its own home. Check external loaders, mocks and runtime patching
separately.

Use CodeFacts for definitions, static callers/references, test-associated symbols
and cross-module navigation. For an unfamiliar repository, use `explore`; for a
known symbol, `expand` can be the first request. A direct caller is one graph hop,
not a promise of resolved receiver types. Check each relationship's `confidence`
and `resolution`: an unbound receiver can produce same-name method candidates,
even when only one such method is indexed. Exact symbol IDs disambiguate the
selected definition; they do not prove the receiver's runtime type.

When a method has a supported receiver, `receiver_binding` names the rule.
`call_position`, when present, is the called token's one-based line and
zero-based UTF-16 column. Member-call witnesses point to the method name
even if its receiver begins on an earlier line. In `expand`, static calls
precede heuristic calls, with stable ordering within each group.

| Source | Examples of static evidence | Limits |
| --- | --- | --- |
| Python | Ordinary `self`, simple constructions and typed parameters, explicit single-hop package exports, and selected single-write fields | Rebinding, inheritance, decorators and dynamic replacements can prevent a match. An annotation describes a declared type. |
| Go | Concrete receivers, parameters, local literals and type assertions, unshadowed `new(T)` and `make`, direct and promoted fields and methods, same-package factories, selected instantiated struct and generic factory results, grouped package variables, named scalar constants, indexed array/slice/map values and newly declared range values | Requires a unique supported binding. A typed field in a direct local subpackage needs a matching root module and package. In files with dot imports the local factory rule requires a unique, non-generic package function returning one supported type. An explicit generic struct can appear in a field, method result or collection element. A type parameter alone does not identify a method owner. Promoted fields and methods require a unique shallowest path through known concrete embeddings (up to 64 paths). Files with a basename starting in `_` or `.` cannot contribute package calls or shadow live Go declarations. Indexed files remain navigable by path. Competing fields, opaque siblings, interface dispatch, workspaces and nested modules can prevent a match. |
| Rust | Inherent methods on a compatible `self`, a local constructor or a typed field, plus explicit library imports in direct child modules | External receivers, competing trait methods and conditional builds can leave candidates. |
| JavaScript, TypeScript and TSX | Lexical `this`, selected TypeScript function-local classes whose computed keys resolve to symbols, local constructions, relative default class imports, direct named static imports, selected private fields initialized by imported classes or empty subclasses, and a TypeScript module that only imports a named class and exports a single const instance | An imported override, an unknown computed write or an incomplete snapshot can block a proof. Some symbol keys, separate fresh local records and private implementations can be distinguished from writes to the method. |

In a single JavaScript or TypeScript class, a write such as
`this.cache[key] = value` can leave `this.flush()` statically bound.
The constructor must initialize the cache directly with `{}` or
`Object.create(null)`. The check tracks both the cache slot and the method.
A consuming module that replaces either can retract the binding. This
narrow rule handles literal relative imports and selected forwarding
modules. Unresolved dynamic loads, external mutation and arbitrary runtime
aliases remain outside its scope. Only the direct call on `this` gains a
binding. A call through `this.cache[key]` remains unproven.

For a local TypeScript `const out = new Sink()`,
`typescript_local_constructor` identifies calls on that instance.
`typescript_local_argument` follows direct arguments to named, unexported
helpers in the same file. For example, `new@9, parameter@17` links
the construction line to the helper parameter. Every supported input
must lead back to that same construction. A second source, alias,
unresolved helper use, escape or possible override can prevent the
binding. A parameter type alone cannot establish this path.

Go selectors can cross a unique embedded field at the shallowest
matching depth. A field and a method at the same depth compete. A
concrete type assertion can identify the first result in `p, ok := x.(*T)`
without proving `ok`. An existing interface variable keeps its static
type. CodeFacts can also follow simple typed handoffs, including
`for p := c; p != nil; p = p.Parent()` when the declared return type
agrees. An unwritten named value result can identify its declared
receiver. A fresh element read in an `if` initializer has its own scope.
Inside a generic function, `q := Create[T]()` can identify the method
on `q` if a unique local factory has a concrete return type. The same
holds for `make(Queue[T], n)` when `Queue` is a named collection. A
factory returning a type parameter or an interface does not suffice.
A field such as `groups [][]*Member` needs two value accesses before
CodeFacts identifies `Member`. It can follow both indexes in
`b.groups[i][j].Send()` or both values of nested range loops. For
`pending *[]*Member`, use the dereference shown in the source, as in
`(*b.pending)[i].Send()`. Map keys and an intermediate slice cannot
establish the element's method.

For a fresh Go map read such as `item, ok := cache.entries[key]`,
`item.Send()` can resolve to a method on the declared value type. This
also applies inside `if item, ok := cache.entries[key]; ok { ... }`.
The second result is a presence flag. The binding does not say that the
lookup succeeded. An existing interface variable, an uncertain element
type, or a change from map to slice prevents this inference.

A named field of an anonymous Go struct can supply a concrete receiver.
For `items struct { queue *Queue }`, `c.items.queue.Len()` can reach
`Queue.Len`. Both selectors are checked again after a declaration edit.
Embedded fields and uncertain receiver types remain unresolved.

For a field such as `children Rows[*Node[T]]`, indexing the field or
ranging over its values can reach `Node` when `Rows[E any]` is defined
as `[]E` or an array of `E`. The container has its own methods. A bare
type parameter does not identify an element's receiver. Changing a
sibling declaration can withdraw the binding.

For clipped Go methods, `impact` favors additional source files and
non-test callers over repeated lines in its supplemental review.
The traversal and test lists keep their order. To inspect remaining
symbol calls, page through `expand` with `section=callers`.

For Go, a binding such as `go_field [go1.18]` refers to the source under
its build constraint. CodeFacts can match files with the same simple
positive release guard or single tag when the modern and legacy build
lines agree. This includes earlier release tags such as `go1.8`. A method
binding under `[!mobile]` applies only if that file is built. An unguarded
caller cannot assume which of two gated bodies is used. A file guarded by
`!js` can exclude a competing `transport_js.go` or `transport_js_wasm.go`
because that sibling requires `js`. A filename alone never chooses the
receiver. Unknown suffixes remain possible competitors. CodeFacts does not
select a build from the host or the module version. Unreadable
package inputs can retract a receiver proof until a complete refresh.

A bare call such as `flush()` needs a visible function body in the same
package and directory. Local shadows, competing declarations, dot imports
and test-only definitions in production calls can block the link. With
one guarded body, `go_package_function [!mobile]` records its condition
even if the caller has no guard. This assumes a well-typed build. A path
can combine positive Go release tags with one simple tag. Different
simple tags can suppress an otherwise possible route.

In an external Go test package, `go_external_test` follows an exact import
of the package under test, including an explicit import alias. For example,
`r := mux.NewRouter()` followed by `r.NewRoute().Match(...)` can bind through
two concrete return types. The same check can start from a qualified type
or literal. It requires a root `go.mod`, the root package or a direct
subpackage, and an exported method. CodeFacts skips this proof for a root
`go.work`, nested modules, ambiguous declarations or unknown receivers.
It does not invoke Go, fetch modules or evaluate the active build.

For direct Go calls such as `Red.Print()`, `go_package_constant` means a
single package constant has a named scalar type with a value method. A group
can repeat a typed initializer. Each plain-name alias must resolve uniquely
within eight constant declarations. Pointer methods, parameter shadowing and
unsupported expressions cannot establish this binding. The immediately
chained call in `Red.Shade().Print()` can bind through `go_method_result`
when the first method has no parameters, returns a single named value and
both receivers support the selected value method.

For ES modules, a static import depends on the actual import clause and
the requested top-level export. A named import does not imply a dependency
on every other export or on a nested local with the same name. An imported
type can identify a class declaration without establishing a method call.
The resolver does not run a bundler or evaluate module initialization.

For JS and TS, an identifier call such as `send()` requires a visible local
function or a matching import and export to enter a static path. Selected
bindings include a default import retaining the function name, a named
export list, an explicit forward and a single level of wildcard exports
whose siblings can all be inspected. One global match without an import
can remain an `unresolved_import` hint. A local reassignment can revoke
the binding. A nested parameter shadow is scoped to its own calls.
Call positions count UTF-16 columns from zero on one-based lines.

For CommonJS, assigning a single local function to `module.exports` differs
from exporting `{send}` and destructuring it in a consumer. A dynamic load,
an unreadable script or an escaped export object can prevent verification
of the destructured binding even if every identifier has a unique name.
These checks describe source bindings, without evaluating the loader,
module initialization order, runtime replacement or test coverage.

Additional JS/TS proofs cover selected CommonJS class imports, local
`super` calls, private TypeScript methods and a short-lived `const` created
from a named class import and used immediately. A direct call on the
allocation such as `new Parser().read()` can use the same guarded
constructor binding. Ambiguous bindings, unknown
writes and overriding implementations can block a proof. A direct call
through a closed local record such as `const x = { run: () => 1 }; x.run()`
can stay unresolved without suggesting unrelated class methods in
`expand`. Escapes or later writes can restore the need for a manual check.

In JS and TS, a direct `this.#run()` can identify a single private method
in its enclosing class. The same spelling in another class is unrelated.
A private field or getter can return a different callable. A decorated
private method can also change, so its lexical site is a candidate only.
An arrow field can own a call without proving who later invokes the field.
For supported `for (using … of …)` loops, call sites keep their original
coordinates. There is no inference about resource disposal or execution.

In TypeScript modules, a direct `Object.defineProperty` with a plain data
descriptor and one literal key blocks that key throughout the file. Other
own `this` calls can still resolve. This exception does not establish an
imported or constructed receiver. A computed key, an indirect write,
shadowing `Object` or replacing a prototype can prevent the match.

In TypeScript, two top-level functions may each construct a local
`const worker = new Worker()`. A direct `worker.run()` in each function
can bind independently. A same-named parameter elsewhere does not supply
evidence. A shadow, escaped local or replacement constructor can prevent
the match. An unrelated computed getter need not hide `this.run()` on a
separate, module-local class constructed into a private field. Neither
rule supplies constructor evidence to an importing module.

A concrete method on an abstract class can still have a `lexical_this`
review site. If the parser inserts a missing comma between an overload
and the same generator implementation on the next line, only the
conditional review can use this recovery. Other syntax errors still
block recovery. Check subclasses and runtime replacements before relying
on the call.

For TypeScript, `this.run()` can resolve to the class's own implementation
on a directly exported subclass of the unshadowed platform `EventTarget`.
Another class extending that same base can have its own `run`. The rule
does not resolve `other.run()` or infer an inherited implementation.
Selected relative re-exports and subclass chains can invalidate a JS/TS
binding when a downstream file replaces a method or changes a prototype.
An uncertain path can suppress a match. Dynamic aliases and runtime
replacements still require source or runtime checks.

When a file-scoped Go `impact` query matches several declarations with
the same name, the status stays `ambiguous`. Only functions and methods
contribute call sites, even when a constant shares the name. If you know the receiver,
use `FlagSet.Parse` to exclude calls to package function `Parse` from
the page. For fewer than 50 matches,
`direct_calls.sites` can show static calls to individual declarations. Each
`target_id` identifies an entry in `matches`. The sites share one round-robin
`limit`. On fresh Go and Rust groups, pass `direct_calls.next_cursor`
as `cursor` with the same file, symbol and optional line for more static
calls. The next page continues across targets, even if the limit changes.
Restart after source changes. Check `truncated` before interpreting the list.
No sites may also
mean unresolved calls. Pass one exact ID as `symbol` to traverse dependencies
and inspect associated tests. When the source symbol is a known function
or method, `caller` gives its ID, display name and declaration line. Markdown
shows `within` with a name and line. This also applies to JS/TS below.
`test_associated` describes that caller, with no evidence of execution.
No traversal or test inference occurs while
the choice is ambiguous.

With only a name, `impact` lists the matching declarations. For example,
`{"symbol":"send","detail":"context"}` also looks for direct calls to
the different declarations, even across files. In a fresh index with fewer
than 50 matches, check `direct_calls.sites[].target_id` against
`matches[].id`. This can show static sites for Go and Rust and calls to
JS/TS constructors. For two or more methods in a single language family
(Python or JS/TS), the limits below apply. One provider session can check
the entire group. A semantic match needs a unique definition in the correct
file at the correct name span. Calls with no verified target can be absent.
On partial indexes only JS/TS calls with individually rechecked definitions
can appear. Expect a truncated list without a cursor or receiver snippets.
Without a language server, JS/TS name-only context can show separate
`conditional_calls` for methods in one language on a fresh snapshot.
Check the exact `target_id`, receiver and import before relying on a hint.
A partial index, failed check or conflicting provider result cannot create
these suggestions. They use spare slots only and never add static facts or tests.
To keep paging through checked calls,
repeat the same name and `detail=context` with `direct_calls.next_cursor`.
The result stays ambiguous. Choose an exact ID to follow one declaration.

A JS/TS name-only context request may reach the 50-declaration limit
or return more than 32 methods. For eligible method groups, `message`
identifies how many listed methods are in scope (at most the first 32).
Other listed declarations can still be selected by ID. This lookup can
return static calls and individually checked definitions for that subset.
No conditional hints are inferred for a clipped group. `direct_calls`
remains truncated even when there is no next cursor. A cursor checks
more positions for the same methods. Narrow the name by file or pass
an exact ID to check another declaration.

For JavaScript, JSX, TypeScript and TSX, a fresh file-scoped ambiguous
result can include `direct_calls` when fewer than 50 declarations match
and at most 32 are methods. Look up each site's `target_id` in `matches`.
Static sites share a round-robin budget. With `--lsp auto`, remaining room
can show calls whose definitions match one of those IDs. The methods share
a single definition-check budget. An empty or clipped list can miss callers.
When provider checks are off or unavailable, spare slots may also show
`conditional_calls` keyed by target ID. A successful TypeScript check
can also keep a receiver hint for a token whose definition lookup was
empty and whose annotation identifies exactly one method. Verified
calls take priority. These are separate lists with one row budget.
The status stays `ambiguous` and these sites do not select a definition,
traverse dependencies or infer tests. Pass one exact ID to follow up.

For Python, a fresh ambiguous result with fewer than 50 same-file matches
and two to sixteen methods can also show `direct_calls`. Static calls
use the first slots. With Pyright available, CodeFacts can check up to
64 distinct member calls in one session. For a busy pair, references to
both methods help prioritize the checks. Only a single definition matching
the method name at its exact position can support a semantic row. If
none of the methods fit the stored candidate list, these checks can still
use indexed call positions. No receiver is copied from another method.
The `target_id` names a declaration in `matches`. The caller's static type,
including any narrowing, can differ from the runtime class. Check the
source and the reported scope. The list can omit calls, especially when
`truncated` is true or checks were skipped. Use an exact ID to continue
with one declaration. The group supplies no traversal or test inference.

When `direct_calls.next_cursor` is present, pass it as `cursor` with the
same Python, JavaScript or TypeScript method name and `file_path` to
check additional positions.
`direct_calls.continuation.matched_not_shown` counts current matches that
exceeded the row limit. `unchecked` counts other pending positions in
opened files beyond this page. These may return no matching calls.
Each request can check up to 64 positions. The first page balances
verified matches across declarations. Following pages resume in lookup
order and recheck any earlier matches that did not fit. Static sites
appear on the first page only. A page can have no matches and still
offer a cursor. Every page remains ambiguous. Restart if the snapshot
or lookup order changed. A failed definition counts as checked and unknown
on this page. After progress, the next page retries that position, along
with any earlier matches that did not fit. Missing documents, a provider
failure before progress and incomplete indexing can still leave gaps.

A Python `python_field` witness requires a single assignment in the
initializer or a directly invoked setup method. Supported imported factories
need an explicit return type and a single matching construction and return.
Reassignments, competing module paths or changes to those declarations can
invalidate a prior binding. Review calls are separate from execution coverage.

Static bindings describe the indexed declarations. External subclasses,
monkey patches, unusual module layouts and build settings can change
runtime behavior. Check the cited lines before relying on a path.

`relationship_notes` explains candidate bindings present in the returned page.
`test_associations` gives a direct non-heuristic witness for the returned
`tests`. Test classification and association are static evidence, not coverage,
a test execution result, or a complete runnable-test list. Names and same-file
location affect ordering, not inclusion without an indexed relationship.

Use source, ordinary text search, type checks and relevant tests to confirm
dynamic dispatch, callbacks, props, asynchronous return values, data flow and
business behavior. Start `impact` with a small depth and inspect its witnesses
and depth/node/work cutoffs. Increasing depth does not repair a node cutoff;
`traversal.exhausted` only describes the eligible indexed subgraph, including
when no truncation occurred. It never establishes complete runtime impact.

### Response formats

MCP calls default to agent-readable Markdown, matching the direct CLI. The
response is text-only: it appears in `content[0].text` without a duplicate
`structuredContent`. `explore` is always text-only. The default projection
states useful facts once and omits raw source hashes, routine counters and
repeated endpoint or locator fields. It keeps repository identity, freshness
and generation, partial-source reasons, exact locations, uncertainty and
relationship direction, active cutoffs, and usable continuation cursors.
Relationship counterparts and impact witness parents use exact symbol IDs that
can be copied into `expand.symbol` or `impact.symbol`. File snapshot anchors are
labelled separately because they are traversal evidence rather than symbols.
Small exploration owners include complete source when it fits; otherwise the
result labels the preview and its omitted owner lines. Source hashing and disk
verification remain internal.

Clients that require the previous machine-readable result shapes should request
`format: "compact"` or `format: "full"` explicitly on structured workflows.
These modes retain their existing schemas, hash fields and JSON in both
`content[0].text` and `structuredContent`; `full` retains its complete evidence
detail. `explore` remains text-only. This changes the omitted-format MCP
contract, so JSON clients should select their format explicitly.

#### Inspect outgoing calls with exact definitions

To inspect one Go, Rust, Python or JS/TS function or method, pass this to `expand`
in either profile. Supply `repository_root` too if the host has no default.

```json
{"section":"checked_callees","symbol":"Signal.send_async","file_path":"src/blinker/base.py","format":"compact"}
```

The CLI form is `codefacts callees Signal.send_async --file src/blinker/base.py --check-calls`.
Each result includes a caller, the verified target of each returned invocation,
a position (one-based line and zero-based UTF-16 column), and a short current
source line when available. Use the target ID to follow a result. With more
than one callable, select an exact ID or a line inside the caller.

For two to eight same-named Rust functions or methods, or Go methods, in one file,
both `callees` and `checked_callees` can show checked static calls while
keeping `status=ambiguous`. Each row has its own `from` and `to`.
Rust variables with the same name stay in the list of up to eight selectors.
Only function and method bodies contribute calls. Counts and limits are
shared. No method is selected for a path.
A clipped group can be narrowed with a caller ID from `matches`.

For a Go file and name, this check can select a single function or method
beside a struct or interface of the same name. An explicit type ID or line
still selects that type. The ordinary callee lookup keeps all choices.

- `static` comes from the indexed binding. `semantic` requires one exact
  language-server definition at that call token. Different receivers on one
  line are checked separately. A definition can still be overridden.
- For Rust, `codefacts callees parse --file src/lib.rs --check-calls`
  uses static bindings and rechecks the indexed name tokens. Supported
  sites include resolved inherent methods, associated functions and
  unshadowed functions at the root of the same file. For `Self::new()` in
  a generic impl, `rust_same_impl` identifies an unguarded associated
  function in that same impl block. For free functions, e.g.
  `use crate::io::read;` followed by `read()`, `rust_module_function`
  requires a visible declaration in a direct, unambiguous module under
  `src/lib.rs`. Shadowing, path overrides, competing module files,
  conditional modules and sibling binaries can prevent a binding.
  A bare name alone cannot establish a call across files.
  Use the method's
  `rust_impl.owner_ref` in `rust_impl_owners` to check the exact impl.
  Calls inside closures, async blocks and const blocks count separately
  under `excluded_scopes`. Macros, trait dispatch and build selection
  can affect execution. This view does not run Cargo or a Rust server.
- For Go, `definition_checks.status=static_only` uses no language server.
  For example, `codefacts callees Visit --file demo.go --check-calls`
  can select a single method body over a matching struct or type alias.
  Two matching methods still require a line or exact ID. Check the
  returned definition. A closure has its own scope, even on the same
  line. Unresolved tokens include local interfaces and calls to packages
  outside the index. A partial index cannot establish these bindings.
- For Python and JS/TS, check up to 64 candidate tokens in a single local server
  session. Run language servers in trusted worktrees. With `--lsp off` or
  without a supported provider, only static calls can be verified.
- When offline, `source_review` may also show an unverified `self` or `this`
  invocation and a matching method declaration in the same class. Check
  both lines and possible writes or overrides. These conditional leads do
  not contribute to `callees`, verified counts, paths or test selection.
  A truncated review can leave more leads in the source.
- `unverified` counts candidate sites without proof. Check the sample at
  the indicated positions. The index can miss additional sites entirely.
  `excluded_scopes` counts skipped nested scopes such as deferred callbacks.
  `no_verified_call` leaves other calls possible. Ordinary `callees`
  still shows candidates and supports paging.
- A partial index requires an explicit readable caller file. Only individually
  matched semantic targets can be shown then. Check `freshness` and
  `definition_checks` for gaps, provider status, and omitted files.
- `limit` defaults to 20 with a maximum of 50. This section has no cursor or
  `to` argument. `truncated` indicates a search or response cutoff.
  Compact and Markdown have a 16 KiB text budget. Full has 128 KiB.
  These checks never update the stored graph, select tests or prove execution.

#### Explicit Compact JSON

In a Compact `expand` neighborhood, `definition` is the relationship anchor.
Callers and inbound references omit the repeated `to`; callees and outbound
references omit the repeated `from`. The remaining endpoint and call-site
evidence keep their original field names. A search `context_entries`
neighborhood uses its own `symbol` as the anchor. `path` retains its
ordered-node/edge representation. Shared source hashes remain in
`source_hashes[file_path]`.

Compact `expand` responses are capped at **16 KiB of serialized JSON text**,
including shared hashes and cursors. `limit` is a per-section maximum; the total
budget may return fewer entries. A nonempty `next` maps unfinished section names
to cursors. Continue only the section needed, with the same symbol and optional
file disambiguator, for example:

```json
{"symbol":"getRuntimeProtocol","file_path":"src/protocol-runtime.ts","section":"callees","cursor":"<value from next.callees>","format":"compact"}
```

Selected sections return their facts and the definition, without repeating the
source excerpt or implying that unrequested sections are empty. Cursors bind
the repository, symbol, section and index generation. Semantic-reference cursors
also bind the sorted LSP result; a changed result returns `stale_cursor`.
New cursors are at most 128 ASCII characters. Pass them verbatim: JSON clients
can take `structuredContent.next[section]` directly, while Markdown clients can
extract the cursor from the matching `next` line in the same programmatic call.
Avoid retyping opaque cursors in an agent's next tool arguments. Existing v1
cursors remain accepted while their source and semantic snapshots are current.
Source excerpts still report their own truncation. An oversized ambiguous
candidate list is explicitly truncated and asks for a file or paged search.

`expand` in explicit `full` format, without a section or cursor, retains the
original per-category limit and has no 16 KiB cap. The Rust service's existing
`expand` method retains its original response.

Markdown `expand` uses the same **16 KiB** limit, measured on the final rendered
UTF-8 text. Page sizes can differ from explicit Compact JSON. Continue the
section named in `next` with the returned cursor; Markdown is the default, or
request `format: "markdown"` explicitly. Source excerpts have their own 4 KiB
limit and report truncation, including a cut within a single line. Read the
cited source range when the excerpt is incomplete.

The [Markdown acceptance report](docs/MARKDOWN-ACCEPTANCE-2026-09-20.md)
records an earlier presentation experiment and its mixed real Luna task costs.
Text-size reductions alone do not establish model-token or task savings.

`map.files_with_facts` is the number of indexed files that currently own at
least one fact, while `map.indexed_files` is every successfully parsed,
supported source file. `map.files_indexed_this_refresh` is only the number
parsed during the latest refresh. `freshness.files_skipped` is the total number
not successfully indexed during the refresh, including unchanged, size-limited,
and failed files. `freshness.files_unchanged` identifies files reused from the prior
snapshot, while `files_unreadable`,
`files_parse_failed`, `files_extract_failed`, and `files_too_large` identify
actual source gaps.
`language_file_counts` and
`language_symbol_counts` make the two language measures explicit. The prior
redundant `map.repository`, `map.files`, and `map.languages` aliases are not
returned; use `freshness.repository_root`, `files_with_facts`, and
`language_file_counts` instead. Rust `struct` declarations retain the
serialized kind `struct`, so `search` and `outline` kind filters match their
source construct directly.

A Lua file can contain byte strings. When the tree is well formed and
non-UTF-8 bytes occur only inside literal or comment content, CodeFacts
indexes the original bytes and hashes them exactly. Names and captured
module specifiers must still be UTF-8. Binary files containing NUL and
unverifiable Lua input leave the index partial. A definition in a non-UTF-8
file can have exact line and hash evidence while its text excerpt is
unavailable. Read that file as bytes to inspect its contents.

## Install

CodeFacts is distributed online as a small npm launcher plus one native npm
optional dependency for each supported platform. npm installs the matching
platform package, whose launcher verifies its SHA-256 and runs it locally over
stdio. It does not upload the repository being indexed.

### Interactive agent install

Node.js 18 or later is the only installation prerequisite; Rust is not
required. To configure the coding agents on this machine, run:

```powershell
npx --yes --prefer-online codefacts@latest install
```

The installer detects and lets you choose among Codex, Claude Code, OpenCode,
Cursor, and Gemini CLI. It displays the target configuration files and asks for
confirmation before changing anything. It only creates or replaces the named
`codefacts` MCP entry: it does not create project files, agent instruction
files, permissions, indexes, hooks, watchers, or background processes.
Before writing a selected configuration, it verifies the installed native
package; if that step fails, no agent configuration is changed.

The installed user-wide server is rootless and uses:

```text
npx --yes --prefer-online codefacts@latest mcp
```

`--prefer-online` makes npm check the registry even when a package is cached,
so the next MCP launch after a release uses the current `latest` package. npm
resolves the matching platform optional dependency during installation.
This automatic-update mode needs registry access when an agent starts. For a
checked-in, offline, or reproducible configuration, use a fixed
`codefacts@<version>` manual configuration instead.

### Verify the installed binary (optional)

To verify the currently installed platform binary before an agent starts:

```powershell
npx --yes --prefer-online codefacts@latest --install
```

The command prints the installed binary path and performs no GitHub Release
download.

The launcher supports Windows x64, macOS x64/arm64, and Linux x64/arm64.
The first launch uses the binary installed by npm. Status goes to stderr only;
stdio stdout remains valid JSON-RPC. If the optional dependency is missing, the
launcher reports the exact package to install.

### Build from source

Before the first published npm release, or when a source build is preferred:

```powershell
cargo build --release --locked
```

On Windows, the resulting executable is
`target\release\codefacts.exe`. On macOS and Linux it is
`target/release/codefacts`. Put it in a stable location or use its absolute
path in the MCP configuration below. The examples use `C:\Tools\codefacts.exe`;
on macOS or Linux, use the equivalent absolute path such as
`/usr/local/bin/codefacts`. Release assets use the same `codefacts` command.

### Manual project configuration

The examples below use the same automatic-update policy as the interactive
installer. Replace `--prefer-online codefacts@latest` with `-y
codefacts@<version>` when a project must pin its executable.

#### Claude Code

For a project-local online configuration, put this `.mcp.json` in the
repository that you want Claude Code to inspect:

```json
{
  "mcpServers": {
    "codefacts": {
      "type": "stdio",
      "command": "npx",
      "args": [
        "--yes",
        "--prefer-online",
        "codefacts@latest",
        "mcp",
        "--root",
        "${CLAUDE_PROJECT_DIR:-.}"
      ],
      "timeout": 120000
    }
  }
}
```

Claude Code sets `CLAUDE_PROJECT_DIR` for local MCP servers, so the same config
follows the project root. Project-scoped MCP servers require your approval on
first use. Alternatively, add a fixed repository root from the CLI:

```powershell
claude mcp add --scope project --transport stdio codefacts -- npx --yes --prefer-online codefacts@latest mcp --root D:\WorkSpace\your-repository
claude mcp get codefacts
```

#### OpenCode

Add this `opencode.json` to the root of the repository to inspect. OpenCode
resolves the local server `cwd` from that workspace, so `--root .` indexes that
repository rather than the CodeFacts checkout.

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "codefacts": {
      "type": "local",
      "command": ["npx", "--yes", "--prefer-online", "codefacts@latest", "mcp", "--root", "."],
      "cwd": ".",
      "enabled": true,
      "timeout": 120000
    }
  }
}
```

For user-wide configuration, place the same `mcp` entry in
`~/.config/opencode/opencode.jsonc` (or an existing `opencode.json`) and set
`cwd`/`--root` to the repository you want to index. Verify the connection with:

```text
opencode mcp list
```

#### Codex

For a fixed project, register a clearly named entry with an explicit root and
a startup timeout that allows the installed native package to be verified:

```powershell
codex mcp add codefacts-opensession -- cmd /d /s /c npx --yes --prefer-online codefacts@latest mcp --root D:\WorkSpace\OpenSession
```

Then set `startup_timeout_sec = 120` (or higher) for that named
`[mcp_servers.codefacts-opensession]` entry in `%USERPROFILE%\.codex\config.toml`,
and verify it before use:

```powershell
codex mcp list
```

For a user-wide server that needs to inspect several projects, omit `--root`:

```powershell
codex mcp add codefacts -- cmd /d /s /c npx --yes --prefer-online codefacts@latest mcp
```

Then pass the absolute target directory in every tool call, for example
`explore({"repository_root":"D:\\WorkSpace\\OpenSession"})` or
`expand({"repository_root":"D:\\WorkSpace\\OpenSession","symbol":"ProviderAdapter"})`.
The first request for a root builds or refreshes only that project's local
index; subsequent requests reuse it for the lifetime of the MCP process.
CodeFacts does not infer a project from the server working directory. The MCP
result's `freshness.repository_root` remains the final evidence of scope; if it
does not match the repository being evaluated, discard the result.

### Trust and offline use

The launcher verifies the installed platform binary against the checksum in its
platform package before every start. It never downloads a GitHub Release asset
at runtime. For an air-gapped machine, transfer the main package and matching
platform package tarballs and install them together with npm. Details of the
artifact names, checksum chain, npm provenance, and release setup are in
[docs/DISTRIBUTION.md](docs/DISTRIBUTION.md).

## Run as an MCP server

The server uses newline-delimited JSON-RPC over stdio. Its SQLite state defaults to `<repository_root>/.codefacts/index.sqlite`.

```text
codefacts mcp --root D:\WorkSpace\your-repository
```

This starts the default three-tool profile. To retain all seven MCP workflows:

```text
codefacts mcp --tools all --root D:\WorkSpace\your-repository
```

Use `--tools explore` for a one-tool server.

To select projects per tool call instead, start without a default root:

```text
codefacts mcp
```

Each enabled tool call must then include an
absolute `repository_root`, such as:

```json
{"repository_root":"D:\\WorkSpace\\your-repository","query":"Handler"}
```

Use `--state` to select an explicit database location for the default
`--root` project:

```text
codefacts mcp --root D:\WorkSpace\your-repository --state D:\CodeFactsState\your-repository.sqlite
```

`--state` intentionally requires `--root`; dynamically selected projects use
separate project-local state files by default.

### Index storage and migration

The default database is `<repository_root>/.codefacts/index.sqlite` for CLI
commands and MCP requests, including rootless requests with `repository_root`.
SQLite WAL and SHM sidecars stay beside the database. Each project has an
independent index, so a project on D: stores its default index on D: rather
than in Windows user storage.

CodeFacts skips common output directories such as `build`, `dist` and
`target`. A Python package named this way directly under `src/` is
discoverable when its `__init__.py` and the adjacent project's
`pyproject.toml` (next to `src/`) are regular files. The usual ignore
rules still apply. The package can be inside a monorepo.

The `.codefacts/` directory is always excluded from source indexing. Add
`.codefacts/` to your project's `.gitignore` (or `.git/info/exclude` for a
local-only exclusion); CodeFacts does not edit these files automatically.

Storage precedence is `--state <database-path>`, then `CODEFACTS_STATE_DIR`,
then the project-local default. The environment override retains the existing
canonical-root-hashed database filenames, allowing multiple projects to share
one state directory. An explicit `--state` applies only to the configured root.

Older versions stored indexes in `%LOCALAPPDATA%\CodeFacts` when
`LOCALAPPDATA` was set, otherwise `$HOME/.local/share/codefacts`, or
`<system-temp>/codefacts` as a fallback. Existing indexes are never moved or
deleted automatically. The next query builds a new project-local index.
To keep using the old indexes, set `CODEFACTS_STATE_DIR` to their old directory,
or use `--state` for a particular database.

Indexes are derived data and can be rebuilt from source. To reclaim old disk
space, stop all CodeFacts processes using those indexes, then remove the
unneeded database together with its matching `-wal` and `-shm` sidecars.
Likewise, after stopping processes using a project, you can remove its
`.codefacts/` directory; the next query recreates it. Never remove or copy
individual SQLite files while a process is using them.

### Optional LSP enrichment

`codefacts mcp` defaults to `--lsp auto`. It never installs or configures a
language server. It detects supported user-installed commands on `PATH` and
uses an isolated, bounded stdio session for semantic reference locations when
`expand` selects a matching symbol or `impact` reviews candidate calls.
A Python or JS/TS path miss can also start a definition session.
Change review starts a definition session only with `check_calls: true`.
`map` reports deferred provider status
without launching a server; command detection and a successful reference query
are separate outcomes. Use `--lsp off` to prevent LSP probes and child processes
while retaining the static index and workflows.

| Source languages | Optional provider command |
| --- | --- |
| Rust | `rust-analyzer` |
| JavaScript, JSX, TypeScript, TSX | `typescript-language-server` |
| Python | `pyright-langserver` |
| Go | `gopls` |
| C, C++ | `clangd` |
| Bash | `bash-language-server` |

Install any chosen server independently before starting CodeFacts. npm-based
providers use their `.cmd` launchers on Windows. The TypeScript server also needs
a compatible `typescript` installation providing `tsserver`; a local workspace
installation takes precedence. Pyright's `pyright` command performs independent
type checking; the `pyright-langserver` entry point provides LSP references.
CodeFacts does not run type checks or import their diagnostics into its graph.
Other parsed languages retain static analysis without an integrated LSP provider.

`expand.references.semantic` reports the actual query status and separately
labeled locations. Unsupported languages, missing commands, unavailable
capabilities, initialization errors and timeouts are explicit outcomes rather
than successful empty reference lists. Semantic columns use UTF-16 code units;
AST source-column fragments use UTF-8 bytes. These coordinate systems are not
interchangeable. Semantic references do not rewrite stored calls, upgrade
heuristic edges, or make `impact` a complete semantic/runtime call graph.
Here `semantic` identifies provider-supplied evidence, not a guarantee of type
binding. Accuracy depends on the server and project; Bash references can use
name-based matching and still need source confirmation for ambiguous names.

The client primes each session with hash-verified indexed source documents from
the selected provider's language family. The definition comes first,
followed by indexed callers, references, related types and dependencies.
Test files break ties within a priority group. Remaining slots use path
order. It opens at most 64 documents and 2 MiB of source.

For impact reviews with JS/TS candidate calls and more than 256 indexed
script files, a regular root `tsconfig.json` or `jsconfig.json` lets the
client focus that budget on the declarations, candidate caller files and
their indexed directory-import evidence. This avoids starting unrelated
projects before the first check. Reviews that detected a missing base
config and are checking alternate resolution keep the broader scope.
The config's presence is only a scheduling hint. A server may load other
files, reject the config or miss a dependency. The semantic result reports
the loaded scope and any omissions. A bounded workspace cannot establish a
complete project reference set. clangd and rust-analyzer sessions wait for their readiness
events before requesting references. Indexed returned locations require a current
source hash and valid UTF-16 range; external or unindexed locations are omitted.

The client answers the supported read-only configuration requests and rejects
workspace edits. Provider sessions and message queues have explicit bounds;
server startup or reference failures leave static workflows available. Optional
servers have their own project configuration, caches and telemetry settings;
CodeFacts does not change those settings, create project configuration files or
install server dependencies. See the
[layered LSP acceptance standard](docs/LSP-ACCEPTANCE.md) for the distinction
between detection, real references, static facts and independent type checking.

No repository hooks, watchers, background server, generated agent instructions, or prompt injection are installed or started. CodeFacts serves both initialization-based clients and stateless MCP `2026-07-28` clients; its `initialize` and `server/discover` responses deliberately omit `instructions`, so it never tells a host agent to prefer it or injects context into the agent's prompt.

For development from source, run `cargo build --release`; published builds are
intended to be a single native binary for Windows, macOS, and Linux.

Tagged releases build Windows x64, macOS x64/arm64, and Linux x64/arm64
binaries after a dependency-license audit and publish the platform npm
packages followed by the main launcher. Ordinary commits never publish a
release. Run `codefacts --licenses` to display the project license and
[third-party notices](THIRD-PARTY-NOTICES.txt) embedded in each native
binary. The optional `server.json` is ready for publication to the official
MCP Registry after the npm package exists; registry metadata is discovery
information, not a hosted CodeFacts service.

## Storage model and scope

Source is parsed into normalized SQLite facts: symbols, static relationships, file hashes, unresolved references, and a derived FTS index. Tree-sitter is the extractor for supported code languages; Markdown uses a small deterministic extractor for headings, lexical heading hierarchy, bounded section text/ranges, and same-document anchor links. It intentionally does not claim full Markdown semantics for tables, images, front matter, or arbitrary cross-file links. FTS is discovery only: every returned structural claim comes from a stored fact with source evidence.

An unchanged repository is hash-skipped. When a source file changes, CodeFacts
reparses only changed source files, then rebinds affected source-spelled static
relationships and re-resolves derived imports against the current fact store.
Each call site remains an independent relationship fact, so evidence does not
overwrite an earlier call at a different line.

Endpoint facts use AST call/annotation nodes for conservative known routing receivers (for example, `app.get("/path", handler)`, template and regular-expression route patterns, and `@GetMapping("/path")`). Query-parameter access such as `searchParams.get("page")` is not an endpoint. Endpoint search uses `endpoint-ast` / `heuristic` candidates. JavaScript handler names can suggest indexed functions or methods. Python decorators are checked against their attached function in `explore` without creating global same-name links.

NodeNext runtime specifiers such as `import "./config.js"` resolve to indexed
TypeScript sources (`.ts`, `.tsx`, or `.d.ts`) when the exact JavaScript file
is absent. Receiver dispatch without a type binding is returned as a bounded
`heuristic` relationship: `resolution: "unresolved_receiver"` for one matching
callable and `"polymorphic"` for multiple candidates. These candidates are visible
in `expand` and excluded from `path`, which only follows confirmed static calls.
Rust test facts include source-derived `#[test]` and
framework attributes such as `#[tokio::test]`, as well as functions under
`mod tests`.

Performance measurement is documented in [docs/PERFORMANCE.md](docs/PERFORMANCE.md). Its development-only runner reports cold indexing, no-change refresh, one-file relationship rebind, SQLite disk size, benchmark-process memory, and first/P95 stdio MCP search latency without altering the repository under test.

An evidence snapshot comparing the five workflows with CodeMapper on five local repositories is in [docs/CODEMAPPER-COMPARISON.md](docs/CODEMAPPER-COMPARISON.md).

Out of scope for v1: editing, hooks, watchers, HTTP servers, dashboards, embeddings/vector search, model-based reranking, security scans, Git analytics, agent memory, natural-language Q&A, and automated context injection.

## Focused source queries

### Reviewing Python instance state

To check how a field is set, used and cleared in one indexed Python file,
`codefacts state src/cache.py entries pending` is equivalent to `explore`
with `{"file_path":"src/cache.py","state_fields":["entries","pending"]}`.
Omit field names in the CLI or supply `[]` in MCP to include all fields.
The optional filter takes up to 12 case-sensitive ASCII identifiers of at
most 128 bytes each. Only repository selection and `max_bytes` (2,000 to
32,000, default 9,000) can accompany that file and selector.

Each group uses the literal spelling `self.field`, including occurrences
inside nested scopes. Rows give a one-based source line, zero-based UTF-8
byte column of the field name, operation, lexical scope and an excerpt.
`SET`, `UPDATE` and `DEL` include subscript targets. `DECL` is an annotation
without a value. `CALL.pop` records a call expression and cannot prove
mutation. `READ` includes access through another attribute. Direct
`self.method()` calls are excluded. Same-named fields can belong to
different instances or classes. Check aliases, callbacks, reachability and
dynamic access in source. No graph edges are created.

An empty result only describes this syntax in the selected file. A final
`truncated` reports omitted rows. Filter by field, raise the response budget
or read the cited lines to verify the complete statements. A clipped source
excerpt ends with an ellipsis. Files with parse errors return an error.

### Reviewing changed functions

From a trusted Git checkout, compare the indexed working tree to its local
HEAD commit in one request.

```sh
codefacts changes --head
codefacts changes --head --path-prefix src
```

The matching MCP call is `explore({"changes":"HEAD"})`, with optional
`repository_root`, `path_prefix`, `check_calls` and `max_bytes`. Select the checkout root,
including for a linked worktree. This mode needs Git with `--no-lazy-fetch`
on PATH. CodeFacts reads the commit, tree and blobs locally. It compares the
current indexed files directly, including untracked source and edits after
staging. The comparison runs no clean filters, text conversion, hooks,
language servers or network fetches. A same-size edit with a restored timestamp still
counts. HEAD movement observed during comparison invalidates the result.

This is a review of **currently indexed files**. HEAD paths missing from
the index, such as deletions and ignored files, contribute only to a skip
count. Renames appear as new paths. Staging alone, mode bits and CRLF vs LF
are outside the comparison. It uses a line diff whose choice among repeated
or reordered lines may differ from Git. To preserve a specific hunk layout
use the patch input below. To see deletion history use Git.

The HEAD review accepts ordinary UTF-8 source up to 2 MiB per file, 128 MiB
of current input, 128 changed paths and 32 MiB on each changed side. Each
changed side allows 100,000 lines per file. Git tree output is limited to
16 MiB and 200,000 entries. Comparison has a 12-second budget after index
refresh. Narrow the scope or provide a patch when a limit is reached.

#### Using a supplied patch

To locate functions touched by a tracked change in your current working tree,
run this from the root of a trusted Git checkout.

```sh
git -c core.quotePath=false diff --full-index --no-color --no-renames --no-ext-diff --no-textconv -U0 HEAD -- | codefacts changes
```

The CLI reads the patch on standard input. For MCP, a client that already
has the patch text can pass it as the `patch` string to `explore`. Optional
fields are `repository_root`, `check_calls` and `max_bytes`. This input
invokes no Git command. The patch itself is never sent to an LSP server.

Each verified file reports a source hash. For every nonblank addition,
CodeFacts looks for the smallest indexed function or method line range.
A `D` row lists the range and ID, the first matching line and a count.
It can include a short sample. A tie has no single owner. Comments, shared
lines and nested syntax can overlap a definition without changing its
behavior. A `<-` row gives a direct static call site. For a production
function CodeFacts gives priority to a direct test and a direct
non-test caller when both exist. If no direct test is found, it checks
up to three sampled callers for a test that calls one of them. The
sample favors distinct calling symbols in the first 24 ordered sites,
then fills unused slots with additional calls from the same symbols. An indented `via test` line belongs to the immediately
preceding caller. Both steps must be static calls. Test labels denote
indexed test scopes. Use the exact ID with `impact` to inspect further
relationships. Check the underlying source for indirect calls and test
coverage.

Patch review is restricted to supplied files and current indexed source.
The two full Git blob IDs check the current file and reconstructed original
for each indexed text file. Regenerate the diff if either disagrees. This
can happen after another edit, a line-ending conversion or when a staged
diff differs from the working tree. The check cannot detect omitted files,
authenticate a patch or establish that it came from any specific commit.
Unindexed files are listed as skipped. Deleted lines have no current
location and never select the next function. Deleted paths are reported
from the patch alone. A rename with `--no-renames` appears as deletion
and addition. Untracked files are outside this Git diff. The HEAD comparison can include them.

The input must be a nonempty UTF-8 Git text patch with the usual
`a/` and `b/` paths, at most 1 MiB, 128 files and 8,192 hunks.
Binary patches, quoted or unsafe paths, combined diffs, mode-only changes
and entries without text hunks are unsupported. Narrow the input if needed.
At most 256 ranges and three direct call sites per range can be displayed,
within the usual 2,000–32,000 byte response budget. The footer reports
omissions. An empty list cannot establish that a change is safe.

#### Checking method calls in a trusted checkout

With a trusted project and provider, `codefacts changes --head --check-calls`
or `explore({"changes":"HEAD","check_calls":true})` also checks a sample of
unresolved member calls. The same option works with a supplied patch. It
is off by default. `--lsp off` prevents checks even when requested.

A separate `LSP` row means the provider gave a single definition at the
exact name of this changed method for the indexed invocation. The caller
location uses a one-based line, a zero-based UTF-16 column and a file hash.
A method with the same name in another class gets no credit for this token.
The result can still depend on provider configuration, types and dynamic
dispatch. These rows never feed impact traversal or test inference.

Each installed provider (Pyright and TypeScript Language Server) gets at
most one session per request. They share a six-second lookup deadline.
The first 64 displayed non-test methods per family contribute at most
24 candidates each. Up to 64 distinct tokens per family are queried in
round-robin order. The usual document and byte limits apply. Up to three
distinct callers per method can be shown, subject to the response budget.
Counts describe the sample before display limits. Missing, interrupted or
empty checks cannot rule out callers. After a provider runs, CodeFacts
refreshes the index and checks the compared HEAD again. Retry on change.

### Looking up one spelling

`codefacts explore --name send` or MCP `explore` with `{"name":"send"}`
shows indexed definitions and possible calls in one source view. This
requires no language server. The same spelling can occur on unrelated
receivers. Inspect the owner and the receiver before reporting a caller.
Use `impact` with a specific definition to check relationships.

- `D` gives the indexed label and line range. Numbered lines include
  adjacent syntax on the same line. A partial range may show only the
  declaration line or label.
- `?` marks a candidate call line. `@` identifies its enclosing scope
  when indexed. A test label describes the scope only. Calls on a
  single line in one scope can share one row.
- The footer counts listed definitions, full line ranges and candidate
  rows. `257+` indicates the 256-row cap on that list. Narrow
  `path_prefix` or read the relevant ranges when output is truncated.

Use one case-sensitive bare ASCII name (including `$`, no leading
digit, 128 bytes maximum). Only repository selection, `path_prefix` and
`max_bytes` apply alongside `name`. A short caller query about one
identifier, such as `Who calls send?`, `Where is send() called?` or
`哪些地方调用了 send？`, uses this view when indexed matches exist in
scope. A single name such as `on` or `has` that the task-word filter
would discard can also recover this way. Other queries, including
qualified names, normally follow lexical ranking. Empty lists cannot
rule out aliases, dynamic dispatch or unindexed files.

### Following a call between two names

Try `explore` with `{"query":"How does start reach finish?"}`, or
`codefacts explore "从 start 到 finish 的调用链是什么？"`. Give two distinct
bare names when you know the endpoints but have no filenames. For Python,
JavaScript and TypeScript the reply can contain both definitions, enclosing
functions and numbered call lines, grouped by file with a source hash.
Lines start at 1 and call columns count UTF-16 units from 0.

`Static call path` requires one eligible declaration per name within scope
and static evidence at every step. A line marked `?` is a spelling to
investigate. A group of these lines does not establish a path. Check the
receivers, especially when the reply lists multiple definitions. For example
`a.send()` and `b.send()` may refer to different implementations. Use
`expand` with exact endpoints for a focused check. This source lookup
never starts a language server.

The outline considers up to five calls, 32 matching declarations per end,
768 callers, 8,192 call options, 128 call locations and 40 files. Narrow
`path_prefix` to reduce ambiguity. Missing matches, a partial index or a
response too small for both ends can fall back to lexical results. Two
plain search terms keep their ordinary meaning. Absence leaves the
connection unknown.

### Reading definitions by name

`codefacts defs send send_async --path-prefix src` matches
`explore` with `{"definition_names":["send","send_async"],"path_prefix":"src"}`.
Use a bare name for all alternatives, or copy an exact dotted label from the
directory. For example, `codefacts defs Client.send AsyncClient.send` matches
`{"definition_names":["Client.send","AsyncClient.send"]}`. A dotted lookup
keeps all matching definitions across files, including overloads. It does
not resolve inheritance or aliases. If the index lacks an owner label, try
the bare name. For a Python method whose decorators precede its indexed
range, dotted lookup includes them in the body and marks their starting line.

Supply one to eight case-sensitive names, each up to 128 bytes including dots.
Each component must be an ASCII identifier (also permits `$`, no leading digit).
Only repository selection, `path_prefix` and `max_bytes` (2,000–32,000)
can accompany this selector.

The directory reports indexed matches, locations shown and complete source
blocks per name. Labels link qualified names and line ranges to numbered
source with file hashes. Unique hits get space first in request order,
then alternatives rotate across names. A count of `257+` signals the
256-location cap for that name. For truncated results narrow the path or
read cited ranges. Missing means no indexed code definition in scope.
Matching a spelling does not establish dispatch.

### Reviewing calls by spelling

`codefacts sites send send_async --path-prefix src` runs the same query as
`explore` with `{"call_names":["send","send_async"],"path_prefix":"src"}`.
Pass one to eight bare ASCII identifiers (including `$`), each at most 128 bytes. This mode
accepts only `path_prefix`, `max_bytes` and the usual repository selection.
It needs no language server and leaves the confirmed impact graph unchanged.

Each file has a source hash. Each row groups one spelling at one line and indexed
owner, even when several targets share the name. The owner label uses a qualified
name where indexed. It identifies the enclosing symbol, not the target.
The marked line is the Python
name when recorded, otherwise the expression start. Indented context can show
a guard or assertion. Common names use a denser view. Follow the cited range
for multiline expressions, clipped text, or receiver setup. Narrow the path
or names if the byte budget or 256-row cap truncates the list.

These are syntactic candidates. Depending on the language the index may include
constructors, macros or annotations, and miss aliases or dynamic dispatch.
Check the receiver before inferring an effect. A test scope alone establishes
neither execution nor an assertion about the call.

### Reading tests that mention several terms

For broad searches, `codefacts tests flag_value --list` or MCP `explore`
with `{"test_terms":["flag_value"],"test_listing":true}` returns matching
function names and line ranges grouped by source file. The listing defaults to 9000 bytes.
Check the final counts for omitted matches and narrow the path or terms if
needed. Read individual ranges to check assertions. The lexical matches
include comments and strings and do not establish execution or coverage.


`codefacts tests addfinalizer raise --path-prefix testing` runs the same query as
`explore` with `{"test_terms":["addfinalizer","raise"],"path_prefix":"testing"}`.
The terms may occur on different lines in the same indexed test-associated
function or method. The response includes source ranges and, where they fit,
numbered definitions. For example, a test that writes a program into a string
can show both the generated input and the outer assertion in one result.

Supply one to eight words of up to 128 ASCII letters, digits or underscores.
Matching ignores ASCII case. A whole identifier or a single underscore-separated
component counts. Comments, strings, helper definitions and local code all count.
Inspect the assertion and how the test is run before inferring coverage. Python helpers under a root-level `tests/`
directory are included even when their names do not start with `test_`. This
lookup adds no inferred calls or impact edges.

Only `test_listing`, `path_prefix`, `max_bytes` and repository selection can accompany this mode.
It checks at most 8,192 definitions in file and source order and names the first
unscanned definition by location if that limit is reached. Restrict the file or
directory to search a later path. The byte budget separately limits how many
matches and complete definitions appear. A missing result cannot exclude other
tests, including anonymous cases or definitions outside the scanned range.

For Python, the definition and test displays combine an indexed decorator
wrapper and the underlying definition when their names, indentation, file
and exact end positions agree. They keep the earlier source start. Separate
method implementations, overloads and property accessors retain their own
locations. If only the inner definition was indexed, check preceding lines
for decorators. The stored symbols and graph edges remain unchanged.

### Looking up recorded Python coverage (CLI only)

If CI collected named contexts, `codefacts coverage` reads a local coverage.py
JSON report with file-level contexts. It requires neither a Python runtime at
query time nor an index. The default MCP profile is unchanged.

In the trusted CI job, export the report from the same unchanged checkout that
ran the tests. Use repository-relative paths and per-test contexts, for example
pytest-cov's test contexts and `coverage json --show-contexts`. Keep the report
and the following digest together in trusted artifact storage.

```sh
codefacts coverage --root . --report coverage.json --seal > coverage.sha
```

From the matching checkout, list the first eight nonempty labels that reached
both lines, with per-line counts and source digests.

```sh
codefacts coverage --root . --report coverage.json --expect "$(cat coverage.sha)" \
  src/events.py:47 src/adapter.py:91
```

Use 1–8 locations. A case-sensitive `--filter` narrows the intersection by
substring. `--limit` accepts 1–50. Resume at `next_offset` with `--offset` and
the same inputs. Full labels remain distinct, including phase suffixes.
An empty name can be collection or setup work. A recorded line event can
fall outside the executable statement set. A common label establishes neither
call order nor which assertions detect a change. Inspect the test and run it
against both versions to check the behavior. Unobserved code can still matter.

The digest covers the report bytes, relative paths and contents of .py, .pyi,
pyproject.toml, setup.cfg, pytest.ini, tox.ini and .coveragerc under the root.
It skips .git, .venv, __pycache__, .tox, .nox, .codefacts and node_modules
directories. Symlinks elsewhere, non-UTF-8 names and ambiguous paths are
rejected. Use a clean, stable checkout. The digest detects subsequent changes
in that scope. It cannot authenticate a report, identify prior changes, or
account for dependencies, environment, other fixtures or concurrent writes.
Never reseal a stale report to silence a mismatch. Reports can contain private
test parameters. Treat labels as data. Limits are 192 MiB for a report,
100,000 source files at most 16 MiB each and 512 MiB total, depth 64.
Large reports may omit redundant function and class summaries. File-level
contexts, executed and missing lines and meta.show_contexts are required.

When several locations share no named contexts, the default unfiltered
request can also return each location's complete nonempty label set.
`per_line` reports whether the lists are complete or omitted. The cap is
24 labels per line and 6,000 JSON bytes for their arrays combined. If
omitted, look up individual lines. Explicit filters, limits and offsets apply
only to the intersection and suppress this fallback.

## Upstream provenance

CodeFacts is derived from a deliberately reduced slice of [CodeGraph](https://github.com/suatkocar/codegraph) at revision `856739a1a528cfae9f9232566ae5c043ef8cfaf5`, which is MIT-licensed. See [UPSTREAM.md](UPSTREAM.md) for the derived components and exclusions. The upstream MIT copyright and license notice remain in [LICENSE](LICENSE).
