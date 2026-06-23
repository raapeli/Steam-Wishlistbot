use reqwest;
use serde::Deserialize;

#[derive(Deserialize, Debug)]
struct WishlistItem {
    appid: u32,
    priority: u32,
    date_added: u64,
}

#[derive(Deserialize, Debug)]
struct WishlistData {
    items: Vec<WishlistItem>,
}

#[derive(Deserialize, Debug)]
struct SteamWishListResponse {
    response: WishlistData,
}

#[tokio::main]
async fn getr() -> std::result::Result<SteamWishListResponse, reqwest::Error> {
    return reqwest::get(
        "https://api.steampowered.com/IWishlistService/GetWishlist/v1/?steamid=76561198800149689",
    )
    .await?
    .json::<SteamWishListResponse>()
    .await;
}

fn main() -> Result<(), reqwest::Error> {
    let result = getr();
    println!("result {:?}", result?.response.items[0]);
    Ok(())
}
