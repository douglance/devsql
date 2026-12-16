# DevSQL workflow catalog

Use these recipes to compose DevSQL methods for agent research and maintenance. They are starting points, not automatic jobs: choose only the steps needed for the request, discover current inputs with `codemode_search`, and inspect the execution and its individual results. Set `repo` explicitly for repository-specific calls and bound result sizes, dates, and log windows where supported. Never save retrieved conversations, commands, credentials, or machine-specific values in a reusable recipe.

## Choose a tool or a workflow

A **tool** has a defined operation, inputs, result, and side effects. Use it directly when one operation answers the request. A **workflow** is a reusable procedure that combines tools and judgment to reach a goal; intermediate results determine which steps run. An agent skill supplies these instructions and recipes; it is not a separate DevSQL operation.

Keep `gather` as a tool: its bounded bundle is already an implemented, reusable operation. Do not turn each recipe into a new tool simply because its steps repeat. Consider a new tool only when repeated, validated use reveals a stable contract that benefits from implementation, and define its inputs, outputs, errors, side effects, and compatibility first. A recipe with changing evidence, branches, or user judgment remains a workflow. The history scan below suggests candidates; it does not establish that a new tool is needed.

## Tool catalog

Names are the `devsql.*` methods discovered through Code Mode; the direct CLI provides corresponding commands. Discover signatures before calling them.

| Purpose | Tools | What they do and important limits |
| --- | --- | --- |
| Query history and data | `schema`, `query`, `recall`, `gather`, `session_search`, `session` | Inspect tables, run SQL, find prior work, get a bounded context bundle, search full Codex conversations, or read one exact conversation in pages. `gather` can truncate; check its notes. |
| Inspect code and changes | `search`, `context`, `history`, `diff`, `impact`, `timeline` | Find symbols, inspect a file and its history, compare refs, find possible dependents, or list recent commits, new files, and Claude file writes by area. `timeline` returns the newest events up to `limit`; to poll, pass its `cursor` as `after`, drop repeats by `id`, and repeat while `truncated` is true. Commits merged later with older dates need a fresh read without `after`. Agent writes are the calls Claude made, including any that failed. The live page is CLI only. `impact` requires the optional `tree-sitter-ast` feature. |
| Search Grok history | `grok_status`, `grok_search` | Check coverage or search global Grok messages. Both refresh the local index; Grok is not included in `recall` or `gather`. |
| Refresh Grok history | `grok_sync` | Refresh local replicas and optionally backfill from the gateway; this updates local data and may access the gateway. |
| Query shared history | `shared_query` | Read machine-labeled snapshot tables; check coverage and freshness. |
| Export or publish history | `shared_export`, `shared_sync` | Write a local snapshot or publish one to a Tailscale host over SSH. Snapshots can contain sensitive history and are not generally redacted. Run only when the request authorizes the destination and operation. |

`codemode_search`, `codemode_execute`, `codemode_execution`, `codemode_decide`, and `codemode_cancel` are the Code Mode interface for discovering and running methods, not additional DevSQL research workflows.

## Research workflows

| Trigger | Inputs | Compose in order | Return and limits |
| --- | --- | --- | --- |
| Resume a topic | terms, repo, result limit | `recall` for prior work; inspect matching sessions or threads with `schema` and `query`; check current repo state separately. | Relevant evidence with source and date; search matches are leads, not proof of current state. |
| Orient before a change | terms, repo, budget | `gather`; inspect section notes and truncation; follow up with `query`, `search`, or `context` for missing details. | Prior work, current files, and gaps. A budgeted gather is not exhaustive. |
| Find and understand code | symbol, repo; chosen file | `search`; choose a match; run `context` and `history` independently; optionally `impact`. | File, symbols, history, and potential dependents. `impact` needs the optional `tree-sitter-ast` build feature; its absence must not discard other results. |
| Review a change | base, head, repo; chosen files | `diff`; select affected files; run `context`, `history`, and optionally `impact`. | Changed files and possible callers. This is a lead for review, not proof that tests or deployment passed. |
| Analyze conversation or command history | question, sources, time range | `schema` for each table; `query` for bounded counts or records; inspect representative source rows before drawing conclusions. | Counts, scope, dates, and source identity. Deduplicate overlapping sources and distinguish correlation from causation. |
| Research across machines | question, available snapshot directory or host, time range | `shared_query` `shared_snapshots` for coverage; query machine-labeled tables; compare missing and stale machines before interpreting results. | Results with `_machine` and snapshot freshness. Snapshots can lag and may contain private conversation or command content. |
| Find a Grok decision | terms, optional bot | `grok_status`; `grok_search`; inspect matching `grok_messages` with `schema` and `query` if more context is needed. | Matches, bot and provenance, and coverage gaps. Grok is global and absent from `recall` and `gather`; local replicas can be incomplete. |
| Investigate a macOS event | process or subsystem, time window, repo | `schema` for `macos_logs`; `query` with a narrow log window and predicate; inspect warnings and, when relevant, correlate with bounded `command_events`. | Timestamped events and provenance, including timeout or row-cap warnings; correlation alone does not establish cause. |

## Maintenance workflows

Run these only when the requested work authorizes the changes; research does not implicitly publish history or request a gateway backfill.

| Trigger | Inputs | Compose in order | Return and limits |
| --- | --- | --- | --- |
| Refresh shared history | source machine, authorized Tailscale host | Run `shared_sync` on the source machine; on the host, use `shared_query` to check its `shared_snapshots` entry and freshness. Use `shared_export` only when a local snapshot is explicitly needed. | Publication result and observed host snapshot. The snapshot may contain private conversations and commands; it is not generally redacted. A host-side check does not prove every source record was included. |
| Refresh Grok coverage | optional bot and backfill scope | Check `grok_status`; run `grok_sync` with the requested scope; check `grok_status` again and inspect ingest errors. | Before/after coverage and remaining gaps. Status itself updates the local index, and gateway backfill can remain incomplete. |

### Example: file investigation

After discovering the current signatures, supply a real repository and file and run this as one `codemode_execute` program:

```js
const repo = "/path/to/repository";
const file = "src/example.rs";
async function capture(read) {
  try { return { ok: true, value: await read() }; }
  catch (error) { return { ok: false, error: String(error) }; }
}
const [context, history, impact] = await Promise.all([
  capture(() => devsql.context({ repo, file })),
  capture(() => devsql.history({ repo, file, limit: 10 })),
  capture(() => devsql.impact({ repo, file })),
]);
return { context, history, impact };
```

`capture` retains successful results and a readable error if a feature-dependent step fails. Inspect each result before using it; follow with targeted source reads. The paths above are parameters, not sample data to execute unchanged.

## Evidence behind the candidates

A literal `command LIKE '%devsql %'` scan of `command_events` in shared snapshots showed `gather`, `recall`, `schema`, and `query` used together within sessions. This is a broad candidate filter, not a count of distinct invocations or successful uses. These co-occurrences suggest compositions; they do not establish order, intent, or success. The other recipes are proposed from DevSQL's available methods, not claimed observations of recurring sequences.

The scan includes only history retained in those snapshots. A missing machine, stale snapshot, pruned history, MCP call stored outside `command_events`, syntax variation, or repeated/copied command can change the result. No claim of complete lifetime coverage follows from the absence of a match. Refresh authorized snapshots and inspect source-specific ingest errors before making a coverage claim.

To reproduce the broad scan, run `devsql shared query` with:

```sql
SELECT _machine, source, COUNT(*) AS records,
       COUNT(DISTINCT session_id) AS sessions,
       MIN(timestamp) AS first_seen, MAX(timestamp) AS last_seen
FROM command_events
WHERE command LIKE '%devsql %'
GROUP BY _machine, source;
```

For co-occurrences, group the same filtered rows by `_machine`, `source`, and non-null `session_id`, compute `MAX(command LIKE '%devsql gather %')`, `MAX(command LIKE '%devsql recall %')`, `MAX(command LIKE '%devsql schema%')`, and `MAX(command LIKE '%devsql query %')`, then sum each pair of indicators by source. Do not add counts from overlapping tables as if they were independent events.
