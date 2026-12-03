//! The HTTP transport mostrod talks to Cashu mints over (issue #1046).
//!
//! cdk's default transport resolves the mint's host on every request. On an
//! open node (`mint_urls = []`) the maker picks the mint, so mostrod checks
//! that the host resolves to a public address first — but a name server that
//! answers differently on the next lookup (DNS rebinding) would then steer
//! the request to a private one. [`MintTransport::pinned`] closes that gap:
//! the host is pinned to the address that passed the check, the same way
//! `lnurl_get` pins LNURL requests. Redirects are never followed.
//!
//! System proxies (`HTTP_PROXY`, …) are ignored: a proxy would resolve the
//! host itself and bypass the pin. Response bodies are capped at
//! [`MAX_MINT_RESPONSE_BYTES`], so a maker-chosen mint cannot exhaust the
//! node's memory before the request times out.
//!
//! A Cashu error ([NUT-00]) is a 400 whose body parses as `ErrorResponse`, or
//! a success status whose body does not decode as the expected answer and
//! carries both `code` and `detail`. Every other non-2xx response is an
//! `HttpError` with its status, whatever its body.
//!
//! [NUT-00]: https://github.com/cashubtc/nuts/blob/main/00.md

use std::collections::HashMap;
use std::net::SocketAddr;

use async_trait::async_trait;
use cdk::error::{Error, ErrorResponse};
use cdk::nuts::AuthToken;
use cdk::wallet::HttpTransport;
use reqwest::redirect::Policy;
use reqwest::RequestBuilder;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Serialize;

/// Largest mint response body read, in bytes. The biggest legitimate reply,
/// the full keyset listing, is a few KiB per keyset.
pub const MAX_MINT_RESPONSE_BYTES: usize = 1024 * 1024;

/// A no-redirect, no-proxy HTTP transport, optionally pinned to one checked
/// address.
#[derive(Debug, Clone)]
pub struct MintTransport {
    inner: reqwest::Client,
}

impl Default for MintTransport {
    /// Unpinned: the host is resolved per request. For mints the operator
    /// listed in `mint_urls`.
    fn default() -> Self {
        Self::build(None).expect("a no-redirect reqwest client always builds")
    }
}

impl MintTransport {
    /// Send every request for `host` to `addr`, never re-resolving the name.
    /// The URL's port is still the one used, as with reqwest's `resolve`.
    pub fn pinned(host: &str, addr: SocketAddr) -> Result<Self, Error> {
        Self::build(Some((host, addr)))
    }

    fn build(pin: Option<(&str, SocketAddr)>) -> Result<Self, Error> {
        let mut builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .user_agent(concat!("mostro/", env!("CARGO_PKG_VERSION")));
        if let Some((host, addr)) = pin {
            builder = builder.resolve(host, addr);
        }
        let inner = builder
            .build()
            .map_err(|e| Error::HttpError(None, e.to_string()))?;
        Ok(Self { inner })
    }

    async fn send<R: DeserializeOwned>(
        request: RequestBuilder,
        auth: Option<AuthToken>,
    ) -> Result<R, Error> {
        let request = match auth {
            Some(auth) => request.header(auth.header_key(), auth.to_string()),
            None => request,
        };
        let response = request
            .send()
            .await
            .map_err(|e| Error::HttpError(None, e.to_string()))?;
        let status = response.status().as_u16();
        let body = read_capped(response).await?;

        if !(200..300).contains(&status) {
            // NUT-00 errors come with a 400. Any other status keeps itself,
            // whatever the body: an overload, an auth wall, a proxy or a wrong
            // path must not read as a refusal of the seller's token.
            if status == 400 {
                if let Ok(err_resp) = serde_json::from_str::<ErrorResponse>(&body) {
                    return Err(err_resp.into());
                }
            }
            return Err(Error::HttpError(Some(status), body));
        }
        // On a success status, only a body that really is a NUT-00 error, with
        // both `code` and `detail`, reads as a refusal. `ErrorResponse` alone
        // is too lenient: `detail` is optional, so a maintenance notice with a
        // numeric `code` would pass for one.
        serde_json::from_str::<R>(&body).map_err(|decode| {
            // Only the field names are read: the mint picks the body, and a
            // tree of its values would cost many times its size.
            let has_detail = serde_json::from_str::<HashMap<String, IgnoredAny>>(&body)
                .is_ok_and(|fields| fields.contains_key("detail"));
            match serde_json::from_str::<ErrorResponse>(&body) {
                Ok(err_resp) if has_detail => err_resp.into(),
                _ => decode.into(),
            }
        })
    }
}

/// The response body as UTF-8, refusing one longer than
/// [`MAX_MINT_RESPONSE_BYTES`] — announced by `content-length` or not.
async fn read_capped(mut response: reqwest::Response) -> Result<String, Error> {
    let too_large = || {
        Error::HttpError(
            None,
            format!("mint response exceeds {MAX_MINT_RESPONSE_BYTES} bytes"),
        )
    };
    if response
        .content_length()
        .is_some_and(|len| len > MAX_MINT_RESPONSE_BYTES as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| Error::HttpError(None, e.to_string()))?
    {
        if body.len() + chunk.len() > MAX_MINT_RESPONSE_BYTES {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|e| Error::HttpError(None, e.to_string()))
}

#[async_trait]
impl HttpTransport for MintTransport {
    fn with_proxy(
        &mut self,
        _proxy: reqwest::Url,
        _host_matcher: Option<&str>,
        _accept_invalid_certs: bool,
    ) -> Result<(), Error> {
        Err(Error::Custom(
            "mostrod's mint transport does not support proxies".to_string(),
        ))
    }

    async fn http_get<R>(&self, url: reqwest::Url, auth: Option<AuthToken>) -> Result<R, Error>
    where
        R: DeserializeOwned,
    {
        Self::send(self.inner.get(url.as_str()), auth).await
    }

    async fn http_post<P, R>(
        &self,
        url: reqwest::Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<R, Error>
    where
        P: Serialize + ?Sized + Send + Sync,
        R: DeserializeOwned,
    {
        Self::send(self.inner.post(url.as_str()).json(payload), auth).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serve one canned HTTP response on a loopback port; return its address.
    async fn serve_once(response: impl Into<Vec<u8>>) -> SocketAddr {
        let response: Vec<u8> = response.into();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            // The client may hang up early (an oversized body); that's fine.
            let _ = socket.write_all(&response).await;
            let _ = socket.shutdown().await;
        });
        addr
    }

    #[tokio::test]
    async fn pinned_transport_sends_the_host_to_the_pinned_address() {
        // `mint.invalid` never resolves (RFC 6761), so reaching the server at
        // all proves the request went to the pinned address, not to DNS.
        let addr = serve_once(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\n\r\n{\"ok\":true}",
        )
        .await;
        let transport = MintTransport::pinned("mint.invalid", addr).unwrap();
        let url =
            reqwest::Url::parse(&format!("http://mint.invalid:{}/v1/info", addr.port())).unwrap();

        let body: serde_json::Value = transport.http_get(url, None).await.expect("pinned GET");
        assert_eq!(body, serde_json::json!({ "ok": true }));
    }

    /// The full `CashuClient::connect` checks (mint info, NUTs, sat keyset)
    /// through a pinned transport, against a live mint reached by a name that
    /// never resolves.
    #[tokio::test]
    #[ignore = "requires a running mint and CASHU_TEST_MINT_URL"]
    async fn connect_pinned_reaches_a_live_mint_by_its_pinned_address() {
        let Ok(mint_url) = std::env::var("CASHU_TEST_MINT_URL") else {
            eprintln!("CASHU_TEST_MINT_URL unset; skipping");
            return;
        };
        let live = reqwest::Url::parse(&mint_url).expect("CASHU_TEST_MINT_URL must be a URL");
        let addr = live
            .socket_addrs(|| None)
            .expect("mint address")
            .into_iter()
            .next()
            .expect("mint address");
        let pinned_url = format!("{}://mint.invalid:{}", live.scheme(), addr.port());

        let client = crate::cashu::CashuClient::connect_pinned(&pinned_url, addr)
            .await
            .expect("connect through the pinned address");
        assert_eq!(
            client.mint_url().to_string().trim_end_matches('/'),
            pinned_url
        );
    }

    #[tokio::test]
    async fn transport_refuses_an_oversized_body() {
        let body = "a".repeat(MAX_MINT_RESPONSE_BYTES + 1);
        // Announced by content-length, and streamed without one.
        for head in [
            format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len()),
            "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_string(),
        ] {
            let addr = serve_once(format!("{head}{body}")).await;
            let url = reqwest::Url::parse(&format!("http://{addr}/v1/keys")).unwrap();

            let err = MintTransport::default()
                .http_get::<serde_json::Value>(url, None)
                .await
                .expect_err("an oversized body must be refused");
            assert!(
                matches!(&err, Error::HttpError(None, msg) if msg.contains("exceeds")),
                "{head:?}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn transport_does_not_follow_redirects() {
        let addr = serve_once(
            "HTTP/1.1 302 Found\r\nlocation: http://169.254.169.254/latest\r\ncontent-length: 0\r\n\r\n",
        )
        .await;
        let transport = MintTransport::default();
        let url = reqwest::Url::parse(&format!("http://{addr}/v1/info")).unwrap();

        let err = transport
            .http_get::<serde_json::Value>(url, None)
            .await
            .expect_err("a redirect must not be followed");
        assert!(matches!(err, Error::HttpError(Some(302), _)), "{err:?}");
    }

    #[tokio::test]
    async fn transport_surfaces_a_cashu_error_response() {
        let addr = serve_once(
            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 40\r\n\r\n{\"code\":11001,\"detail\":\"Token is spent\"}",
        )
        .await;
        let transport = MintTransport::default();
        let url = reqwest::Url::parse(&format!("http://{addr}/v1/checkstate")).unwrap();

        let err = transport
            .http_post::<_, serde_json::Value>(url, None, &serde_json::json!({}))
            .await
            .expect_err("a 400 with a Cashu error body is an error");
        assert!(!matches!(err, Error::HttpError(..)), "{err:?}");
    }

    /// An overload or outage keeps its status even when the mint explains it
    /// with a structured body, so the cooldown can tell it from a refusal.
    #[tokio::test]
    async fn transport_keeps_the_status_of_a_structured_429_or_5xx() {
        for (status, reason) in [(503, "Service Unavailable"), (429, "Too Many Requests")] {
            let body = "{\"code\":11001,\"detail\":\"busy\"}";
            let addr = serve_once(format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            ))
            .await;
            let url = reqwest::Url::parse(&format!("http://{addr}/v1/checkstate")).unwrap();

            let err = MintTransport::default()
                .http_post::<_, serde_json::Value>(url, None, &serde_json::json!({}))
                .await
                .expect_err("an overloaded mint is an error");
            assert!(
                matches!(&err, Error::HttpError(Some(s), _) if *s == status),
                "{err:?}"
            );
            assert!(crate::cashu::Error::from(err).mint_is_not_answering());
        }
    }

    /// NUT-00 errors come with a 400. A structured body on another status (an
    /// auth wall, a proxy, a wrong path, a redirect) keeps its status, so it
    /// is not read as a refusal of what was sent.
    #[tokio::test]
    async fn a_structured_body_on_another_status_keeps_the_status() {
        for status in [302, 401, 403, 404, 407] {
            let body = r#"{"code":11001,"detail":"nope"}"#;
            let addr = serve_once(format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            ))
            .await;
            let url = reqwest::Url::parse(&format!("http://{addr}/v1/checkstate")).unwrap();

            let err = MintTransport::default()
                .http_post::<_, serde_json::Value>(url, None, &serde_json::json!({}))
                .await
                .expect_err("not a success");
            assert!(
                matches!(&err, Error::HttpError(Some(s), _) if *s == status),
                "{status}: {err:?}"
            );
        }
    }

    /// A mint that refuses with a success status still refused: `code` plus
    /// `detail` is a NUT-00 error whatever the status.
    #[tokio::test]
    async fn a_2xx_cashu_error_is_still_a_refusal() {
        let body = r#"{"code":11001,"detail":"Token is spent"}"#;
        let addr = serve_once(format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await;
        let url = reqwest::Url::parse(&format!("http://{addr}/v1/checkstate")).unwrap();
        let answer: Result<cdk::nuts::CheckStateResponse, Error> = MintTransport::default()
            .http_post(url, None, &serde_json::json!({}))
            .await;
        let error = answer.expect_err("a refusal is an error");
        assert!(matches!(error, Error::TokenAlreadySpent), "{error:?}");
    }

    /// Whatever else a refusal carries does not turn it into something else,
    /// not even a value a generic JSON tree cannot hold.
    #[tokio::test]
    async fn a_2xx_cashu_error_with_an_odd_extra_field_is_still_a_refusal() {
        let body = r#"{"code":11001,"detail":"Token is spent","extra":1e400}"#;
        let addr = serve_once(format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await;
        let url = reqwest::Url::parse(&format!("http://{addr}/v1/checkstate")).unwrap();
        let answer: Result<cdk::nuts::CheckStateResponse, Error> = MintTransport::default()
            .http_post(url, None, &serde_json::json!({}))
            .await;
        let error = answer.expect_err("a refusal is an error");
        assert!(matches!(error, Error::TokenAlreadySpent), "{error:?}");
    }

    /// A notice that happens to carry a numeric `code` has no `detail`, so on
    /// a 200 it is not a Cashu `ErrorResponse` either.
    #[tokio::test]
    async fn a_2xx_notice_with_a_numeric_code_is_not_a_mint_refusal() {
        for body in [r#"{"code":503,"message":"maintenance"}"#, "[503]"] {
            let addr = serve_once(format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            ))
            .await;
            let url = reqwest::Url::parse(&format!("http://{addr}/v1/checkstate")).unwrap();
            let answer: Result<cdk::nuts::CheckStateResponse, Error> = MintTransport::default()
                .http_post(url, None, &serde_json::json!({}))
                .await;
            let error = answer.expect_err("not a checkstate response");
            assert!(
                matches!(error, Error::SerdeJsonError(_)),
                "{body}: {error:?}"
            );
        }
    }

    /// A 200 with some other JSON (a maintenance notice) is not a Cashu
    /// `ErrorResponse`: it must not read as the mint refusing the request.
    #[tokio::test]
    async fn a_2xx_with_other_json_is_not_a_mint_refusal() {
        let body = r#"{"status":"maintenance"}"#;
        let addr = serve_once(format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await;
        let url = reqwest::Url::parse(&format!("http://{addr}/v1/keys")).unwrap();
        let answer: Result<cdk::nuts::KeysResponse, Error> =
            MintTransport::default().http_get(url, None).await;
        let error = answer.expect_err("not a keys response");
        assert!(matches!(error, Error::SerdeJsonError(_)), "{error:?}");
    }
}
