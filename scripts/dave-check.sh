#!/usr/bin/env bash
#
# dave-check.sh — live DAVE verification against real Discord.
#
# Loads credentials from .env (DISCORD_BOT_TOKEN, DISCORD_GUILD_ID, optional
# DISCORD_CHANNEL_ID) and runs the dave_check example: it joins a voice channel
# advertising DAVE protocol v1 and logs the MLS group-join lifecycle.
#
# To exercise end-to-end audio DECRYPTION, have a real Discord client join the
# same voice channel and speak while this runs (a lone bot forms no DAVE group).
set -euo pipefail
cd "$(dirname "$0")/.."

if [ -f .env ]; then
  set -a
  # shellcheck disable=SC1091
  . ./.env
  set +a
fi

: "${DISCORD_BOT_TOKEN:?set DISCORD_BOT_TOKEN (in .env)}"
: "${DISCORD_GUILD_ID:?set DISCORD_GUILD_ID (in .env)}"

export DAVE_CHECK_SECONDS="${DAVE_CHECK_SECONDS:-45}"
exec cargo run --quiet -p discord-voice --features live --example dave_check
