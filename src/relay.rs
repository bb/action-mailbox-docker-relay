//! HTTP side: POSTs the raw message to the Action Mailbox (or Laravel Mailbox) ingress.
//! Mirrors ActionMailbox::Relayer (messages) and its
//! Net::HTTP settings: 1s connect timeout, 10s read timeout, no redirects.

use std::error::Error as _;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use reqwest::{Body, Client, StatusCode, Url, redirect};

pub const USER_AGENT: &str = concat!(
    "action-mailbox-docker-relay v",
    env!("CARGO_PKG_VERSION"),
    " https://github.com/bb/action-mailbox-docker-relay"
);

pub struct Relayer {
    client: Client,
    pub url: Url,
    authorization: HeaderValue,
    content_type: HeaderValue,
}

fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn has_host(url: &str) -> bool {
    url.split_once("://")
        .is_some_and(|(_, rest)| !rest.is_empty() && !rest.starts_with(['/', ':', '?', '#']))
}

/// Error text including its causes, e.g. "error sending request: connection refused".
fn describe(err: &reqwest::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

impl Relayer {
    pub fn new(
        url: &str,
        username: &str,
        password: &str,
        content_type: &str,
    ) -> Result<Self, String> {
        let invalid = || format!("Invalid URL {url}: needs http:// or https:// and a host");
        // checked on the text: URL parsing would read "http:///x" as host "x"
        if !has_host(url) {
            return Err(invalid());
        }
        let url = Url::parse(url).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid());
        }
        let mut authorization = HeaderValue::from_str(&format!(
            "Basic {}",
            base64(format!("{username}:{password}").as_bytes())
        ))
        .map_err(|e| format!("Invalid INGRESS_PASSWORD: {e}"))?;
        let content_type = HeaderValue::from_str(content_type)
            .map_err(|_| format!("Invalid CONTENT_TYPE: {content_type:?}"))?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(1))
            .read_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(2))
            .redirect(redirect::Policy::none())
            .tcp_nodelay(true)
            .build()
            .map_err(|e| format!("Unable to create HTTP client: {e}"))?;
        Ok(Relayer {
            client,
            url,
            authorization,
            content_type,
        })
    }

    /// Ok or Err with the text to log; every failure is transient, as in Rails' relayer.
    pub async fn relay(&self, body: Body, len: u64) -> Result<String, String> {
        let response = self
            .client
            .post(self.url.clone())
            .header(CONTENT_TYPE, self.content_type.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_LENGTH, len)
            .body(body)
            .send()
            .await;
        match response {
            Ok(response) => {
                let status = response.status();
                // drain the body so the connection can go back to the keep-alive pool
                let _ = response.bytes().await;
                if status.is_success() {
                    Ok("Successfully relayed message to ingress".into())
                } else if status == StatusCode::UNAUTHORIZED {
                    Err("Invalid credentials for ingress".into())
                } else {
                    Err(format!("HTTP {}", status.as_u16()))
                }
            }
            Err(e) if e.is_timeout() => Err("Timed out relaying to ingress".into()),
            Err(e) if e.is_connect() || e.is_request() || e.is_body() => Err(format!(
                "Network error relaying to ingress: {}",
                describe(&e)
            )),
            Err(e) => Err(format!("Error relaying to ingress: {}", describe(&e))),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_is_required() {
        for url in ["http://ingress/x", "https://[::1]:3000/"] {
            assert!(super::has_host(url), "{url}");
        }
        for url in ["http://", "http:///x", "http://:80/", "ingress:8080/x"] {
            assert!(!super::has_host(url), "{url}");
        }
    }

    #[test]
    fn base64_matches_ruby_pack_m0() {
        assert_eq!(
            super::base64(b"actionmailbox:actionmailbox"),
            "YWN0aW9ubWFpbGJveDphY3Rpb25tYWlsYm94"
        );
        assert_eq!(super::base64(b"a"), "YQ==");
        assert_eq!(super::base64(b"ab"), "YWI=");
        assert_eq!(super::base64(b""), "");
    }
}
