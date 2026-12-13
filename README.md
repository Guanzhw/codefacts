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
codefacts explore --file src/service.rs --start-line 1 --end-line 80 --root /path/to/repository
codefacts impact <symbol-or-id> --max-depth 3 --limit 20 --root /path/to/repository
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
reads, `expand` for a confirmed symbol, and `impact` for static dependents.
`--tools default` selects the same menu. Use `--tools all` to enable all seven
workflows, or `--tools explore` for exploration alone. Every workflow remains
available as a direct CLI command.

| Tool | MCP profiles | Purpose |
| --- | --- | --- |
| `explore` | default, all, explore | Read definitions, candidate calls, test scopes, Python field operations and exact source ranges, or search for code terms within a byte budget. |
| `expand` | default, all | One definition with a verified bounded source excerpt, plus callers, callees with explicit confidence, references, test-associated symbols, Markdown section text, and optional semantic references. |
| `impact` | default, all | Bounded transitive static dependents, container members, shortest witness relationships and reachable test-associated symbols. |
| `map` | all | Repository structure, explicit language file/symbol counts, deferred LSP-provider status, and bounded unresolved-reference evidence. |
| `search` | all | Indexed symbols, endpoints, and Markdown documentation headings through FTS; optionally narrow by kind, path prefix, or local-detail scope, or request bounded context for the highest-ranked candidates, and continue on one snapshot. |
| `outline` | all | Symbols or headings in one file, with optional kind/local-detail filtering and snapshot-bound continuation. |
| `path` | all | A shortest bounded static calls path between confirmed symbols, with optional endpoint file-path disambiguation. |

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
bounded source cards and static relationships. `file_path`/`start_line` or a
`reads` array selects up to eight explicit ranges from indexed source or
`package.json`/`Cargo.toml` for follow-up. Mixed batches retain verified ranges
and identify unindexed or past-EOF inputs as unavailable; a single-range request
with an unavailable input or a batch with no readable ranges returns an error.
Verified ranges can still be incomplete or omitted by the response budget, as
the text reports.
Its `max_bytes` is a total UTF-8 response budget from 2,000 through 32,000 bytes
(default 24,000), including metadata. Read source and hashes are checked against
current disk content.
Lexical matching can miss a paraphrased task; use concrete identifiers or paths.

For Python methods, `expand` and `impact` accept the indexed qualified name
(e.g. `HTTPAdapter.send`) as well as a bare name or an exact ID. Use
`file_path` for duplicate owners or a scoped overload family. If several
definitions remain, copy the desired ID from the matches.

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

Optional `review.sites` lists additional direct call lines omitted by shortest-witness
deduplication and, under `--lsp auto`, provider references matching a heuristic call.
For Python calls, the name must match the exact UTF-16 range. Other
languages match a file and line. Module-level calls may also be included.
When at least one candidate matches the provider,
up to eight further unresolved receiver lines with one indexed candidate may
appear as `heuristic` after the matches. They can refer to unrelated external objects. Check the
confidence on each site. A line can contain
multiple receivers. A semantic match does not prove dispatch, and a missing
match does not rule it out. These sites never seed traversal or test selection.
The review uses its own `limit` and `truncated` flag. Check `review.semantic`
for provider status and workspace omissions. Use `--lsp off` to prevent provider
launches. When calls point only at Python overload declarations, the implementation
can use their candidate lines after validating the overload family against source.
For a Python method with heuristic callers but no direct review sites, a successful
provider lookup may trigger one more lookup on a single direct base method.
This requires a simple earlier class or an explicit relative sibling import.
Check `review.contract` for the base definition and provider status. A
`conditional` site refers to the base contract. Inspect the receiver and
configuration to decide if this implementation could actually be selected.
Aliases, multiple inheritance and possible shadowing can prevent this lookup.
The updated Python call metadata triggers a one-time reindex of existing stores.

The graph excludes heuristic and unresolved bindings, and static extraction gaps or
runtime dispatch may omit dependencies. Go uses static Tree-sitter facts;
unknown receivers retain heuristic confidence. Test association includes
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
to distinguish same-named symbols. If the shortest confirmed path is longer
than the requested response limit, it returns `path_too_long` with its length
instead of sending an oversized path or claiming that no static path exists.
For a successful path, `relationships[i].evidence` is the confirmed static
call from `path[i]` to `path[i + 1]`; endpoint facts are represented only once
in `path`.

In the default MCP profile, start with `explore` to orient or locate source,
then use `expand` or `impact` for a confirmed symbol. With `--tools all` or
direct CLI, start with `search` when a symbol or code term is already known;
use `map` when the task needs a repository overview. FTS query words are prefix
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

Use CodeFacts for definitions, static callers/references, test-associated symbols
and cross-module navigation. For an unfamiliar repository, use `explore`; for a
known symbol, `expand` can be the first request. A direct caller is one graph hop,
not a promise of resolved receiver types. Check each relationship's `confidence`
and `resolution`: an unbound receiver can produce same-name method candidates,
even when only one such method is indexed. Exact symbol IDs disambiguate the
selected definition; they do not prove the receiver's runtime type.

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
`expand` selects a matching symbol or `impact` reviews candidate calls. `map` reports deferred provider status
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
the selected provider's language family, selected definition first, then paths
in order. It opens at most 64 documents and 2 MiB of source. The semantic result
reports the loaded scope and any omissions; a bounded workspace is not a complete
project reference set. clangd and rust-analyzer sessions wait for their readiness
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
release. The optional `server.json` is ready for publication to the official
MCP Registry after the npm package exists; registry metadata is discovery
information, not a hosted CodeFacts service.

## Storage model and scope

Source is parsed into normalized SQLite facts: symbols, static relationships, file hashes, unresolved references, and a derived FTS index. Tree-sitter is the extractor for supported code languages; Markdown uses a small deterministic extractor for headings, lexical heading hierarchy, bounded section text/ranges, and same-document anchor links. It intentionally does not claim full Markdown semantics for tables, images, front matter, or arbitrary cross-file links. FTS is discovery only: every returned structural claim comes from a stored fact with source evidence.

An unchanged repository is hash-skipped. When a source file changes, CodeFacts
reparses only changed source files, then rebinds affected source-spelled static
relationships and re-resolves derived imports against the current fact store.
Each call site remains an independent relationship fact, so evidence does not
overwrite an earlier call at a different line.

Endpoint facts use AST call/annotation nodes for conservative known routing receivers (for example, `app.get("/path", handler)`, template and regular-expression route patterns, and `@GetMapping("/path")`). Query-parameter access such as `searchParams.get("page")` is not an endpoint. Endpoint handlers are returned as `endpoint-ast` / `heuristic` candidates when they match indexed functions or methods.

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
Pass one to eight bare ASCII identifiers, each at most 128 bytes. This mode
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
