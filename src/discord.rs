use poise::serenity_prelude as serenity;
use std::sync::Arc;
use std::{env, vec};
use tokio::sync::Mutex;

use crate::ggdeals::GGDealsHandler;

struct Data {
    handler: Arc<Mutex<GGDealsHandler>>,
}
type PoError = Box<dyn std::error::Error + Send + Sync>;
type Context<'a> = poise::Context<'a, Data, PoError>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PriceType {
    Retail,
    Keyshop,
}

impl PriceType {
    fn display_title(&self) -> &'static str {
        match self {
            PriceType::Retail => "Retail prices",
            PriceType::Keyshop => "Keyshop prices",
        }
    }

    fn all_variants() -> &'static [Self] {
        &[Self::Retail, Self::Keyshop]
    }

    fn custom_id(&self) -> String {
        match self {
            Self::Retail => "view_retail".to_string(),
            Self::Keyshop => "view_keyshop".to_string(),
        }
    }
}

async fn paginate_prices(ctx: Context<'_>, initial_price_type: PriceType) -> Result<(), PoError> {
    let mut price_type = initial_price_type;
    let author_id = ctx.author().id.get();
    let mut selected_wishlist: Option<u64> = None;

    let mut all_prices: Vec<(String, (String, String))> = {
        let h = ctx.data().handler.lock().await;
        match price_type {
            PriceType::Retail => h
                .get_retail_prices(author_id, selected_wishlist)
                .into_iter()
                .collect(),
            PriceType::Keyshop => h
                .get_keyshop_prices(author_id, selected_wishlist)
                .into_iter()
                .collect(),
        }
    };
    let mut total_items = all_prices.len();
    let items_per_page = 21;
    let mut total_pages = total_items.div_ceil(items_per_page);
    let mut current_page = 0;

    //TODO: Look into this
    #[allow(clippy::too_many_arguments)]
    async fn make_page_reply(
        page: usize,
        all_prices: &[(String, (String, String))],
        price_type: PriceType,
        items_per_page: usize,
        total_pages: usize,
        author_id: u64,
        selected_wishlist: Option<u64>,
        ctx_data: &Data,
    ) -> (serenity::CreateEmbed, Vec<serenity::CreateActionRow>) {
        let total_items = all_prices.len();
        let start = page * items_per_page;
        let end = std::cmp::min(start + items_per_page, total_items);
        let page_items = &all_prices[start..end];

        let prev_btn = serenity::CreateButton::new("prev_btn")
            .label("prev")
            .style(serenity::ButtonStyle::Secondary)
            .disabled(page == 0);

        let next_btn = serenity::CreateButton::new("next_btn")
            .label("next")
            .style(serenity::ButtonStyle::Secondary)
            .disabled(page >= total_pages.saturating_sub(1));

        let nav_buttons = serenity::CreateActionRow::Buttons(vec![prev_btn, next_btn]);

        let options: Vec<serenity::CreateSelectMenuOption> = PriceType::all_variants()
            .iter()
            .map(|variant| {
                serenity::CreateSelectMenuOption::new(variant.display_title(), variant.custom_id())
                    .description(format!("View prices from {}", variant.display_title()))
                    .default_selection(*variant == price_type)
            })
            .collect();

        let select_menu = serenity::CreateSelectMenu::new(
            "navMen",
            serenity::CreateSelectMenuKind::String { options },
        );

        let mut wishlist_options = vec![
            serenity::CreateSelectMenuOption::new("All my wishlists", "all_wishlists")
                .description("Combine every registered steamid")
                .default_selection(selected_wishlist.is_none()),
        ];

        let user_wishlists = ctx_data.handler.lock().await.get_users_for(author_id);
        for (steamid, count) in user_wishlists {
            wishlist_options.push(
                serenity::CreateSelectMenuOption::new(
                    format!("SteamID {steamid} ({count} game(s))"),
                    format!("user_{steamid}"),
                )
                .default_selection(selected_wishlist == Some(steamid)),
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
            .title(price_type.display_title())
            .description(format!("cur page {}", page))
            .fields(
                page_items
                    .iter()
                    .map(|(title, (price, url))| (title, format!("[{price}]({url})"), true)),
            )
            .footer(serenity::CreateEmbedFooter::new("GGDealsHandler bot"))
            .timestamp(serenity::Timestamp::from(
                ctx_data.handler.lock().await.get_last_refresh(),
            ));

        (embed, vec![nav_buttons, sel_bar, wish_bar])
    }

    let (embed, components) = make_page_reply(
        current_page,
        &all_prices,
        price_type,
        items_per_page,
        total_pages,
        author_id,
        None,
        ctx.data(),
    )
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
        } else if option == "next_btn" && current_page < total_pages - 1 {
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
            let h = ctx.data().handler.lock().await;
            all_prices = match price_type {
                PriceType::Retail => h
                    .get_retail_prices(author_id, selected_wishlist)
                    .into_iter()
                    .collect(),
                PriceType::Keyshop => h
                    .get_keyshop_prices(author_id, selected_wishlist)
                    .into_iter()
                    .collect(),
            };
            drop(h);

            total_items = all_prices.len();
            total_pages = total_items.div_ceil(items_per_page);
            current_page = 0;
        }

        let (embed, components) = make_page_reply(
            current_page,
            &all_prices,
            price_type,
            items_per_page,
            total_pages,
            author_id,
            selected_wishlist,
            ctx.data(),
        )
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

    let (embed, _) = make_page_reply(
        current_page,
        &all_prices,
        price_type,
        items_per_page,
        total_pages,
        author_id,
        selected_wishlist,
        ctx.data(),
    )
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
    #[description = "SteamID64 to track"] steam_id: u64,
) -> Result<(), PoError> {
    ctx.defer().await?;
    ctx.data()
        .handler
        .lock()
        .await
        .add_user(ctx.author().id.get(), steam_id)
        .await?;

    ctx.reply(format!("User {steam_id} tracked")).await?;
    Ok(())
}

/// Remove a steam user from being tracked
#[poise::command(slash_command, prefix_command)]
async fn rmwishlist(
    ctx: Context<'_>,
    #[description = "SteamID64 to untrack"] steam_id: u64,
) -> Result<(), PoError> {
    ctx.defer().await?;
    ctx.data()
        .handler
        .lock()
        .await
        .remove_user(ctx.author().id.get(), steam_id);

    ctx.reply(format!("User {steam_id} untracked")).await?;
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

pub async fn run(handler: Arc<Mutex<GGDealsHandler>>) -> std::result::Result<(), PoError> {
    //TODO: Move env parsing to main
    let token = env::var("DISCORD_TOKEN").expect("DISCORD_TOKEN not set");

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
