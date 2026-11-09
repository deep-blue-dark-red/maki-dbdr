-- Shared policy for the Python sandbox: which registered tools a script may
-- call for a given audience, and the preamble every sandboxed run starts
-- with. code_execution gates the workflow audience behind the session
-- toggle; the workflow harness passes workflow=true for registered
-- workflows, the sanctioned context for that grant.

local M = {}

local ERROR_PREFIX = "[ERROR] "

-- `asyncio.gather` cancels its siblings the moment one call raises, throwing away
-- results the model already paid for, so `gather` awaits each call in its own
-- `try` instead. Awaiting one at a time is still concurrent: every call was made
-- before the first await, so they all sit pending and the host dispatches them in
-- one batch. Tasks look like the obvious fix, but monty 0.0.21 fails the whole
-- gather on an external call error rather than raising inside the awaiting task,
-- and a coroutine wrapper is lazy, so a call handed over that way would run alone.
-- Only `RuntimeError` is caught, the shape a failed tool call arrives in; a
-- TypeError from the script itself must still stop the run.
local PREAMBLE = ([[
import re
import asyncio
import sys
import os
import json
async def gather(*calls):
    if len(calls) == 1 and isinstance(calls[0], list):
        calls = calls[0]
    results = []
    for c in calls:
        try:
            results.append(await c)
        except RuntimeError as e:
            results.append('%s' + str(e))
    return results
]]):format(ERROR_PREFIX)

-- `alias` covers hyphens; what is left is a name no substitution can fix, like
-- a leading digit. Binding it would raise a SyntaxError the model cannot act on.
local PY_IDENTIFIER = "^[%a_][%w_]*$"

-- Shared predicate so advertised == callable. The interpreter is a calling
-- convention, not a capability grant: a read-only subagent must not reach
-- edit/write through Python. `workflow` unlocks the tools reserved for
-- workflow mode; a caller passing it takes responsibility for that grant.
function M.interpreter_tools(tools, audience, workflow)
  local out = {}
  for _, t in ipairs(tools) do
    local aud = {}
    for _, a in ipairs(t.audiences) do
      aud[a] = true
    end
    if aud[audience] and (aud.interpreter or (workflow and aud.workflow)) then
      t.workflow_only = not aud.interpreter
      out[#out + 1] = t
    end
  end
  return out
end

M.ERROR_PREFIX = ERROR_PREFIX
M.PREAMBLE = PREAMBLE
M.PY_IDENTIFIER = PY_IDENTIFIER

return M
