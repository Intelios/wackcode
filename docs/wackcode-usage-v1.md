# WackCode usage ledger v1

WackCode owns `~/Library/Application Support/com.wackcode.desktop/usage/v1/YYYY-MM/<writer-uuid>.jsonl`.
TokenTrail reads complete newline-terminated records only, incrementally and read-only.
Files are retained indefinitely, including after chat deletion. Recording is enabled by
default and can be disabled in WackCode Settings > Integrations. No older chats are exported.

Each JSON object contains `v: 1`, UUID `id`, completion timestamp `ts` (epoch milliseconds),
`duration_ms`, `session_id` (owning WackCode chat), nullable `project` (original project root),
nullable `workspace` (execution directory), `provider`, `model`, `purpose`, nullable
`subagent_id`, `outcome`, and nullable `tokens`. Two additive fields may follow: nullable
`provider_name` (the connection's name as the user typed it) and, last, `mode`: `code` (a
project's chat) or `chat` (the Chat area, whose records have a null `project` and the chat's
scratchpad as `workspace`). A no-project chat's records are `mode: "code"` with a null
`project` and the chat's private workspace as `workspace`, indistinguishable from a project
chat's until the chat adopts a folder — after adoption its records carry the project root
like any other. Readers treat an absent `mode` as `code`.

Purposes: `chat`, `subagent`, `title`, `compaction`, `branch_summary`, `goal_verification`,
`commit_message`, `step_summary` (a settled group of steps' one-line label, from its own small
model), `autocomplete` (one suggested follow-up) and `autocomplete_profile` (one writing
profile generation or refresh). A profile can span chats within one area. Attribute its single
record to the chat with the newest sampled message, including that chat’s project and mode.
No message or profile text enters the ledger. Outcomes: `completed`, `failed`, `cancelled`. Sub-agent identity is
independent of purpose: a child's compaction still belongs to that child and parent chat.

`tokens` contains nonnegative integers `input`, `output`, `cache_read`, `cache_write`.
Input excludes both cache categories; output includes reasoning. These four categories
are additive. Null means the provider exposed no usable counts, never estimated usage.
TokenTrail excludes null counts from measured aggregates and calculates API-equivalent
estimated cost using its own pricing table. WackCode's cost fields are not exported.

Identity is `(wackcode, id)`. Retries of ledger delivery preserve the ID; distinct model
invocations get distinct IDs. Readers must deduplicate and tolerate interrupted tails,
replacement files and additive fields. Unsupported versions must be diagnosed, not guessed.
No prompts, responses, titles, tool arguments, URLs, credentials or error bodies are exported.

Coverage is WackCode-managed model calls. Provider-internal attempts without exposed usage,
extension-owned networking and completion data lost to a crash cannot be reconstructed.
