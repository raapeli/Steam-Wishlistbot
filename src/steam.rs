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

pub struct SteamRequests {
    response: SteamWishListResponse,
    appids: Vec<u32>,
}

impl SteamRequests {
    pub async fn new() -> Result<Self, reqwest::Error> {
        let response = Self::make_request().await?;
        let appids = response.response.items.iter().map(|n| n.appid).collect();
        Ok(Self { response, appids })
    }

    async fn make_request() -> std::result::Result<SteamWishListResponse, reqwest::Error> {
        return reqwest::get(
            "https://api.steampowered.com/IWishlistService/GetWishlist/v1/?steamid=76561198800149689",
        )
        .await?
        .json::<SteamWishListResponse>()
        .await;
    }

    pub fn get_appids(&self) -> Vec<u32> {
        self.appids.clone()
    }
}
