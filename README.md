# Steam Wishlistbot

Steam Wishlistbot is a Rust Discord bot that tracks public Steam wishlists and shows retail and keyshop prices from GG.deals. Prices use the Finland region (`fi`). The bot periodically refreshes stale prices and saves tracked wishlists and cached prices in a local JSON file.

## Setup

You'll need a GG.deals API key and a Discord application with a bot user. Enable the bot's **Message Content Intent** in the Discord Developer Portal, then install the bot in your server with the `bot` and `applications.commands` scopes. The bot registers its slash commands at startup.

Create a `.env` file in the project root.

```dotenv
GG_TOKEN=your_gg_deals_api_key
DISCORD_TOKEN=your_discord_bot_token
```

| Variable | Purpose |
| --- | --- |
| `GG_TOKEN` | Required GG.deals API key. |
| `DISCORD_TOKEN` | Discord bot token. If omitted, only the price updater starts. |
| `DB_PATH` | Optional path to the JSON data file. The local default is `./test.json`. |
| `RUST_LOG` | Optional log filter. Defaults to `info`. |

## Run

With Rust and Cargo installed, run `cargo run --locked` from the project root. Run `cargo test --locked` to execute the test suite.

With Docker Compose, run `docker compose up --build -d`. Compose reads credentials from `.env` and stores the JSON data in the `wishlistbot-data` volume at `/var/lib/wishlistbot/prices.json`.

## Discord commands

Make the Steam account's wishlist publicly visible and pass its numeric SteamID64 to `/addwishlist`. Price views can display a single tracked wishlist or combine all wishlists you've added.

| Command | Description |
| --- | --- |
| `/addwishlist steam_id` | Track a Steam wishlist. |
| `/rmwishlist steam_id` | Stop tracking a wishlist. The Steam ID field suggests wishlists you already track. |
| `/retail` | Browse retail prices. |
| `/keyshop` | Browse keyshop prices. |
| `/menu` | Open the interactive price menu. |
| `/help` | Show command help. |
| `/register` | Ask the bot to send you a direct message. |

The same commands are available with a dot prefix, such as `.retail`.
