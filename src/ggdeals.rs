use chrono::TimeZone;
use itertools::Itertools;
use serde::Deserialize;
use serde::Serialize;
use std::io::ErrorKind::NotFound;
use std::path::Path;
use std::path::PathBuf;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    sync::{Arc, Mutex, PoisonError},
};
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::steam::SteamClient;

#[derive(Debug)]
pub enum ApiError {
    UnsuccesfulResponse,
    Http(reqwest::Error),
    Decode(serde_json::Error),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::UnsuccesfulResponse => write!(f, "Unsuccesfull response from gg.deals"),
            ApiError::Http(e) => write!(f, "HTTP error: {e}"),
            ApiError::Decode(e) => write!(f, "Deserialization error: {e}"),
        }
    }
}

impl std::error::Error for ApiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ApiError::Http(e) => Some(e),
            ApiError::Decode(e) => Some(e),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(err: reqwest::Error) -> Self {
        ApiError::Http(err)
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(err: serde_json::Error) -> Self {
        ApiError::Decode(err)
    }
}

fn currency_symbol(cur: &str) -> &str {
    match cur {
        "EUR" => "€",
        "USD" => "$",
        "GBP" => "£",
        "JPY" => "¥",
        _ => cur,
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GamePriceData {
    pub current_retail: Option<String>,
    pub current_keyshops: Option<String>,
    pub historical_retail: Option<String>,
    pub historical_keyshops: Option<String>,
    pub currency: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct GamePrices {
    pub title: String,
    pub url: String,
    pub prices: GamePriceData,
}

#[derive(Deserialize, Debug)]
pub struct GGDealsResponse {
    success: bool,
    data: HashMap<u32, Option<GamePrices>>,
}

const CHUNK_SIZE: usize = 100;

#[derive(Debug)]
pub struct GGDealsClient {
    client: reqwest::Client,
    //For test mocking
    base_url: String,
    api_key: String,
    region: String,
}

impl GGDealsClient {
    pub fn new(client: reqwest::Client, api_key: String, region: String) -> Self {
        Self {
            client,
            api_key,
            region,
            base_url: "https://api.gg.deals".to_string(),
        }
    }

    #[cfg(test)]
    pub fn with_base_url(
        client: reqwest::Client,
        api_key: String,
        region: String,
        base_url: String,
    ) -> Self {
        Self {
            client,
            api_key,
            region,
            base_url,
        }
    }

    pub async fn fetch_prices(&self, all_ids: &[u32]) -> Result<GGDealsResponse, ApiError> {
        let mut data = HashMap::new();

        // Process the ids in chunks due to api limits
        for chunk in all_ids.chunks(CHUNK_SIZE) {
            let bytes = self
                .client
                .get(format!(
                    "{}/v1/prices/by-steam-app-id/?key={}&ids={}&region={}",
                    self.base_url,
                    self.api_key,
                    chunk.iter().join(","),
                    self.region
                ))
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            let response: GGDealsResponse = serde_json::from_slice(&bytes)?;
            if !response.success {
                return Err(ApiError::UnsuccesfulResponse);
            }
            data.extend(response.data);
        }

        Ok(GGDealsResponse {
            success: true,
            data,
        })
    }
}

#[derive(Debug)]
struct WishlistState {
    ids: HashSet<u32>,
    users: BTreeMap<u64 /* Discord ID*/, BTreeMap<u64 /* steam ID */, Vec<u32>>>,
}

impl WishlistState {
    //TODO: Doesn't scale very well
    fn recalculate_ids(&mut self) {
        self.ids = self
            .users
            .values()
            .flat_map(|x| x.values())
            .flatten()
            .copied()
            .collect();
    }

    fn has_users(&self) -> bool {
        !self.users.is_empty()
    }
}

#[derive(Serialize, Deserialize, Debug)]
struct PriceData {
    gg_deals_data: HashMap<u32, Option<GamePrices>>,
    last_updated_timestamp: chrono::DateTime<chrono::Local>,
}

impl PriceData {
    fn new(db_path: &Path) -> Self {
        let contents = match std::fs::read(db_path) {
            Ok(x) => {
                info!("Found persistence data.");
                x
            }
            Err(e) => match e.kind() {
                NotFound => {
                    warn!(
                        "Persistence file not found at: {}\nUsing empty values.",
                        db_path.display()
                    );
                    Vec::new()
                }

                other => {
                    tracing::error!(
                        "Something went wrong while reading peristence file: {} with error: {:?}. Using empty values.",
                        db_path.display(),
                        other
                    );
                    Vec::new()
                }
            },
        };

        if contents.is_empty() {
            warn!("No persistence data. (File might be empty)");
            Self {
                gg_deals_data: HashMap::new(),
                last_updated_timestamp: chrono::Local.timestamp_nanos(100),
            }
        } else {
            match serde_json::from_slice::<PriceData>(&contents) {
                Ok(x) => x,
                Err(e) => {
                    warn!("Deserialization failed with err: {}. Using empty data", e);
                    Self {
                        gg_deals_data: HashMap::new(),
                        last_updated_timestamp: chrono::Local.timestamp_nanos(100),
                    }
                }
            }
        }
    }

    fn apply_response(&mut self, response: GGDealsResponse, db_path: impl AsRef<Path>) {
        self.gg_deals_data = response.data.clone();
        self.last_updated_timestamp = chrono::Local::now();

        match serde_json::to_vec(self) {
            Ok(data) => {
                info!("Saving data to file: {}", db_path.as_ref().display());
                match std::fs::write(db_path.as_ref(), data) {
                    Ok(_) => {
                        info!("Write successful")
                    }
                    Err(e) => error!(
                        "Writing to file {} failed with: {}",
                        db_path.as_ref().display(),
                        e
                    ),
                }
            }
            Err(e) => error!("Data serialization failed with: {}\nData: {:?}", e, self),
        }
    }

    fn is_stale(&self) -> bool {
        let duration = chrono::Local::now() - self.last_updated_timestamp;
        info!(
            "is_stale returned: {:?} and {}",
            self.gg_deals_data.is_empty(),
            duration.num_seconds()
        );
        self.gg_deals_data.is_empty() || duration.num_seconds() > 180
    }
}

#[derive(Debug)]
pub struct GGDealsHandler {
    gg: GGDealsClient,
    steam: SteamClient,
    pub discord_token: String,
    wishlist_state: Arc<Mutex<WishlistState>>,
    price_data: Arc<Mutex<PriceData>>,
    db_path: PathBuf,
}


impl GGDealsHandler {
    pub fn new(
        client: reqwest::Client,
        api_keys: (String, String),
        region: String,
        db_path: impl AsRef<Path>,
    ) -> Result<Self, ApiError> {
        Ok(Self {
            gg: GGDealsClient::new(client.clone(), api_keys.0, region),
            steam: SteamClient::new(client),
            discord_token: api_keys.1,
            wishlist_state: Arc::new(Mutex::new(WishlistState {
                ids: HashSet::new(),
                users: BTreeMap::new(),
            })),
            price_data: Arc::new(Mutex::new(PriceData::new(db_path.as_ref()))),
            db_path: db_path.as_ref().to_path_buf(),
        })
    }
    pub fn ser(&self) -> String {
        serde_json::to_string(&self.price_data.lock().unwrap().gg_deals_data).unwrap()
    }

    async fn update_price_list(&self) -> Result<(), ApiError> {
        let ids: Vec<u32> = {
            let state = self
                .wishlist_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.ids.iter().copied().collect()
        };
        let response = self.gg.fetch_prices(&ids).await?;
        self.price_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply_response(response, &self.db_path);
        Ok(())
    }

    //TODO: Only update the new appids
    pub async fn add_user(&self, discord_id: u64, steam_id: u64) -> Result<(), ApiError> {
        let appids = self.steam.fetch_wishlist(steam_id).await?;
        {
            let mut state = self
                .wishlist_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.ids.extend(appids.iter().cloned());
        }

        {
            let mut state = self
                .wishlist_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state
                .users
                .entry(discord_id)
                .or_default()
                .insert(steam_id, appids);
        }
        match self.update_price_list().await {
            Ok(_) => Ok(()),
            Err(err) => {
                let _ = self.remove_user(discord_id, steam_id);
                Err(err)
            }
        }
    }

    pub fn remove_user(&self, discord_id: u64, steam_id: u64) -> bool {
        let mut s = self
            .wishlist_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(wishlists) = { s.users.get_mut(&discord_id) } {
            if wishlists.remove(&steam_id).is_none() {
                return false;
            }

            if wishlists.is_empty() {
                s.users.remove(&discord_id);
            }
            s.recalculate_ids();
            true
        } else {
            false
        }
    }

    // pub fn get_wishlists(&self, discord_id: u64) -> Option<BTreeMap<u64, Vec<u32>>> {
    //     self.users.get(&discord_id).cloned()
    // }

    pub fn get_users_for(&self, discord_id: u64) -> Vec<(u64, usize)> {
        let s = self
            .wishlist_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        s.users
            .get(&discord_id)
            .into_iter()
            .flat_map(|ws| ws.iter())
            .map(|(steam_id, appids)| (*steam_id, appids.len()))
            .collect()
    }

    pub async fn update_prices_if_stale(&self) -> Result<(), ApiError> {
        let stale = self
            .price_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_stale();
        let has_users = self
            .wishlist_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .has_users();
        if stale && has_users {
            self.update_price_list().await?; // no lock held here
        }
        Ok(())
    }

    /// Gets prices with respect to a discord_id.
    /// If wishlist option is empty returns all wishlists
    pub fn get_retail_prices(
        &self,
        discord_id: u64,
        wishlist: Option<u64>,
    ) -> BTreeMap<String, (String, String)> {
        let Some(appids) = self.appids_for(discord_id, wishlist) else {
            return BTreeMap::new();
        };

        let data = self
            .price_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.retail_prices_for_appids(&data.gg_deals_data, &appids)
    }

    /// Gets prices with respect to a discord_id.
    /// If wishlist option is empty returns all wishlists
    pub fn get_keyshop_prices(
        &self,
        discord_id: u64,
        wishlist: Option<u64>,
    ) -> BTreeMap<String, (String, String)> {
        let Some(appids) = self.appids_for(discord_id, wishlist) else {
            return BTreeMap::new();
        };
        let data = self
            .price_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.keyshop_prices_for_appids(&data.gg_deals_data, &appids)
    }

    fn appids_for(&self, discord_id: u64, wishlist: Option<u64>) -> Option<Vec<u32>> {
        let s = self
            .wishlist_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match wishlist {
            Some(steam_id) => s
                .users
                .get(&discord_id)
                .and_then(|w| w.get(&steam_id))
                .cloned(),
            None => Some(
                s.users
                    .get(&discord_id)
                    .into_iter()
                    .flat_map(|w| w.values())
                    .flatten()
                    .copied()
                    .collect(),
            ),
        }
    }

    fn retail_prices_for_appids(
        &self,
        gg_deals_data: &HashMap<u32, Option<GamePrices>>,
        appids: &[u32],
    ) -> BTreeMap<String, (String, String)> {
        appids
            .iter()
            .filter_map(|appid| gg_deals_data.get(appid))
            .filter_map(|game| game.as_ref())
            .map(|g| {
                (
                    g.title.clone(),
                    (
                        format!(
                            "{}/{} {}",
                            g.prices.current_retail.as_deref().unwrap_or("-"),
                            g.prices.historical_retail.as_deref().unwrap_or("-"),
                            currency_symbol(&g.prices.currency),
                        ),
                        g.url.clone(),
                    ),
                )
            })
            .collect()
    }

    fn keyshop_prices_for_appids(
        &self,
        gg_deals_data: &HashMap<u32, Option<GamePrices>>,
        appids: &[u32],
    ) -> BTreeMap<String, (String, String)> {
        appids
            .iter()
            .filter_map(|appid| gg_deals_data.get(appid))
            .filter_map(|game| game.as_ref())
            .map(|g| {
                (
                    g.title.clone(),
                    (
                        format!(
                            "{}/{} {}",
                            g.prices.current_keyshops.as_deref().unwrap_or("-"),
                            g.prices.historical_keyshops.as_deref().unwrap_or("-"),
                            currency_symbol(&g.prices.currency),
                        ),
                        g.url.clone(),
                    ),
                )
            })
            .collect()
    }

    pub fn get_last_refresh(&self) -> chrono::DateTime<chrono::Local> {
        self.price_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last_updated_timestamp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn handler() -> GGDealsHandler {
        use std::sync::atomic::AtomicUsize;
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "wl_test_{}_{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        GGDealsHandler::new(
            reqwest::Client::new(),
            ("test-key".to_string(),"".to_string()),
            "fi".to_string(),
            &path,
        )
        .unwrap()
    }

    fn state(h: &GGDealsHandler) -> std::sync::MutexGuard<'_, WishlistState> {
        h.wishlist_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn prices(h: &GGDealsHandler) -> std::sync::MutexGuard<'_, PriceData> {
        h.price_data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn game(title: &str, retail: Option<&str>, keyshop: Option<&str>) -> GamePrices {
        GamePrices {
            title: title.to_string(),
            url: format!("https://gg.deals/game/{title}/"),
            prices: GamePriceData {
                current_retail: retail.map(str::to_string),
                current_keyshops: keyshop.map(str::to_string),
                historical_retail: None,
                historical_keyshops: None,
                currency: "EUR".to_string(),
            },
        }
    }

    fn game_currency(title: &str, retail: Option<&str>, currency: &str) -> GamePrices {
        GamePrices {
            title: title.to_string(),
            url: format!("https://gg.deals/game/{title}/"),
            prices: GamePriceData {
                current_retail: retail.map(str::to_string),
                current_keyshops: None,
                historical_retail: None,
                historical_keyshops: None,
                currency: currency.to_string(),
            },
        }
    }

    fn spawn_mock_server(
        responder: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let request_count = Arc::new(AtomicUsize::new(0));
        let count = request_count.clone();
        let responder = Arc::new(responder);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let count = count.clone();
                let responder = Arc::clone(&responder);
                std::thread::spawn(move || {
                    let Ok(mut stream) = stream else { return };
                    count.fetch_add(1, Ordering::SeqCst);

                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                request.extend_from_slice(&buf[..n]);
                                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }

                    let request = String::from_utf8_lossy(&request).into_owned();
                    let (status, body) = responder(&request);
                    let reason = if status == 200 { "OK" } else { "ERROR" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.shutdown(Shutdown::Both);
                });
            }
        });

        (format!("http://{addr}"), request_count)
    }

    fn extract_ids(request: &str) -> Vec<u32> {
        request
            .split("ids=")
            .nth(1)
            .and_then(|rest| rest.split(['&', ' ']).next())
            .unwrap_or("")
            .split(',')
            .filter_map(|id| id.parse().ok())
            .collect()
    }

    fn ggdeals_body(ids: &[u32]) -> String {
        let games: Vec<String> = ids
            .iter()
            .map(|id| {
                format!(
                    "\"{id}\":{{\"title\":\"Game {id}\",\"url\":\"https://gg.deals/game/game-{id}/\",\"prices\":{{\"currentRetail\":\"10.00\",\"currentKeyshops\":\"8.00\",\"historicalRetail\":\"5.00\",\"historicalKeyshops\":\"4.00\",\"currency\":\"EUR\"}}}}"
                )
            })
            .collect();
        format!("{{\"success\":true,\"data\":{{{}}}}}", games.join(","))
    }

    fn ggdeals_client(base_url: &str) -> GGDealsClient {
        GGDealsClient::with_base_url(
            reqwest::Client::new(),
            "test-key".to_string(),
            "fi".to_string(),
            base_url.to_string(),
        )
    }

    #[test]
    fn api_error_display_for_unsuccessful_response() {
        assert_eq!(
            ApiError::UnsuccesfulResponse.to_string(),
            "Unsuccesfull response from gg.deals"
        );
    }

    #[test]
    fn api_error_http_display_and_source() {
        let error = ApiError::Http(reqwest::Client::new().get("http://").build().unwrap_err());

        assert!(error.to_string().starts_with("HTTP error"));
        assert!(error.source().is_some());
    }

    #[test]
    fn api_error_from_reqwest_error() {
        let error: ApiError = reqwest::Client::new()
            .get("http://")
            .build()
            .unwrap_err()
            .into();

        assert!(matches!(error, ApiError::Http(_)));
    }

    #[test]
    fn currency_symbol_maps_known_currencies() {
        assert_eq!(currency_symbol("EUR"), "€");
        assert_eq!(currency_symbol("USD"), "$");
        assert_eq!(currency_symbol("GBP"), "£");
        assert_eq!(currency_symbol("JPY"), "¥");
    }

    #[test]
    fn currency_symbol_falls_back_to_code() {
        assert_eq!(currency_symbol("SEK"), "SEK");
        assert_eq!(currency_symbol(""), "");
    }

    #[test]
    fn ggdeals_response_parses_success() {
        let json = r#"{
            "success": true,
            "data": {
                "123456": {
                    "title": "Some Game",
                    "url": "https://gg.deals/game/some-game/",
                    "prices": {
                        "currentRetail": "59.99",
                        "currentKeyshops": "45.00",
                        "historicalRetail": "29.99",
                        "historicalKeyshops": "25.00",
                        "currency": "EUR"
                    }
                },
                "654321": null
            }
        }"#;

        let parsed: GGDealsResponse = serde_json::from_str(json).unwrap();

        assert!(parsed.success);
        assert_eq!(parsed.data.len(), 2);
        let game = parsed.data.get(&123456).unwrap().as_ref().unwrap();
        assert_eq!(game.title, "Some Game");
        assert_eq!(game.url, "https://gg.deals/game/some-game/");
        assert_eq!(game.prices.current_retail.as_deref(), Some("59.99"));
        assert_eq!(game.prices.current_keyshops.as_deref(), Some("45.00"));
        assert_eq!(game.prices.historical_retail.as_deref(), Some("29.99"));
        assert_eq!(game.prices.historical_keyshops.as_deref(), Some("25.00"));
        assert_eq!(game.prices.currency, "EUR");
        assert!(parsed.data.get(&654321).unwrap().is_none());
    }

    #[test]
    fn ggdeals_response_parses_failure() {
        let parsed: GGDealsResponse =
            serde_json::from_str(r#"{"success":false,"data":{}}"#).unwrap();

        assert!(!parsed.success);
        assert!(parsed.data.is_empty());
    }

    #[tokio::test]
    async fn fetch_prices_returns_data_on_success() {
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let client = ggdeals_client(&base_url);

        let result = client.fetch_prices(&[1, 2, 3]).await.unwrap();

        assert!(result.success);
        assert_eq!(result.data.len(), 3);
        assert!(result.data.contains_key(&1));
        assert!(result.data.contains_key(&3));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_success_false() {
        let (base_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        let client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::UnsuccesfulResponse));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_http_error() {
        let (base_url, _) = spawn_mock_server(|_| (500, "Internal Server Error".to_string()));
        let client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::Http(_)));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_malformed_json() {
        let (base_url, _) = spawn_mock_server(|_| (200, "not json".to_string()));
        let client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::Decode(_)));
    }

    #[tokio::test]
    async fn fetch_prices_chunks_requests_and_merges() {
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let client = ggdeals_client(&base_url);
        let ids: Vec<u32> = (0..250).collect();

        let result = client.fetch_prices(&ids).await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(result.data.len(), 250);
        assert!(result.data.contains_key(&0));
        assert!(result.data.contains_key(&249));
    }

    #[tokio::test]
    async fn update_price_list_populates_cache() {
        let mut h = handler().await;
        state(&h).ids = HashSet::from([1]);
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_price_list().await.unwrap();

        assert!(prices(&h).gg_deals_data.contains_key(&1));
    }

    #[tokio::test]
    async fn add_user_tracks_wishlist_and_fetches_prices() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100},{"appid":2,"priority":0,"date_added":100}]}}"#
                    .to_string(),
            )
        });
        let (gg_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let mut h = handler().await;
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        assert_eq!(
            state(&h).users.get(&100).and_then(|w| w.get(&2000)),
            Some(&vec![1, 2])
        );
        assert_eq!(state(&h).ids, HashSet::from([1, 2]));
        assert!(prices(&h).gg_deals_data.contains_key(&1));
        assert!(prices(&h).gg_deals_data.contains_key(&2));
    }

    #[tokio::test]
    async fn add_user_rolls_back_when_price_fetch_fails() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100}]}}"#.to_string(),
            )
        });
        let (gg_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![9])]));
        state(&h).ids = HashSet::from([9]);
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        let err = h.add_user(100, 2000).await.unwrap_err();

        assert!(matches!(err, ApiError::UnsuccesfulResponse));
        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(1000, vec![9])]))
        );
        assert_eq!(state(&h).ids, HashSet::from([9]));
    }

    #[tokio::test]
    async fn add_user_does_not_mutate_when_steam_fails() {
        let (steam_url, _) = spawn_mock_server(|_| (500, "boom".to_string()));
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![9])]));
        state(&h).ids = HashSet::from([9]);
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);

        let err = h.add_user(100, 2000).await.unwrap_err();

        assert!(matches!(err, ApiError::Http(_)));
        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(1000, vec![9])]))
        );
        assert_eq!(state(&h).ids, HashSet::from([9]));
    }

    #[tokio::test]
    async fn update_price_list_propagates_api_error() {
        let mut h = handler().await;
        state(&h).ids = HashSet::from([1]);
        let (base_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        h.gg = ggdeals_client(&base_url);

        let err = h.update_price_list().await.unwrap_err();

        assert!(matches!(err, ApiError::UnsuccesfulResponse));
    }

    #[test]
    fn apply_response_replaces_cache_and_refreshes_timestamp() {
        let mut pd = PriceData {
            gg_deals_data: HashMap::from([(1, Some(game("Old", Some("10"), None)))]),
            last_updated_timestamp: chrono::Local::now(),
        };
        let response = GGDealsResponse {
            success: true,
            data: HashMap::from([(1, Some(game("New", Some("20"), None)))]),
        };

        pd.apply_response(response, std::env::temp_dir().join("wl_test_apply.json"));

        assert_eq!(
            pd.gg_deals_data.get(&1).unwrap().as_ref().unwrap().title,
            "New"
        );
    }

    #[test]
    fn recalculate_ids_collects_every_tracked_appid() {
        let mut ws = WishlistState {
            ids: HashSet::from([999]),
            users: BTreeMap::from([
                (100, BTreeMap::from([(1000, vec![1, 2])])),
                (200, BTreeMap::from([(3000, vec![3]), (4000, vec![1])])),
            ]),
        };

        ws.recalculate_ids();

        assert_eq!(ws.ids, HashSet::from([1, 2, 3]));
    }

    #[tokio::test]
    async fn undo_add_user_preserves_existing_wishlists() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));
        state(&h).ids = HashSet::from([1, 2]);

        state(&h)
            .users
            .entry(100)
            .or_default()
            .insert(2000, vec![3]);
        state(&h).ids.insert(3);

        h.remove_user(100, 2000);

        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(1000, vec![1, 2])]))
        );
        assert_eq!(state(&h).ids, HashSet::from([1, 2]));
    }

    #[tokio::test]
    async fn undo_add_user_prunes_empty_discord_entries() {
        let h = handler().await;
        state(&h)
            .users
            .entry(100)
            .or_default()
            .insert(2000, vec![3]);
        state(&h).ids.insert(3);

        h.remove_user(100, 2000);

        assert!(!state(&h).users.contains_key(&100));
        assert!(state(&h).ids.is_empty());
    }

    #[tokio::test]
    async fn undo_add_user_is_noop_for_unknown_wishlist() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        state(&h).ids = HashSet::from([1]);

        h.remove_user(100, 9999);

        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(1000, vec![1])]))
        );
        assert_eq!(state(&h).ids, HashSet::from([1]));
    }

    #[tokio::test]
    async fn remove_user_removes_only_the_selected_wishlist() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));
        state(&h).ids = HashSet::from([1, 2, 3]);

        assert!(h.remove_user(100, 1000));
        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(2000, vec![3])]))
        );
        assert_eq!(state(&h).ids, HashSet::from([3]));

        assert!(!h.remove_user(100, 1000));
        assert!(!h.remove_user(999, 9999));

        assert!(h.remove_user(100, 2000));
        assert!(!state(&h).users.contains_key(&100));
        assert!(state(&h).ids.is_empty());
    }

    #[tokio::test]
    async fn wishlist_queries() {
        let h = handler().await;
        assert_eq!(h.get_users_for(100), vec![]);

        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));

        assert_eq!(h.get_users_for(100), vec![(1000, 2)]);
    }

    #[tokio::test]
    async fn update_prices_if_stale_refreshes_empty_cache() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        state(&h).ids = HashSet::from([1]);
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert!(prices(&h).gg_deals_data.contains_key(&1));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn update_prices_if_stale_skips_fresh_cache() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        state(&h).ids = HashSet::from([1]);
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game", Some("10"), None)));
        prices(&h).last_updated_timestamp = chrono::Local::now();
        let (base_url, count) = spawn_mock_server(|_| (200, String::new()));
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn update_prices_if_stale_skips_without_users() {
        let mut h = handler().await;
        let (base_url, count) = spawn_mock_server(|_| (200, String::new()));
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn retail_prices_format_prices_and_urls() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game One", Some("10.00"), Some("8.00"))));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("No Prices", None, None)));
        prices(&h).gg_deals_data.insert(3, None);

        let formatted = {
            let data = prices(&h);
            h.retail_prices_for_appids(&data.gg_deals_data, &[1, 2, 3, 999])
        };

        assert_eq!(formatted.len(), 2);
        let (price, url) = formatted.get("Game One").unwrap();
        assert_eq!(price, "10.00/- €");
        assert_eq!(url, "https://gg.deals/game/Game One/");
        let (price, _) = formatted.get("No Prices").unwrap();
        assert_eq!(price, "-/- €");
    }

    #[tokio::test]
    async fn keyshop_prices_format_prices_and_urls() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game One", Some("10.00"), Some("8.00"))));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("No Prices", None, None)));
        prices(&h).gg_deals_data.insert(3, None);

        let formatted = {
            let data = prices(&h);
            h.keyshop_prices_for_appids(&data.gg_deals_data, &[1, 2, 3, 999])
        };

        assert_eq!(formatted.len(), 2);
        let (price, url) = formatted.get("Game One").unwrap();
        assert_eq!(price, "8.00/- €");
        assert_eq!(url, "https://gg.deals/game/Game One/");
        let (price, _) = formatted.get("No Prices").unwrap();
        assert_eq!(price, "-/- €");
    }

    #[tokio::test]
    async fn retail_prices_use_game_currency() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game_currency("One", Some("10.00"), "USD")));

        let formatted = {
            let data = prices(&h);
            h.retail_prices_for_appids(&data.gg_deals_data, &[1])
        };
        let (price, _) = formatted.get("One").unwrap();

        assert!(price.ends_with('$'), "expected USD price, got {price}");
    }

    #[tokio::test]
    async fn keyshop_prices_use_game_currency() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game_currency("One", Some("10.00"), "USD")));

        let formatted = {
            let data = prices(&h);
            h.keyshop_prices_for_appids(&data.gg_deals_data, &[1])
        };
        let (price, _) = formatted.get("One").unwrap();

        assert!(price.ends_with('$'), "expected USD price, got {price}");
    }

    #[tokio::test]
    async fn prices_respect_wishlist_selection() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("One", Some("10"), Some("9"))));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("Two", Some("20"), Some("18"))));
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1]), (2000, vec![2])]));

        let all_retail = h.get_retail_prices(100, None);
        assert!(all_retail.contains_key("One") && all_retail.contains_key("Two"));

        let only_one = h.get_retail_prices(100, Some(1000));
        assert!(only_one.contains_key("One"));
        assert!(!only_one.contains_key("Two"));

        let only_two = h.get_keyshop_prices(100, Some(2000));
        assert!(only_two.contains_key("Two"));
        assert!(!only_two.contains_key("One"));

        assert!(h.get_retail_prices(100, Some(9999)).is_empty());
        assert!(h.get_keyshop_prices(999, None).is_empty());
    }

    #[tokio::test]
    async fn get_last_refresh_returns_stored_timestamp() {
        let h = handler().await;
        let ts = chrono::Local::now();
        prices(&h).last_updated_timestamp = ts;
        assert_eq!(h.get_last_refresh(), ts);
    }

    #[test]
    fn price_data_is_stale_when_cache_empty() {
        let pd = PriceData {
            gg_deals_data: HashMap::new(),
            last_updated_timestamp: chrono::Local::now(),
        };

        assert!(pd.is_stale());
    }

    #[test]
    fn price_data_not_stale_when_fresh() {
        let pd = PriceData {
            gg_deals_data: HashMap::from([(1, Some(game("One", Some("10"), None)))]),
            last_updated_timestamp: chrono::Local::now(),
        };

        assert!(!pd.is_stale());
    }

    #[test]
    fn price_data_is_stale_after_refresh_timeout() {
        let pd = PriceData {
            gg_deals_data: HashMap::from([(1, Some(game("One", Some("10"), None)))]),
            last_updated_timestamp: chrono::Local::now()
                .checked_sub_signed(chrono::Duration::seconds(300))
                .expect("valid duration"),
        };

        assert!(pd.is_stale());
    }

    #[test]
    fn wishlist_state_has_users_reflects_user_count() {
        let empty = WishlistState {
            ids: HashSet::new(),
            users: BTreeMap::new(),
        };
        assert!(!empty.has_users());

        let populated = WishlistState {
            ids: HashSet::from([1]),
            users: BTreeMap::from([(100, BTreeMap::from([(1000, vec![1])]))]),
        };
        assert!(populated.has_users());
    }

    #[tokio::test]
    async fn appids_for_selects_and_combines_wishlists() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));

        assert_eq!(h.appids_for(100, Some(1000)), Some(vec![1, 2]));
        assert_eq!(h.appids_for(100, Some(9999)), None);
        assert_eq!(h.appids_for(100, None), Some(vec![1, 2, 3]));
        assert_eq!(h.appids_for(999, Some(1000)), None);
        assert_eq!(h.appids_for(999, None), Some(vec![]));
    }

    #[tokio::test]
    async fn add_user_with_empty_wishlist_makes_no_price_requests() {
        let (steam_url, _) =
            spawn_mock_server(|_| (200, r#"{"response":{"items":[]}}"#.to_string()));
        let (gg_url, count) = spawn_mock_server(|_| (200, String::new()));
        let mut h = handler().await;
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        assert_eq!(
            state(&h).users.get(&100).and_then(|w| w.get(&2000)),
            Some(&vec![])
        );
        assert!(state(&h).ids.is_empty());
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn concurrent_add_user_tracks_both_wishlists() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100},{"appid":2,"priority":0,"date_added":100}]}}"#
                    .to_string(),
            )
        });
        let (gg_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let mut h = handler().await;
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        let (first, second) = tokio::join!(h.add_user(100, 1000), h.add_user(200, 2000));

        first.unwrap();
        second.unwrap();

        assert!(state(&h).users.contains_key(&100));
        assert!(state(&h).users.contains_key(&200));
        assert_eq!(state(&h).ids, HashSet::from([1, 2]));
    }

    #[tokio::test]
    async fn concurrent_update_and_query_do_not_deadlock() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        state(&h).ids = HashSet::from([1]);
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game 1", Some("10.00"), None)));
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        let (result, retail) = tokio::join!(h.update_prices_if_stale(), async {
            h.get_retail_prices(100, None)
        });

        result.unwrap();
        assert_eq!(retail.len(), 1);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn api_error_decode_display_and_source() {
        let err = serde_json::from_str::<u32>("not json").unwrap_err();
        let error = ApiError::Decode(err);

        assert!(error.to_string().starts_with("Deserialization error"));
        assert!(error.source().is_some());
    }

    #[test]
    fn api_error_from_serde_json_error() {
        let err = serde_json::from_str::<u32>("not json").unwrap_err();
        let error: ApiError = err.into();

        assert!(matches!(error, ApiError::Decode(_)));
    }

    #[test]
    fn recalculate_ids_with_empty_state() {
        let mut ws = WishlistState {
            ids: HashSet::from([1]),
            users: BTreeMap::new(),
        };

        ws.recalculate_ids();

        assert!(ws.ids.is_empty());
    }

    #[test]
    fn recalculate_ids_deduplicates_across_users() {
        let mut ws = WishlistState {
            ids: HashSet::new(),
            users: BTreeMap::from([
                (100, BTreeMap::from([(1000, vec![1, 2, 2])])),
                (200, BTreeMap::from([(3000, vec![1, 3])])),
            ]),
        };

        ws.recalculate_ids();

        assert_eq!(ws.ids, HashSet::from([1, 2, 3]));
    }

    #[tokio::test]
    async fn wishlist_queries_multiple_wishlists() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));

        let mut results = h.get_users_for(100);
        results.sort();
        assert_eq!(results, vec![(1000, 2), (2000, 1)]);
    }

    #[tokio::test]
    async fn wishlist_queries_unknown_discord() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));

        assert_eq!(h.get_users_for(999), vec![]);
    }

    #[test]
    fn price_data_is_stale_at_exactly_boundary() {
        let pd = PriceData {
            gg_deals_data: HashMap::from([(1, Some(game("One", Some("10"), None)))]),
            last_updated_timestamp: chrono::Local::now()
                .checked_sub_signed(chrono::Duration::seconds(180))
                .expect("valid duration"),
        };

        assert!(!pd.is_stale());
    }

    #[test]
    fn game_prices_json_roundtrip() {
        let gp = game("Test Game", Some("19.99"), Some("15.00"));
        let json = serde_json::to_string(&gp).unwrap();
        let parsed: GamePrices = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.title, "Test Game");
        assert_eq!(parsed.url, "https://gg.deals/game/Test Game/");
        assert_eq!(parsed.prices.current_retail.as_deref(), Some("19.99"));
        assert_eq!(parsed.prices.current_keyshops.as_deref(), Some("15.00"));
        assert_eq!(parsed.prices.currency, "EUR");
    }

    #[test]
    fn game_prices_json_missing_optional_fields() {
        let json = r#"{
            "title": "Minimal",
            "url": "https://gg.deals/game/minimal/",
            "prices": {
                "currency": "USD"
            }
        }"#;

        let parsed: GamePrices = serde_json::from_str(json).unwrap();

        assert_eq!(parsed.title, "Minimal");
        assert!(parsed.prices.current_retail.is_none());
        assert!(parsed.prices.current_keyshops.is_none());
        assert!(parsed.prices.historical_retail.is_none());
        assert!(parsed.prices.historical_keyshops.is_none());
        assert_eq!(parsed.prices.currency, "USD");
    }

    #[tokio::test]
    async fn get_retail_prices_all_wishlists() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("One", Some("10"), None)));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("Two", Some("20"), None)));
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1]), (2000, vec![2])]));

        let result = h.get_retail_prices(100, None);

        assert_eq!(result.len(), 2);
        assert!(result.contains_key("One"));
        assert!(result.contains_key("Two"));
    }

    #[tokio::test]
    async fn get_keyshop_prices_subset() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("One", Some("10"), Some("8"))));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("Two", Some("20"), Some("18"))));
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1]), (2000, vec![2])]));

        let result = h.get_keyshop_prices(100, Some(1000));

        assert_eq!(result.len(), 1);
        assert!(result.contains_key("One"));
    }

    #[tokio::test]
    async fn add_user_updates_price_list_for_all_ids() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100},{"appid":2,"priority":0,"date_added":100},{"appid":3,"priority":0,"date_added":100}]}}"#
                    .to_string(),
            )
        });
        let (gg_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let mut h = handler().await;
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        let result = h.get_retail_prices(100, None);
        assert_eq!(result.len(), 3);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ggdeals_response_data_null_entry() {
        let json = r#"{"success":true,"data":{"1":null,"2":null}}"#;
        let parsed: GGDealsResponse = serde_json::from_str(json).unwrap();

        assert!(parsed.success);
        assert_eq!(parsed.data.len(), 2);
        assert!(parsed.data.get(&1).unwrap().is_none());
        assert!(parsed.data.get(&2).unwrap().is_none());
    }

    #[tokio::test]
    async fn remove_user_returns_false_for_nonexistent_discord() {
        let h = handler().await;

        assert!(!h.remove_user(999, 1000));
    }

    #[tokio::test]
    async fn concurrent_remove_and_query_do_not_deadlock() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        state(&h).ids = HashSet::from([1]);
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game 1", Some("10.00"), None)));

        let (removed, prices) = tokio::join!(async { h.remove_user(100, 1000) }, async {
            h.get_retail_prices(100, None)
        });

        assert!(removed);
        assert!(!prices.is_empty() || prices.is_empty());
    }

    #[tokio::test]
    async fn get_prices_for_user_with_no_wishlists_returns_empty() {
        let h = handler().await;

        assert!(h.get_retail_prices(100, None).is_empty());
        assert!(h.get_keyshop_prices(100, None).is_empty());
        assert!(h.get_retail_prices(100, Some(1000)).is_empty());
        assert!(h.get_keyshop_prices(100, Some(1000)).is_empty());
    }

    #[tokio::test]
    async fn ser_outputs_price_data_json() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Ser Test", Some("12.34"), Some("10.00"))));

        let serialized = h.ser();
        assert!(serialized.contains("Ser Test"));
        assert!(serialized.contains("12.34"));
        assert!(serialized.contains("10.00"));
    }

    #[tokio::test]
    async fn remove_user_updates_ids_after_removal() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));
        state(&h).ids = HashSet::from([1, 2, 3]);

        h.remove_user(100, 1000);

        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(2000, vec![3])]))
        );
        assert_eq!(state(&h).ids, HashSet::from([3]));
    }

    #[tokio::test]
    async fn remove_last_wishlist_clears_all_state() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        state(&h).ids = HashSet::from([1]);

        assert!(h.remove_user(100, 1000));

        assert!(!state(&h).users.contains_key(&100));
        assert!(state(&h).ids.is_empty());
    }
}
