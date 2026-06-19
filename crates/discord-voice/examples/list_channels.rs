//! List the voice channels of a guild and how many members are currently in
//! each — discovery only, the bot never joins. Used to find which channel to
//! point the recorder at.
//!
//! Env: DISCORD_BOT_TOKEN, DISCORD_GUILD_ID (see .env / scripts/dave-check.sh).

use discord_voice::live;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let token = std::env::var("DISCORD_BOT_TOKEN").expect("missing DISCORD_BOT_TOKEN");
    let guild_id: u64 = std::env::var("DISCORD_GUILD_ID")
        .expect("missing DISCORD_GUILD_ID")
        .parse()
        .expect("guild id must be u64");

    let channels = live::discover_voice_channels(&token, guild_id)
        .await
        .expect("failed to discover voice channels");

    for (id, name) in &channels {
        println!("CHANNEL {id}\t{name}");
    }
}
