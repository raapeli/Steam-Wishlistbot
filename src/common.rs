use std::{
    fmt,
    sync::{Mutex, MutexGuard, PoisonError},
};

#[derive(Debug)]
pub enum ApiError {
    UnsuccesfulResponse,
    Http(reqwest::Error),
    Decode(serde_json::Error),
    Storage(std::io::Error),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::UnsuccesfulResponse => write!(f, "Unsuccesfull response from gg.deals"),
            ApiError::Http(e) => write!(f, "HTTP error: {e}"),
            ApiError::Decode(e) => write!(f, "Deserialization error: {e}"),
            ApiError::Storage(e) => write!(f, "Wishlist storage error: {e}"),
        }
    }
}

impl std::error::Error for ApiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ApiError::Http(e) => Some(e),
            ApiError::Decode(e) => Some(e),
            ApiError::Storage(e) => Some(e),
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

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        Self::Storage(err)
    }
}

//TODO: Save current and historical for on site formatting maybe
//Allow dead code for future proofing
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct PriceEntry {
    pub appid: u32,
    pub title: String,
    pub price: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PriceType {
    Retail,
    Keyshop,
}

impl PriceType {
    pub fn display_title(&self) -> &'static str {
        match self {
            PriceType::Retail => "Retail prices",
            PriceType::Keyshop => "Keyshop prices",
        }
    }

    pub fn all_variants() -> &'static [Self] {
        &[Self::Retail, Self::Keyshop]
    }

    pub fn custom_id(&self) -> String {
        match self {
            Self::Retail => "view_retail".to_string(),
            Self::Keyshop => "view_keyshop".to_string(),
        }
    }
}

/// GET from url that returns JSON and deserialize it
pub async fn fetch_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: impl reqwest::IntoUrl,
) -> Result<T, ApiError> {
    let bytes = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub trait MutexExt<T> {
    /// Locks the mutex, automatically recovering from lock poisoning if a thread
    /// previously panicked while holding the guard.
    fn lock_poison_free(&self) -> MutexGuard<'_, T>;
}

impl<T> MutexExt<T> for Mutex<T> {
    fn lock_poison_free(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
