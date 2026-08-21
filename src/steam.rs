use std::result::Result;

use serde::Deserialize;

use crate::ggdeals;

#[derive(Deserialize, Debug)]
struct WishlistItem {
    appid: u32,
    /* also returns these but aren't currently needed
    * priority: u32,
    date_added: u64, */
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct WishlistData {
    items: Vec<WishlistItem>,
}

#[derive(Deserialize, Debug, Default)]
struct SteamWishListResponse {
    response: WishlistData,
}

#[derive(Debug)]
pub struct SteamClient {
    client: reqwest::Client,
    // For mock testing
    base_url: String,
}

impl SteamClient {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            base_url: "https://api.steampowered.com".to_string(),
        }
    }

    #[cfg(test)]
    pub fn with_base_url(client: reqwest::Client, base_url: String) -> Self {
        Self { client, base_url }
    }

    pub async fn fetch_wishlist(&self, steam_id: u64) -> Result<Vec<u32>, ggdeals::ApiError> {
        let bytes = self
            .client
            .get(std::format!(
                "{}/IWishlistService/GetWishlist/v1/?steamid={}",
                self.base_url,
                steam_id
            ))
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        let response: SteamWishListResponse = serde_json::from_slice(&bytes)?;

        Ok(response
            .response
            .items
            .into_iter()
            .map(|x| x.appid)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::ggdeals::ApiError;

    use super::*;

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

    fn steam_client(base_url: &str) -> SteamClient {
        SteamClient::with_base_url(reqwest::Client::new(), base_url.to_string())
    }

    #[test]
    fn wishlist_response_parses() {
        let json = r#"{
            "response": {
                "items": [
                    {"appid": 1, "priority": 0, "date_added": 100},
                    {"appid": 2, "priority": 1, "date_added": 200}
                ]
            }
        }"#;

        let parsed: SteamWishListResponse = serde_json::from_str(json).unwrap();

        assert_eq!(parsed.response.items.len(), 2);
        assert_eq!(parsed.response.items[0].appid, 1);
        assert_eq!(parsed.response.items[1].appid, 2);
    }

    #[tokio::test]
    async fn fetch_wishlist_returns_appids() {
        let (base_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100},{"appid":2,"priority":1,"date_added":200}]}}"#
                    .to_string(),
            )
        });
        let client = steam_client(&base_url);

        let appids = client.fetch_wishlist(123).await.unwrap();

        assert_eq!(appids, vec![1, 2]);
    }

    #[tokio::test]
    async fn fetch_wishlist_errors_on_bad_response() {
        let (base_url, _) = spawn_mock_server(|_| (200, "not json".to_string()));
        let client = steam_client(&base_url);

        let err = client.fetch_wishlist(123).await.unwrap_err();

        assert!(matches!(err, ApiError::Decode(_)));
    }

    #[tokio::test]
    async fn fetch_wishlist_errors_on_http_error() {
        let (base_url, _) = spawn_mock_server(|_| (500, "boom".to_string()));
        let client = steam_client(&base_url);

        let err = client.fetch_wishlist(123).await.unwrap_err();

        assert!(matches!(err, ApiError::Http(_)));
    }

    #[tokio::test]
    async fn fetch_wishlist_empty_items_returns_empty_vec() {
        let (base_url, _) =
            spawn_mock_server(|_| (200, r#"{"response":{"items":[]}}"#.to_string()));
        let client = steam_client(&base_url);

        let appids = client.fetch_wishlist(123).await.unwrap();

        assert!(appids.is_empty());
    }

    #[tokio::test]
    async fn fetch_wishlist_sends_steamid_query_param() {
        let (base_url, _) = spawn_mock_server(|request| {
            if request.contains("steamid=76561198800149689") {
                (200, r#"{"response":{"items":[]}}"#.to_string())
            } else {
                (400, String::new())
            }
        });
        let client = steam_client(&base_url);

        client.fetch_wishlist(76561198800149689).await.unwrap();
    }

    #[tokio::test]
    async fn bug_fetch_wishlist_missing_items_returns_empty_vec() {
        let (base_url, _) = spawn_mock_server(|_| (200, r#"{"response":{}}"#.to_string()));
        let client = steam_client(&base_url);

        let appids = client.fetch_wishlist(123).await.unwrap();

        assert!(
            appids.is_empty(),
            "missing `items` should be treated as an empty wishlist"
        );
    }
}
