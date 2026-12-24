//! Covers for the car screen. The shell has no network of its own, so the
//! daemon fetches them: only from Spotify's picture hosts, only small ones, and
//! the last few stay in memory.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use carlink_core::{ServiceError, ServiceResult};

use crate::spotify_pages::Kept;

/// Largest picture passed on, bytes. It travels as base64 in one IPC line of
/// at most 256 KiB.
pub const MAX_PICTURE: usize = 150 * 1024;

/// Longest time for one picture.
const PICTURE_TIME: Duration = Duration::from_secs(6);

/// How many pictures are kept, and for how long.
const KEPT_PICTURES: usize = 32;
const KEPT_FOR: Duration = Duration::from_secs(60 * 60);

/// Hosts that carry Spotify's pictures; the dot is part of the check.
const HOSTS: [&str; 2] = [".scdn.co", ".spotifycdn.com"];

/// The first characters of a picture's name give its size: 640 and about 300
/// pixels, of a cover and of an artist.
const SIZES: [(&str, &str); 2] = [
    ("ab67616d0000b273", "ab67616d00001e02"),
    ("ab6761610000e5eb", "ab67616100005174"),
];

/// The address when it is a picture of Spotify. Plain HTTP becomes HTTPS.
pub fn picture_address(url: &str) -> Option<url::Url> {
    let url = match url.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => url.to_string(),
    };
    let url = url::Url::parse(&url).ok()?;
    let host = url.host_str()?;
    let fine = url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && HOSTS.iter().any(|h| host.ends_with(h));
    fine.then_some(url)
}

/// The same picture about 300 pixels wide, when its name says how.
fn smaller(url: &str) -> Option<String> {
    let (large, small) = SIZES.iter().find(|(large, _)| url.contains(large))?;
    Some(url.replacen(large, small, 1))
}

/// Why a picture did not come.
#[derive(Debug, PartialEq)]
enum Failed {
    TooLarge,
    Other(ServiceError),
}

fn failed(why: &str) -> Failed {
    Failed::Other(ServiceError::unavailable(why))
}

/// Reads one picture. The client must not follow redirects.
async fn fetch(client: &reqwest::Client, url: url::Url) -> Result<Vec<u8>, Failed> {
    let request = client.get(url).timeout(PICTURE_TIME);
    let mut response = request
        .send()
        .await
        .map_err(|_| failed("The cover did not load"))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(failed("Spotify does not have this cover"));
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_PICTURE as u64)
    {
        return Err(Failed::TooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(part) = response
        .chunk()
        .await
        .map_err(|_| failed("The cover did not load"))?
    {
        if bytes.len() + part.len() > MAX_PICTURE {
            return Err(Failed::TooLarge);
        }
        bytes.extend_from_slice(&part);
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) || bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Ok(bytes)
    } else {
        Err(failed("The cover is no picture"))
    }
}

/// The covers seen last.
pub struct Pictures(Mutex<Kept<Arc<Vec<u8>>>>);

impl Default for Pictures {
    fn default() -> Self {
        Self(Mutex::new(Kept::new(KEPT_PICTURES, KEPT_FOR)))
    }
}

impl std::fmt::Debug for Pictures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pictures").finish_non_exhaustive()
    }
}

impl Pictures {
    fn lock(&self) -> std::sync::MutexGuard<'_, Kept<Arc<Vec<u8>>>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The bytes of a cover. One that is too large comes in the next size.
    pub async fn get(&self, client: &reqwest::Client, url: &str) -> ServiceResult<Vec<u8>> {
        let address =
            picture_address(url).ok_or_else(|| ServiceError::invalid("not a Spotify cover"))?;
        let kept = self.lock().get(url).cloned();
        if let Some(bytes) = kept {
            return Ok(bytes.to_vec());
        }
        let next = smaller(address.as_str()).and_then(|u| picture_address(&u));
        let mut got = fetch(client, address).await;
        if let (Err(Failed::TooLarge), Some(next)) = (&got, next) {
            got = fetch(client, next).await;
        }
        let bytes = got.map_err(|e| match e {
            Failed::TooLarge => ServiceError::unavailable("The cover is too large"),
            Failed::Other(e) => e,
        })?;
        self.lock().put(url, Arc::new(bytes.clone()));
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_spotifys_hosts_are_asked() {
        for good in [
            "https://i.scdn.co/image/ab",
            "http://i.scdn.co/image/ab",
            "https://image-cdn-ak.spotifycdn.com/image/ab",
        ] {
            assert_eq!(picture_address(good).unwrap().scheme(), "https");
        }
        for bad in [
            "https://scdn.co/x",
            "https://evilscdn.co/x",
            "https://i.scdn.co.evil.example/x",
            "https://evil.example/i.scdn.co",
            "https://i.scdn.co@evil.example/x",
            "https://me@i.scdn.co/x",
            "https://i.scdn.co:8443/x",
            "file://i.scdn.co/x",
            "https://127.0.0.1/x",
            "",
        ] {
            assert!(picture_address(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_large_cover_has_a_smaller_one() {
        assert_eq!(
            smaller("https://i.scdn.co/image/ab67616d0000b273ff").as_deref(),
            Some("https://i.scdn.co/image/ab67616d00001e02ff")
        );
        assert!(smaller("https://i.scdn.co/image/ab67616d00001e02ff").is_none());
    }

    /// Answers one request with `head` and `body`.
    async fn serve(head: String, body: Vec<u8>) -> url::Url {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0u8; 2048]).await;
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        });
        url::Url::parse(&format!("http://{address}/x")).unwrap()
    }

    #[tokio::test]
    async fn pictures_are_small_real_and_not_redirected() {
        crate::install_test_crypto();
        let client = crate::geocode::build_client(Duration::from_secs(5)).unwrap();
        let ok = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0];
        let url = serve(ok.into(), jpeg.clone()).await;
        assert_eq!(fetch(&client, url).await.unwrap(), jpeg);
        // Without a length it is cut off while it comes.
        jpeg.resize(MAX_PICTURE + 1, 0);
        let url = serve(ok.into(), jpeg).await;
        assert_eq!(fetch(&client, url).await, Err(Failed::TooLarge));
        let long = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_PICTURE + 1
        );
        let url = serve(long, Vec::new()).await;
        assert_eq!(fetch(&client, url).await, Err(Failed::TooLarge));
        for (head, body) in [
            (ok, "<html>"),
            (
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n",
                "",
            ),
        ] {
            let url = serve(head.into(), body.into()).await;
            assert!(matches!(fetch(&client, url).await, Err(Failed::Other(_))));
        }
    }
}
