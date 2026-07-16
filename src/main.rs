use std::io::{self, Write};

use std::sync::{Arc, Mutex};

mod discord;
mod ggdeals;
mod steam;

#[tokio::main]
async fn main() -> reqwest::Result<()> {
    let steam = steam::SteamRequests::new().await?;
    let lol = steam.get_appids();
    println!("result {:?}", lol);

    let handler = Arc::new(Mutex::new(ggdeals::GGDealsHandler::new(
        lol,
        "fi".to_string(),
    )));
    let _ = tokio::spawn(discord::run(handler.clone()));
    loop {
        print!("> ");
        io::stdout().flush().unwrap();

        let mut input = String::new();

        io::stdin()
            .read_line(&mut input)
            .expect("Failed to read line");

        let trimmed = input.trim().to_lowercase();

        if trimmed == "quit" {
            println!("bye");
            break;
        } else if trimmed == "print" {
            println!("{:?}", handler.lock().unwrap().get_current_prices());
        } else if trimmed == "retail" {
            println!("{:#?}", handler.lock().unwrap().get_retail_prices());
        }
    }
    Ok(())
}
