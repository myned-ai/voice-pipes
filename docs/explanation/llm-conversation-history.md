# LLM Conversation History — Implementation Spec

**Status**: Implemented  
**Created**: 2026-04-16  
**Scope**: In-memory, per-session conversation history for local and
OpenAI-compatible LLM backends.

---

## 1. Overview

Every voice-pipes session maintains a running conversation history so the LLM
can produce contextual, multi-turn responses. History is accumulated in-memory,
scoped to the lifetime of a single client connection, and automatically
discarded on disconnect.

Two parallel implementations exist, one per LLM pathway:

| Pathway | Struct | File | Lock |
|---------|--------|------|------|
| Local GGUF (candle) | `ConversationMemoryWrapper` | `plugins/llm/gguf/src/memory.rs` | `RwLock<Vec<Message>>` |
| OpenAI-compat API | `OpenAiCompatProcessor` | `plugins/llm/openai-compat/src/lib.rs` | `Mutex<Vec<ChatMessage>>` |

---

## 2. Architecture

```
Client connects
  │
  ▼
runner.rs  ──  builds fresh processor instances per session
  │             (each gets its own empty history vec)
  │
  ├── Local LLM path ──────────────────────────────────────┐
  │   LlmProcessor (inference)                             │
  │     └── wrapped in ConversationMemoryWrapper           │
  │           ├── history: RwLock<Vec<Message>>             │
  │           ├── template: Box<dyn ChatTemplate>           │
  │           └── system_prompt: String                     │
  │                                                        │
  │   Prompt assembly per turn:                            │
  │     [system_prompt] + [all history] + [new user msg]   │
  │     → ChatTemplate::format_messages()                  │
  │     → tokenise → inference → stream                    │
  │     → assistant response appended to history           │
  │                                                        │
  ├── OpenAI-compat path ──────────────────────────────────┐
  │   OpenAiCompatProcessor                                │
  │     ├── history: Mutex<Vec<ChatMessage>>                │
  │     └── config (base_url, model, api_key, …)           │
  │                                                        │
  │   Prompt assembly per turn:                            │
  │     if input is pre-formatted (contains chat tokens):  │
  │       → send as single user message (no double-wrap)   │
  │     else:                                              │
  │       → [system] + [history] + [user] as ChatMessages  │
  │     → HTTP POST to /chat/completions                   │
  │     → assistant response appended to history           │
  │                                                        │
Client disconnects → session dropped → history freed
```

### 2.1 Per-session instantiation

In `transport/serve/runner.rs`, every new client connection triggers a fresh
`build_processors()` call. This gives each session:

- Its own `ConversationMemoryWrapper` (or `OpenAiCompatProcessor`) instance
- An empty history `Vec`
- A dedicated audit/trace channel

No history is shared across sessions.

### 2.2 Chat templates (local LLM only)

`ChatTemplate` trait in `plugins/llm/gguf/src/chat_template.rs` formats the
`[system, history…, user]` message array into the model-specific prompt string:

| Template | Format | Models |
|----------|--------|--------|
| `ChatMlTemplate` | `<\|im_start\|>role\ncontent<\|im_end\|>` | SmolLM2, Qwen, Mistral |
| `Llama3Template` | `<\|begin_of_text\|><\|start_header_id\|>role…` | Llama 3.x |

### 2.3 System-prompt KV-cache prefill

For local models, `plugins/llm/gguf/src/prefill.rs` can pre-compute the system prompt
into the KV-cache at startup. On each turn `reset_cache()` restores the
prefill snapshot so only conversation tokens (history + new user message) need
processing. That needs a backend that takes a batch of tokens at an offset;
candle 0.9's quantized Llama and Gemma 3 do not, so the option is refused at
load with a warning and every turn is fed from position zero.

### 2.4 Pre-formatted prompt detection

When `OpenAiCompatProcessor` receives input that already contains chat-template
tokens (`<|im_start|>` or `<|begin_of_text|>`), it sends the entire string as
a single user message to avoid double-wrapping. This is the interop mechanism
when the processor is wrapped inside a `ConversationMemoryWrapper`.

---

## 3. Configuration

Settings that affect prompt construction:

| Setting | Section | Default | Notes |
|---------|---------|---------|-------|
| `system_prompt` | `[text]` | `"You are a helpful assistant…"` | Prepended to every turn |
| `history_max_turns` | `[text]` | `20` | Most user/assistant pairs kept; see section 3.1 |
| `max_tokens` | `[text]` | `256` | Max **completion** tokens, not context window |
| `temperature` | `[text]` | `0.6` – `0.7` | Sampling temperature |
| `chat_template` | `[text]` | `"chatml"` | Template format (local only) |
| `prefill_cache` | `[text]` | `false` | Pre-cache the system prompt's KV entries. Needs a backend that continues a batch at an offset: Llama-family models do since candle 0.11; Gemma 3 does not, so there it warns and the prompt is computed each turn |

### 3.1 How the history is bounded

Both processors keep at most `history_max_turns` pairs and drop the oldest
first. The retained history starts with a user message where there is one.

- **OpenAI-compatible:** past the cap, the history is trimmed to the newest
  half in one go (20 to 10 by default). Between trims each prompt extends the
  last one, so the server's prompt cache covers everything but the newest
  messages. Dropping one turn per turn would change the beginning of the
  history every time and leave only the system prompt cached.
- **Local GGUF:** the oldest turns beyond the cap are dropped each turn, and
  the content is also capped at 256 KiB. Its KV cache is reset to the system
  prompt on every turn, so trimming in batches would save nothing.

---

## 4. Known Limitations

| # | Limitation | Impact |
|---|-----------|--------|
| 1 | **Old turns are forgotten** — turns past the cap are dropped, not summarised | Details given early in a long call are lost; raise `history_max_turns` to keep more |
| 2 | **The cap counts turns, not tokens** | A few very long turns can still exceed the model's context window |
| 3 | **No persistence** — history lives only in memory | Reconnecting starts a blank conversation |
| 4 | **Dual history bookkeeping** — when `OpenAiCompatProcessor` is wrapped in `ConversationMemoryWrapper`, both maintain separate histories | The pre-formatted detection heuristic works but is fragile |

---

## 5. Future Work

- **Token-aware truncation** — count tokens per message and evict oldest turns
  when approaching the limit.
- **Persistent history** — optional storage backend (SQLite / file) for
  session resume.
- **Unified history layer** — single history implementation shared by both
  local and OpenAI-compat paths, eliminating the dual-bookkeeping issue.
