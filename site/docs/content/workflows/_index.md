+++
title = "Workflows"
weight = 22
[extra]
group = "Guides"
+++

# Workflows

A workflow is a named automation with a contract: input goes in as JSON, output comes back as JSON that must match a schema you set when the workflow was created. Maki runs the script in its Python sandbox, records every run, and validates the result before anyone sees it.

The point is the arc from agent to no agent. A young workflow calls `subtask(...)` and thinks with a model. Every run is logged as an input/output pair, so the history doubles as training data. When a script version passes all of its test cases without a single subtask call, it is promoted to **agentless**: it runs, correctly, for zero tokens.

## Create one

Ask the agent. It calls the `workflow` tool with `action="scaffold"` and the schemas, then writes the script and test cases with its normal tools:

```
Create a workflow "issue_triage" that takes {"text": "..."} and returns
{"label": "bug" | "question" | "feature", "confidence": number}.
Scaffold it, write the script, and test it until green.
```

The best time to create one is right after the agent did the task by hand. `action="capture"` writes that session's tool calls, with their arguments and results, to `docs/trace.md` in the workflow folder. The agent then writes the script from the trace rather than from memory:

```
That worked. Scaffold a workflow "release_notes" for it, capture this
session, and write the script from the trace.
```

Scaffold lays out one folder under `~/.maki/workflows/<name>/`:

```
workflow.json     manifest: schemas, version, timeout, agentless flag
README.md         what it does, how to call, a metrics block maki keeps fresh
scripts/
  workflow.py     the entrypoint the harness runs
tests/
  cases/*.json    eval cases: an input, and optionally an expected output or a check
logs/
  runs.ndjson     one JSON line per run, ever
  <runid>.log     full stdout of that run
docs/             your design notes
data/             scratch: fitted parameters, cached tables
```

The script contract is small. `INPUT` holds the parsed input. Print progress as you go, it streams to the live view and the run log. Return a dict matching the output schema, the return value is what gets validated:

```python
print(f"triaging {len(INPUT['text'])} chars")
r = await subtask(description="classify", prompt=..., output_schema=LABEL_SCHEMA)
return {"label": json.loads(r)["label"], "confidence": 0.9}
```

## Train it

`workflow test` runs every case in `tests/cases/` and grades each one: schema-valid output, and the fields your `expect` names must match. A case looks like:

```json
{
  "name": "crash-report",
  "input": { "text": "it segfaults on startup" },
  "expect": { "label": "bug" }
}
```

`expect` is a subset. Extra keys in the output are fine, so an output shaped by a model stays testable where it is deterministic.

Some outputs have no fixed value to pin, like a summary. Give the case a `check`: Python that sees `INPUT` and `OUTPUT` and returns `True` when the output is acceptable. It runs in the sandbox with no tools and no files.

```json
{
  "name": "short-summary",
  "input": { "text": "..." },
  "check": "return len(OUTPUT['summary']) < 200 and OUTPUT['label'] in ['bug', 'question', 'feature']"
}
```

A model in the loop can pass a case once and fail it the next time. `repeat` runs each case several times and passes it only when every repeat does:

```
workflow test, name "issue_triage", repeat 5
```

When a run goes wrong in real use, `action="case"` with the run id copies its input into `tests/cases/`. A run that ended well also pins its output as `expect`. The failure is then a case the next script version has to pass.

The report names the failing case and the error, the agent fixes the script, you ask for `test` again. Passing every case with zero subtask calls flips the manifest to `agentless`. A changed script that passes earns a version bump, so `runs.ndjson` always says which version produced which outcome.

## Run it

Four ways:

- Ask the agent, or run the tool yourself: `workflow run` with `name` and `input`. The system prompt lists the registered workflows by name, so the agent knows they exist before it repeats the steps by hand.
- From a `code_execution` script: `await workflow(action="run", name=..., input=...)`. A workflow script cannot run other workflows.
- From the shell, with no model and no tokens: [`maki workflow run`](/docs/cli/#maki-workflow).
- The `/workflows` screen: browse the registry with versions, success rates, and last-run age. `Enter` inspects, `Ctrl+R` hands a run request to the chat, `Ctrl+N` starts a create conversation, `Ctrl+E` opens the folder in your editor. Runs always go through the agent and its permission prompts, nothing executes behind your back.
- Schedule it with the `cronjob` tool: `maki -p` headless runs can call `workflow run` like any session would.

Every run appends to `logs/runs.ndjson` with status, duration, subtask call count, what those subtasks cost, and the input and output. Set `model` at scaffold time to choose the default model for the workflow's subtask calls. The record also names the session the run happened in and the `description` of each subtask call. The session log lists each subagent by that description, in call order, so the agent retraining a workflow can open the transcripts and read why a run went wrong. The README's metrics block tracks the recent success rate and the subagent cost per run, and maki rewrites only that block.

## Retiring the agent

The logs are the curriculum. When a workflow is stable, rework the script to decide without a model:

- Replace the subtask call with rules over fields you control.
- Fit a small model offline, from `runs.ndjson`, and ship the parameters in `data/` (a weights file the script loads with `open()`). A linear scorer over a handful of features covers many classification tasks, and the sandbox's `math` is enough to evaluate one.
- Keep the cases as the regression net. Same tests, new mechanism, and promotion to agentless is the receipt.

Scripts can read and write freely inside their own workflow folder and nowhere else. Anything outside goes through the ordinary tools with their permission prompts, including every `subtask` call, so an agentless workflow is also a workflow that cannot spend tokens or touch files you did not give it.

The full parameter reference for every action is on the [tools page](/docs/tools/#workflow).
