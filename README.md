# decision-mcp

A stdio MCP 2026-07-28 server for System One decision models, with a
Playwright-driven browsing loop on top. OpenCode pools it directly because it
negotiates the modern protocol natively (`server/discover`, stateless
per-request metadata, `resultType`, cacheable result fields); no
`mcp-modern-proxy` wrap is needed.

Decision tools take the model as a parameter (`<provider>/<model-id>`), so one
server reaches any System One-compatible endpoint: Venice Jev/Clef, Databricks
OpenJev/Jev, or anything else with the same `/v1/decisions` wire shape.

## Tools

| Tool | Purpose |
| --- | --- |
| `ask` | Batch typed `noul` / `choice` / `score` questions against one state |
| `check` | Yes/no probability (`noul`) |
| `choose` | Pick one option with per-option probabilities and confidence |
| `score` | Ordered rubric score with level probabilities and confidence |
| `browse` | Drive Playwright toward a task; the decision model picks each click/type/back/done step (~0.3 s/step, no LLM tokens per step) and returns a trace and final page |

Input and output JSON schemas are derived from the Rust types (`schemars`), so
clients get typed schemas (`$defs/Question`, `$defs/Answer`, output schemas).

`browse` spawns a legacy Playwright MCP child process (`--playwright`), keeps
it alive for the server process, and calls `browser_navigate`,
`browser_evaluate`, `browser_click`, `browser_type`, and
`browser_navigate_back`. Each step extracts page state from the DOM with one
`page.evaluate`: viewport/modal visible text plus a priority-ordered list of
interactive elements (in-viewport content first) with stable `data-dm-ref`
selectors, capped at 80 candidates and sized to `--context-tokens`.

- `action` (choice): `click_<ref>`, `type_<ref>_<index>`, `back`, or `done`
- `goal` (noul): every requested value or outcome is visible in `page_text`

It stops on `done`, confidence thresholds (goal/stuck ≥ 0.85), step cap, or
time budget. `ok` reports whether the run reached `done` or `goal_achieved`;
`goal_confirmed` is the separate goal-watcher agreement flag
(`goal_reached ≥ 0.85`). Literal strings the model may type (search queries,
logins) are passed in `texts` because decision models cannot generate text.

## Install

```sh
nix profile add github:atomic-235/decision-mcp-flake
```

## Configuration

Everything environment-specific is a CLI parameter:

```sh
decision-mcp \
  --provider venice=https://api.venice.ai/api/v1/decisions \
  --key-env venice=VENICE_API_KEY \
  --provider databricks=https://<workspace_host>/ai-gateway/typesafe/v1/systemone \
  --key-env databricks=DATABRICKS_TOKEN \
  --default-model venice/jev-latest \
  --playwright "playwright-mcp-secure --caps=devtools --codegen typescript"
```

| Flag | Meaning |
| - | - |
| `--provider NAME=URL` | System One decision endpoint (repeatable) |
| `--key-env NAME=VAR` | Env var holding the bearer key for provider `NAME` (repeatable) |
| `--default-model PROVIDER/MODEL` | Used when a tool call omits `model` |
| `--playwright COMMAND` | Legacy Playwright MCP command (default `playwright-mcp`) |
| `--context-tokens TOKENS` | Context budget for browse state + questions (default 32000, min 2000) |

Example models:

- `venice/jev-latest`, `venice/clef-api`
- `databricks/system.ai.openjev-qwen35-4b`

Keys are read from the configured env var at call time, so wrappers such as
`with-nono` can inject them without writing secrets into args or config.

## OpenCode

```jsonc
{
  "mcp": {
    "servers": {
      "decision": {
        "type": "local",
        "command": [
          "with-nono", "ai", "decision-mcp",
          "--provider", "venice=https://api.venice.ai/api/v1/decisions",
          "--key-env", "venice=VENICE_API_KEY",
          "--default-model", "venice/jev-latest",
          "--playwright", "playwright-mcp-secure"
        ],
        "cwd": "~",
        "pool": true
      }
    }
  }
}
```

## Build

```sh
nix build .#static     # static musl binary, published as the release asset
nix build .#default    # the asset, fetched back
cargo test --locked    # protocol, provider routing, and browsing tests
```

The release workflow builds `.#static`, publishes `decision-mcp-linux-x86_64`,
writes the hash into `version.json`, and verifies that `.#default` consumes the
published asset before committing.
