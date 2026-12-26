# Models

Harmus talks to **every kind of model**: hosted APIs, aggregators, custom
endpoints, and local runtimes.

## Model ids

A model id is `provider/model`:

```
anthropic/claude-sonnet-4-5-20250929
openai/gpt-5.1
google/gemini-2.5-pro
openrouter/anthropic/claude-sonnet-4-5     ← provider + the rest verbatim
groq/llama-3.3-70b-versatile
ollama/llama3.3                             ← local
local/qwen2.5-7b-instruct                   ← LM Studio / llama.cpp
```

Bare names (no slash) resolve through the default provider.

## Resolution order

1. `--model` flag (any command)
2. `HARMUS_MODEL` environment variable
3. project `.harmus/settings.json` → `"model"`
4. global `~/.harmus/config.json` → `"model"`
5. auto-detect: the first API key present (`ANTHROPIC_API_KEY`,
   `OPENAI_API_KEY`, …) picks a provider; if none, a reachable local
   runtime (Ollama at 11434, LM Studio at 1234) is used.

## API keys

Each provider reads its standard env var, plus an `HARMUS_`-prefixed alias:

| Provider | Key | Alias |
| --- | --- | --- |
| anthropic | `ANTHROPIC_API_KEY` | `HARMUS_ANTHROPIC_API_KEY` |
| openai | `OPENAI_API_KEY` | `HARMUS_OPENAI_API_KEY` |
| google | `GEMINI_API_KEY` (or `GOOGLE_API_KEY`) | `HARMUS_GEMINI_API_KEY` |
| openrouter | `OPENROUTER_API_KEY` | `HARMUS_OPENROUTER_API_KEY` |
| groq | `GROQ_API_KEY` | `HARMUS_GROQ_API_KEY` |
| deepseek | `DEEPSEEK_API_KEY` | `HARMUS_DEEPSEEK_API_KEY` |
| mistral | `MISTRAL_API_KEY` | `HARMUS_MISTRAL_API_KEY` |
| xai | `XAI_API_KEY` | `HARMUS_XAI_API_KEY` |
| together | `TOGETHER_API_KEY` | `HARMUS_TOGETHER_API_KEY` |
| fireworks | `FIREWORKS_API_KEY` | `HARMUS_FIREWORKS_API_KEY` |

Keys can also live in config files (see below).

## Local models

- **Ollama** — `http://localhost:11434/v1` (honors `OLLAMA_HOST`).
  `harmus models` lists installed models live from `/api/tags`-backed
  `/v1/models`.
- **LM Studio / llama.cpp / vLLM / LiteLLM** — the `local` provider points
  at `http://localhost:1234/v1` by default; override with
  `HARMUS_LOCAL_BASE_URL` or config.
- No key required; model ids come back live.

```sh
harmus models local        # local models only
harmus tui --model ollama/llama3.3
```

## Custom providers

Any OpenAI-compatible endpoint, in `.harmus/settings.json` (project) or
`~/.harmus/config.json` (global):

```json
{
	"providers": {
		"my-host": {
			"baseUrl": "https://my-gateway.example.internal/v1",
			"apiKey": "…",
			"kind": "openai"
		},
		"ollama": { "baseUrl": "http://gpu-box.lan:11434/v1" }
	}
}
```

Then `--model my-host/some-model` works everywhere.

## Capabilities

Harmus infers a small capability set from the provider kind and model name:
tool calling, streaming, structured output, vision, and context window. These
are conservative; `harmus doctor`, `model.info`, and `model.resolve` expose
them so the agent does not assume every model behaves the same.

```sh
harmus doctor          # prints capabilities for the resolved model
```

## Per-role routing

A single model remains the default. You can optionally route work by role;
unset roles fall back to the session or default model.

```json
{
        "model": "anthropic/claude-sonnet-4-5-20250929",
        "routing": {
                "planning": "openai/gpt-5.1",
                "implementation": "anthropic/claude-sonnet-4-5-20250929",
                "review": "google/gemini-2.5-pro",
                "summarization": "ollama/llama3.3"
        }
}
```

Environment equivalents: `HARMUS_PLANNING_MODEL`,
`HARMUS_IMPLEMENTATION_MODEL`, `HARMUS_REVIEW_MODEL`,
`HARMUS_SUMMARIZATION_MODEL`. `harmus config` prints the active routing.

## Truncated responses

A stream that ends because the model hit its output token limit is not a
completed answer. Harmus records the finish reason and marks the turn as
truncated:

| Provider | Signal |
| --- | --- |
| OpenAI-compatible (OpenAI, OpenRouter, Groq, DeepSeek, Mistral, xAI, Together, Fireworks, Ollama, LM Studio, llama.cpp) | `finish_reason` `length` or `max_tokens` |
| Anthropic | `message_delta.stop_reason` `max_tokens` |
| Google Gemini | `finishReason` `MAX_TOKENS` |

When a turn is truncated, the agent does not treat it as complete. It tells
you the response was cut off, asks the model to continue from where it
stopped, and refuses to repeat that more than twice. If a tool call was cut
mid-JSON, the provider preserves the parse error and the agent returns it to
the model with instructions to re-issue a complete call instead of executing
partial arguments. Google safety stops (`SAFETY`, `RECITATION`, `BLOCKLIST`,
`PROHIBITED_CONTENT`, `SPII`) and OpenAI-compatible `content_filter` are
reported as errors, not as completed answers.

Raise `max_output_tokens` in config, or narrow the task, when the error says
the limit was hit repeatedly.

## Switching mid-session

In the TUI: `/model ollama/llama3.3` switches without restarting the
session. On the CLI: `--model` per invocation; `harmus models --set …`
persists.

## Offline testing

The `mock` provider never touches the network:

```sh
harmus-core ask "hi" --model mock/echo       # streams text back
harmus-core ask "hi" --model mock/tools      # runs a real bash tool round-trip
harmus-core ask "hi" --model mock/write      # writes mock_output.txt through the write tool
harmus doctor                               # full self-test through the mock
```

Model catalog names reflect what was live at release time — providers
add and retire models constantly; trust `harmus models` over any list
printed in docs.
