use serenity::async_trait;
use serenity::model::channel::Message;
use serenity::model::gateway::Ready;
use serenity::prelude::*;
use std::env;
use std::sync::{Arc, Mutex};

use crate::ggdeals::GGDealsHandler;

struct Handler;

#[async_trait]
impl EventHandler for Handler {
    async fn message(&self, ctx: Context, msg: Message) {
        println!("{}:{}:{}", msg.content, msg.author.name, msg.channel_id);
        if msg.content == "moro"
            && let Err(why) = msg.channel_id.say(&ctx.http, "Loltsi").await
        {
            println!("Error sending message: {why:?}");
        }
    }

    async fn ready(&self, _: Context, ready: Ready) {
        println!("{} is connected!", ready.user.name);
    }
}

pub async fn run(handler: Arc<Mutex<GGDealsHandler>>) -> std::result::Result<(), ()> {
    let token = env::var("DISCORD_TOKEN").expect("DISCORD_TOKEN not set");

    let intents = GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;

    let mut client = Client::builder(&token, intents)
        .event_handler(Handler)
        .await
        .expect("Err creating client");

    if let Err(why) = client.start().await {
        println!("Client errror: {why:?}");
    }
    println!("moro");

    Ok(())
}
