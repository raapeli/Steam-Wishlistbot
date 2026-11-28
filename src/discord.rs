use poise::serenity_prelude as serenity;
use std::sync::Arc;
use std::vec;

use crate::common::{PriceEntry, PriceType};
use crate::ggdeals::GGDealsHandler;

struct Data {
    handler: Arc<GGDealsHandler>,
}

struct PageState<'a> {
    page: usize,
    all_prices: &'a [PriceEntry],
    price_type: PriceType,
    total_pages: usize,
    author_id: u64,
    selected_wishlist: Option<u64>,
    ctx_data: &'a Data,
}

type PoError = Box<dyn std::error::Error + Send + Sync>;
type Context<'a> = poise::Context<'a, Data, PoError>;

const ITEMS_PER_PAGE: usize = 21;

async fn paginate_prices(ctx: Context<'_>, initial_price_type: PriceType) -> Result<(), PoError> {
    let mut price_type = initial_price_type;
    let author_id = ctx.author().id.get();
    let mut selected_wishlist: Option<u64> = None;

    let mut all_prices: Vec<PriceEntry> =
        ctx.data()
            .handler
            .get_prices_by_discord_id(author_id, selected_wishlist, price_type);
    let mut total_items = all_prices.len();
    let mut total_pages = total_items.div_ceil(ITEMS_PER_PAGE);
    let mut current_page = 0;

    async fn make_page_reply(
        state: PageState<'_>,
    ) -> (serenity::CreateEmbed, Vec<serenity::CreateActionRow>) {
        let total_items = state.all_prices.len();
        let start = state.page * ITEMS_PER_PAGE;
        let end = std::cmp::min(start + ITEMS_PER_PAGE, total_items);
        let page_items = &state.all_prices[start..end];

        let prev_btn = serenity::CreateButton::new("prev_btn")
            .label("prev")
            .style(serenity::ButtonStyle::Secondary)
            .disabled(state.page == 0);

        let next_btn = serenity::CreateButton::new("next_btn")
            .label("next")
            .style(serenity::ButtonStyle::Secondary)
            .disabled(state.page >= state.total_pages.saturating_sub(1));

        let nav_buttons = serenity::CreateActionRow::Buttons(vec![prev_btn, next_btn]);

        let options: Vec<serenity::CreateSelectMenuOption> = PriceType::all_variants()
            .iter()
            .map(|variant| {
                serenity::CreateSelectMenuOption::new(variant.display_title(), variant.custom_id())
                    .description(format!("View prices from {}", variant.display_title()))
                    .default_selection(*variant == state.price_type)
            })
            .collect();

        let select_menu = serenity::CreateSelectMenu::new(
            "navMen",
            serenity::CreateSelectMenuKind::String { options },
        );

        let mut wishlist_options = vec![
            serenity::CreateSelectMenuOption::new("All my wishlists", "all_wishlists")
                .description("Combine every registered steamid")
                .default_selection(state.selected_wishlist.is_none()),
        ];

        let user_wishlists = state.ctx_data.handler.get_users_for(state.author_id);
        let description = if total_items > 0 {
            format!(
                "Page {} of {} · Current price / historical low",
                state.page + 1,
                state.total_pages
            )
        } else if user_wishlists.is_empty() {
            "Track a Steam wishlist with `/addwishlist` to see prices.".to_string()
        } else {
            let has_games = user_wishlists.iter().any(|&(id, count)| {
                state
                    .selected_wishlist
                    .is_none_or(|selected| selected == id)
                    && count > 0
            });
            if !has_games {
                "There are no games in this wishlist view.".to_string()
            } else if state
                .ctx_data
                .handler
                .has_uncached_prices(state.author_id, state.selected_wishlist)
            {
                "Prices are pending. Check again shortly.".to_string()
            } else {
                "No prices are available for these games.".to_string()
            }
        };
        for (steamid, count) in user_wishlists {
            wishlist_options.push(
                serenity::CreateSelectMenuOption::new(
                    format!("SteamID {steamid} ({count} game(s))"),
                    format!("user_{steamid}"),
                )
                .default_selection(state.selected_wishlist == Some(steamid)),
            );
        }

        let wishlist_menu = serenity::CreateSelectMenu::new(
            "wishMen",
            serenity::CreateSelectMenuKind::String {
                options: wishlist_options,
            },
        );

        let wish_bar = serenity::CreateActionRow::SelectMenu(wishlist_menu);
        let sel_bar = serenity::CreateActionRow::SelectMenu(select_menu);
        let embed = serenity::CreateEmbed::new()
            .title(state.price_type.display_title())
            .description(description)
            .fields(
                page_items
                    .iter()
                    .map(|x| (&x.title, format!("[{}]({})", x.price, x.url), true)),
            )
            .footer(serenity::CreateEmbedFooter::new("GGDealsHandler bot"))
            .timestamp(serenity::Timestamp::from(
                state.ctx_data.handler.get_last_refresh(),
            ));

        (embed, vec![nav_buttons, sel_bar, wish_bar])
    }

    let (embed, components) = make_page_reply(PageState {
        page: current_page,
        all_prices: &all_prices,
        price_type,
        total_pages,
        author_id,
        selected_wishlist,
        ctx_data: ctx.data(),
    })
    .await;

    let reply = ctx
        .send(
            poise::CreateReply::default()
                .embed(embed)
                .components(components),
        )
        .await?;

    while let Some(press) = reply
        .message()
        .await?
        .await_component_interaction(ctx.serenity_context().shard.clone())
        .author_id(ctx.author().id)
        .timeout(std::time::Duration::from_secs(60))
        .await
    {
        let mut changed_view = false;
        let option = press.data.custom_id.as_str();
        if option == "prev_btn" {
            current_page = current_page.saturating_sub(1)
        } else if option == "next_btn" && current_page < total_pages.saturating_sub(1) {
            current_page += 1;
        } else {
            let selected_id =
                if let serenity::ComponentInteractionDataKind::StringSelect { values } =
                    &press.data.kind
                {
                    values.first().cloned()
                } else {
                    None
                };

            if press.data.custom_id == "navMen" {
                if let Some(target_id) = selected_id
                    && let Some(target_variant) = PriceType::all_variants()
                        .iter()
                        .find(|x| x.custom_id() == target_id)
                {
                    price_type = *target_variant;
                    changed_view = true;
                }
            } else if press.data.custom_id == "wishMen"
                && let Some(target_id) = selected_id
            {
                if target_id == "all_wishlists" {
                    selected_wishlist = None;
                } else if let Some(steam_id) = target_id
                    .strip_prefix("user_")
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    selected_wishlist = Some(steam_id);
                }
                changed_view = true;
            }
        }

        if changed_view {
            all_prices = ctx.data().handler.get_prices_by_discord_id(
                author_id,
                selected_wishlist,
                price_type,
            );

            total_items = all_prices.len();
            total_pages = total_items.div_ceil(ITEMS_PER_PAGE);
            current_page = 0;
        }

        let (embed, components) = make_page_reply(PageState {
            page: current_page,
            all_prices: &all_prices,
            price_type,
            total_pages,
            author_id,
            selected_wishlist,
            ctx_data: ctx.data(),
        })
        .await;

        press
            .create_response(
                &ctx.serenity_context().http,
                serenity::CreateInteractionResponse::UpdateMessage(
                    serenity::CreateInteractionResponseMessage::new()
                        .embed(embed)
                        .components(components),
                ),
            )
            .await?;
    }

    let (embed, _) = make_page_reply(PageState {
        page: current_page,
        all_prices: &all_prices,
        price_type,
        total_pages,
        author_id,
        selected_wishlist,
        ctx_data: ctx.data(),
    })
    .await;
    reply
        .edit(
            ctx,
            poise::CreateReply::default()
                .embed(embed)
                .components(vec![]),
        )
        .await?;

    Ok(())
}

/// Show this help menu
#[poise::command(prefix_command, track_edits, slash_command)]
pub async fn help(
    ctx: Context<'_>,
    #[description = "Specific command to show help about"]
    #[autocomplete = "poise::builtins::autocomplete_command"]
    command: Option<String>,
) -> Result<(), PoError> {
    poise::builtins::help(
        ctx,
        command.as_deref(),
        poise::builtins::HelpConfiguration {
            extra_text_at_bottom: "Type .help [command] for help on a specific command.",
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// Register the bot to send you direct messages
#[poise::command(prefix_command, slash_command)]
pub async fn register(ctx: Context<'_>) -> Result<(), PoError> {
    ctx.author()
        .direct_message(
            &ctx,
            serenity::CreateMessage::default().content("Welcome to dms"),
        )
        .await?;
    Ok(())
}

/// Add a steam user whose wishlist to track
#[poise::command(slash_command, prefix_command)]
async fn addwishlist(
    ctx: Context<'_>,
    #[description = "SteamID64 to track"] steam_id: String,
) -> Result<(), PoError> {
    // SteamID64 values exceed the range of Discord integer options.
    let Ok(steam_id) = steam_id.parse::<u64>() else {
        ctx.reply("Enter your SteamID64 as a decimal number.")
            .await?;
        return Ok(());
    };
    ctx.defer().await?;
    ctx.data()
        .handler
        .add_user(ctx.author().id.get(), steam_id)
        .await?;

    ctx.reply(format!("User {steam_id} tracked")).await?;
    Ok(())
}

async fn autocomplete_tracked_wishlists<'a>(
    ctx: Context<'_>,
    partial: &'a str,
) -> impl Iterator<Item = serenity::AutocompleteChoice> + use<'a> {
    ctx.data()
        .handler
        .get_users_for(ctx.author().id.get())
        .into_iter()
        .filter_map(move |(steam_id, count)| {
            let id = steam_id.to_string();
            id.starts_with(partial).then(|| {
                serenity::AutocompleteChoice::new(format!("SteamID {id} ({count} games)"), id)
            })
        })
        .take(25)
}

/// Remove a steam user from being tracked
#[poise::command(slash_command, prefix_command)]
async fn rmwishlist(
    ctx: Context<'_>,
    #[description = "SteamID64 to untrack"]
    #[autocomplete = "autocomplete_tracked_wishlists"]
    steam_id: String,
) -> Result<(), PoError> {
    let Ok(steam_id) = steam_id.parse::<u64>() else {
        ctx.reply("Enter the SteamID64 as a decimal number.")
            .await?;
        return Ok(());
    };
    ctx.defer().await?;
    let removed = ctx
        .data()
        .handler
        .remove_user(ctx.author().id.get(), steam_id)?;

    let message = if removed {
        format!("User {steam_id} untracked")
    } else {
        format!("You are not tracking SteamID {steam_id}.")
    };
    ctx.reply(message).await?;
    Ok(())
}

/// Show current and historical lows from official stores
#[poise::command(slash_command, prefix_command)]
async fn retail(ctx: Context<'_>) -> Result<(), PoError> {
    paginate_prices(ctx, PriceType::Retail).await
}

/// Show current and historical lows from keyshops
#[poise::command(slash_command, prefix_command)]
async fn keyshop(ctx: Context<'_>) -> Result<(), PoError> {
    paginate_prices(ctx, PriceType::Keyshop).await
}

/// Enter a menu for choosing options with buttons
#[poise::command(slash_command, prefix_command)]
async fn menu(ctx: Context<'_>) -> Result<(), PoError> {
    let retail_price_btn = serenity::CreateButton::new("retail_prices")
        .label("View retail prices")
        .style(serenity::ButtonStyle::Primary);

    let keyshop_price_btn = serenity::CreateButton::new("keyshop_prices")
        .label("View keyshop prices")
        .style(serenity::ButtonStyle::Primary);

    let row = serenity::CreateActionRow::Buttons(vec![retail_price_btn, keyshop_price_btn]);

    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content("Select an option:")
                .components(vec![row]),
        )
        .await?;

    let interaction = reply
        .message()
        .await?
        .await_component_interaction(ctx.serenity_context().shard.clone())
        .author_id(ctx.author().id)
        .timeout(std::time::Duration::from_secs(60))
        .await;

    if let Some(press) = interaction {
        press.defer(&ctx.serenity_context().http).await?;

        reply.delete(ctx).await?;

        let _ = match press.data.custom_id.as_str() {
            "retail_prices" => paginate_prices(ctx, PriceType::Retail).await,
            "keyshop_prices" => paginate_prices(ctx, PriceType::Keyshop).await,
            _ => todo!(),
        };
    } else {
        reply
            .edit(
                ctx,
                poise::CreateReply::default()
                    .content("Select and option:")
                    .components(vec![]),
            )
            .await?;
    }

    Ok(())
}

pub async fn run(handler: Arc<GGDealsHandler>, token: String) -> Result<(), PoError> {
    let intents =
        serenity::GatewayIntents::non_privileged() | serenity::GatewayIntents::MESSAGE_CONTENT;

    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![
                menu(),
                retail(),
                keyshop(),
                addwishlist(),
                rmwishlist(),
                help(),
                register(),
            ],
            prefix_options: poise::PrefixFrameworkOptions {
                prefix: Some(".".into()),
                edit_tracker: Some(Arc::new(poise::EditTracker::for_timespan(
                    std::time::Duration::from_secs(3600),
                ))),
                case_insensitive_commands: true,
                ..Default::default()
            },
            ..Default::default()
        })
        .setup(|ctx, _ready, framework| {
            Box::pin(async move {
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;
                Ok(Data { handler })
            })
        })
        .build();

    let client = serenity::ClientBuilder::new(token, intents)
        .framework(framework)
        .await;
    client?.start().await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wishlist_slash_commands_register_steam_ids_as_text() {
        for command in [addwishlist(), rmwishlist()] {
            let slash_command = command.create_as_slash_command();
            let schema = serde_json::to_value(slash_command);
            let Ok(schema) = schema else {
                panic!("Failed to serialize {}", command.name);
            };
            assert_eq!(schema["options"][0]["name"], "steam_id");
            assert_eq!(
                schema["options"][0]["type"],
                u8::from(serenity::CommandOptionType::String)
            );
            assert_eq!(
                schema["options"][0]["autocomplete"]
                    .as_bool()
                    .unwrap_or(false),
                command.name == "rmwishlist"
            );
        }
    }

    #[test]
    fn price_type_display_title() {
        assert_eq!(PriceType::Retail.display_title(), "Retail prices");
        assert_eq!(PriceType::Keyshop.display_title(), "Keyshop prices");
    }

    #[test]
    fn price_type_custom_id() {
        assert_eq!(PriceType::Retail.custom_id(), "view_retail");
        assert_eq!(PriceType::Keyshop.custom_id(), "view_keyshop");
    }

    #[test]
    fn price_type_all_variants_contains_both() {
        let variants = PriceType::all_variants();
        assert_eq!(variants.len(), 2);
        assert!(variants.contains(&PriceType::Retail));
        assert!(variants.contains(&PriceType::Keyshop));
    }

    #[test]
    fn price_type_custom_id_matches_itself_via_find() {
        for variant in PriceType::all_variants() {
            let found = PriceType::all_variants()
                .iter()
                .find(|x| x.custom_id() == variant.custom_id());
            assert_eq!(found, Some(variant));
        }
    }
}
