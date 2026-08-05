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
    pub async fn new(steam_id: u64) -> Result<Self, reqwest::Error> {
        let response = Self::make_request(steam_id).await?;
        let appids = response.response.items.iter().map(|n| n.appid).collect();
        Ok(Self { response, appids })
    }

    async fn make_request(
        steam_id: u64,
    ) -> std::result::Result<SteamWishListResponse, reqwest::Error> {
        reqwest::get(std::format!(
            "https://api.steampowered.com/IWishlistService/GetWishlist/v1/?steamid={}",
            steam_id
        ))
        .await?
        .json::<SteamWishListResponse>()
        .await
    }

    pub fn get_appids(&self) -> Vec<u32> {
        self.appids.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_appids_returns_collected_appids() {
        let response = SteamWishListResponse {
            response: WishlistData {
                items: vec![
                    WishlistItem {
                        appid: 1,
                        priority: 0,
                        date_added: 100,
                    },
                    WishlistItem {
                        appid: 2,
                        priority: 1,
                        date_added: 200,
                    },
                ],
            },
        };

        let requests = SteamRequests {
            response,
            appids: vec![1, 2],
        };

        assert_eq!(requests.get_appids(), vec![1, 2]);
    }
}
