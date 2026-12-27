# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Babyrite is a Discord bot that automatically generates previews for Discord message links and expands GitHub permalinks into code blocks. Built with Rust (edition 2024), using twilight (`twilight-gateway` / `twilight-http` / `twilight-model`) for the Discord API and Tokio for async runtime.

## Common Commands

```bash
cargo build                                    # Debug build
cargo test --verbose                           # Run all tests
cargo fmt --all -- --check                     # Check formatting
cargo clippy --all-targets --all-features      # Lint
cargo llvm-cov --all-features --workspace      # Code coverage
```

## Architecture

The bot listens for Discord messages containing links and expands them into embeds or code blocks.

**Entry flow:** `main.rs` → loads config → initializes logging → starts a twilight `Shard` → `Gateway::next_event` yields events → spawns `event::handle` per gateway event → `event.rs` handles messages → `reply.rs` builds the outgoing messages

**Key modules:**

- **`config.rs`** — Singleton config via `OnceLock`. Loads from TOML file (`CONFIG_FILE_PATH` env var) or defaults. `EnvConfig` handles env vars (`DISCORD_API_TOKEN`).
- **`context.rs`** — `BotContext` (twilight HTTP client + reqwest client for GitHub), shared as `Arc<BotContext>` with every event task.
- **`gateway.rs`** — `Gateway` wraps the shard. A shard without an active session that yields nothing for `STALL_TIMEOUT` (300 s) has stalled; since a session can be lost without an item, detection takes 300–600 s. `Gateway` then replaces the shard inside the process: the first replacement resumes the session, later ones start a new one. The replacement shares the identify queue, which is what keeps the bot below Discord's daily IDENTIFY limit, so do not turn this into a process restart. Only a fatal close ends the process.
- **`event.rs`** — `handle()` dispatches each gateway event. Filters bot/non-guild messages, parses up to 3 Discord links and 3 GitHub permalinks per message, sends expanded content as replies.
- **`cache.rs`** — `moka::future::Cache` instances for guild channel lists, individual channels and role permissions (`GUILD_ROLE_CACHE`, fetched via `GET /guilds/{id}/roles`) (500 entries, 1h TTL, 1h TTI). Lookup cascade: channel cache → guild list → recorded miss (`MISSING_CHANNEL_CACHE`, 5 min TTL, generation-stamped) → active threads. A channel found nowhere — hidden from the bot by Discord's channel obfuscation, deleted, or bogus — is `ChannelLookupError::NotFound`, which `Preview::get` reports as the policy rejection `PreviewError::NotFound` (logged at `debug`). `invalidate_channel()` drops the channel caches (and the recorded miss) on channel/thread gateway events and `invalidate_guild_roles()` drops the role cache on ROLE_* and GUILD_CREATE, since cached overwrites and role permissions feed the visibility policy.
- **`expand.rs`** — `ExpandedContent` enum: `Embed` (a twilight `Embed`) for Discord previews, `CodeBlock` for GitHub files. `ExpandError` unifies error types.
- **`reply.rs`** — `build_messages()` turns `ExpandedContent` into the `OutgoingMessage`s (plain data, sent by `event.rs` via `create_message`): every message replies to the request — embeds share one reply, each code block is its own reply. The mention policy (reply ping only for the preview, nothing for code blocks) lives here.
- **`expand/discord.rs`** — Regex-based parsing of Discord message URLs (production/PTB/Canary). `Preview::get` holds the whole visibility policy: guild boundary, NSFW, Spoiler Channels, permissions, privacy. `Visibility` evaluates Discord's permission algorithm over every role combination a member could hold, and members with personal overwrites are looked up individually (uncached, since role changes are not observable without the `GUILD_MEMBERS` intent; at most `MAX_MEMBER_LOOKUPS` per link).
- **`expand/github.rs`** — Parses GitHub permalinks with commit SHAs and optional line ranges (`#L10-L20`). Streams raw content and aborts the transfer once `max_lines` (default 50) worth of lines have arrived; the 1MB limit applies to the retained bytes actually read, not to `Content-Length`. For ranged permalinks, lines before the range start are counted but not retained (bounded separately by `MAX_SKIPPED_BYTES`), so `build_code_block` receives a body that starts at the range start.
- **`utils.rs`** — `language_from_extension()` maps file extensions to syntax highlighting language names.

## Patterns & Conventions

- **Error handling:** `thiserror::Error` for domain enums (`PreviewError`, `GitHubExpandError`, `BabyriteConfigError`), `anyhow::Result` + `anyhow::Context` for propagation.
- **Statics:** `OnceLock` for config, `LazyLock` for compiled regexes and moka caches. Runtime clients live in `Arc<BotContext>`, not statics.
- **Lint enforcement:** `#![deny(clippy::all)]` in `main.rs`.
- **Logging:** `tracing` macros (`info!`, `error!`, `debug!`). JSON or compact format based on config.
- **Testing:** Unit tests in `#[cfg(test)]` modules within each source file. No integration tests. Tests use pure data structures without mocking; twilight models without `Default` (`Channel`, `Message`) are built from JSON via `serde_json` (dev-dependency). The exception is `gateway.rs`, which uses a fake `Connection` with tokio's paused clock, and a real `Shard` against a server on localhost (`gateway/fake_server.rs`).
- **Commits:** Conventional commits (`feat:`, `fix:`, `chore:`, `ci:`, `refactor:`, `docs:`). Release-please automates versioning and CHANGELOG.
- **Docker:** Multi-stage build with cargo-chef for layer caching, distroless runtime image (`gcr.io/distroless/cc-debian12`).

## Environment Variables

- `DISCORD_API_TOKEN` (required) — Bot authentication token
- `CONFIG_FILE_PATH` (optional) — Path to `config.toml`
- `RUST_LOG` (optional) — Log level filter. Takes precedence over the `[log] level` config setting when set. If unset, the config value (default `babyrite=info`) is used. A correlation span (`message_id`/`guild_id`/`channel_id`) wraps each request; `[log] format = "json"` emits structured JSON for Loki etc.
