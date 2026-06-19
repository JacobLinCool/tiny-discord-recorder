# Discord permissions & gateway intents (least privilege)

## Gateway intents

The recorder requests exactly two **non-privileged** intents in its `Identify`
(`discord-voice::protocol::intents::REQUIRED`):

| Intent | Bit | Value | Why |
|---|---|---|---|
| `GUILDS` | `1 << 0` | 1 | Receive guild/channel context for the joined guild. |
| `GUILD_VOICE_STATES` | `1 << 7` | 128 | Receive `VOICE_STATE_UPDATE` (who is in the channel, session ids) and trigger voice connection. |

Combined bitfield: **`129`**. Verified by the unit test
`protocol::tests::required_intents_value`.

### Why not `GUILD_MEMBERS`

`GUILD_MEMBERS` (`1 << 1`) is **privileged** and is **not** requested. We do not
need it: `VOICE_STATE_UPDATE` payloads include the `member` object (with
`member.user`) for users in the channel, which provides `username`,
`global_name` and the guild `nick`. When any of those are absent we fall back to
the user id (`Identity::display_name`), so names degrade gracefully rather than
requiring a privileged intent. We also never cache the whole guild — only the
identities of users currently in the joined channel.

## Bot permissions (OAuth2 scopes / channel permissions)

The bot needs, on the target voice channel:

- **View Channel** (`VIEW_CHANNEL`)
- **Connect** (`CONNECT`)

It does **not** need Speak, Priority Speaker, Move Members, or any management
permission — it only receives audio. Invite the bot with the `bot` scope and the
two permissions above.

## Token handling

- The bot token is read **only** from the `DISCORD_BOT_TOKEN` environment
  variable.
- It is never written to logs, never returned by any API endpoint, and never
  included in error messages.
- The HTTP API bearer token is a separate secret (`RECORDER_API_TOKEN`).
