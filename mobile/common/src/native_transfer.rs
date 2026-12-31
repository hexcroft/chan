//! Native HTTP transport shared by gateway and devserver requests.

use std::time::Duration;

use reqwest::{header, Method, Request, RequestBuilder, Response, StatusCode};
use tokio::time::Instant;

/// A transfer request's error as the page may show and keep it: what
/// failed, down to the cause the system gave, without the request URL.
/// The page builds that URL, and on the loopback surface it carries
/// the tenant's bearer token in its `t` query, while reqwest's own
/// Display names the URL and stops before the cause.
pub fn reason_without_url(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut reason = error.to_string();
    let mut cause = std::error::Error::source(&error);
    while let Some(next) = cause {
        reason.push_str(": ");
        reason.push_str(&next.to_string());
        cause = next.source();
    }
    reason
}

/// reqwest selects the proxy and adds its credentials at execute time.
/// Its automatic redirects can carry that header into a TLS tunnel when
/// the scheme alone changes. Retain only the caller's unexecuted request
/// and give each hop the remainder of the original transfer timeout.
pub(crate) async fn send_with_redirects(
    builder: RequestBuilder,
    default_timeout: Duration,
) -> Result<Response, String> {
    let (client, request) = builder.build_split();
    let mut request = request.map_err(reason_without_url)?;
    request.headers_mut().remove(header::PROXY_AUTHORIZATION);
    let timeout = request.timeout().copied().unwrap_or(default_timeout);
    let start = Instant::now();
    let mut remaining = 10;
    loop {
        *request.timeout_mut() = Some(
            timeout
                .checked_sub(start.elapsed())
                .ok_or("HTTP request timed out")?,
        );
        let replay = request.try_clone();
        let response = client.execute(request).await.map_err(reason_without_url)?;
        if !matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            return Ok(response);
        }
        let (Some(mut next), Some(location)) = (replay, response.headers().get(header::LOCATION))
        else {
            return Ok(response);
        };
        if remaining == 0 {
            return Err("too many HTTP redirects".into());
        }
        remaining -= 1;
        redirect(
            &mut next,
            response.status(),
            location.to_str().map_err(|_| "invalid HTTP redirect")?,
        )?;
        request = next;
    }
}

fn redirect(request: &mut Request, status: StatusCode, location: &str) -> Result<(), &'static str> {
    let next = request
        .url()
        .join(location)
        .map_err(|_| "invalid HTTP redirect")?;
    if !matches!(next.scheme(), "http" | "https")
        || !next.username().is_empty()
        || next.password().is_some()
    {
        return Err("invalid HTTP redirect");
    }
    if next.origin() != request.url().origin() {
        let headers = request.headers_mut();
        headers.remove(header::AUTHORIZATION);
        headers.remove(header::COOKIE);
        headers.remove("x-chan-csrf");
        headers.remove(header::HOST);
    }
    if matches!(
        status,
        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER
    ) {
        if request.method() != Method::HEAD {
            *request.method_mut() = Method::GET;
        }
        *request.body_mut() = None;
        let headers = request.headers_mut();
        headers.remove(header::CONTENT_LENGTH);
        headers.remove(header::CONTENT_TYPE);
        headers.remove(header::CONTENT_ENCODING);
        headers.remove(header::TRANSFER_ENCODING);
    }
    *request.url_mut() = next;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        let mut req = Request::new(
            Method::POST,
            "http://local.test:8080/api/start".parse().unwrap(),
        );
        *req.body_mut() = Some("{}".into());
        let headers = req.headers_mut();
        headers.insert(header::CONTENT_LENGTH, "2".parse().unwrap());
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        for name in ["authorization", "cookie", "x-chan-csrf"] {
            headers.insert(name, "private".parse().unwrap());
        }
        req
    }

    #[test]
    fn redirect_checks_the_whole_origin_and_does_not_restore_secrets() {
        for location in [
            "https://local.test:8080/",
            "http://local.test:8081/",
            "//other.test:8080/",
        ] {
            let mut req = request();
            for hop in [location, "http://local.test:8080/back"] {
                redirect(&mut req, StatusCode::PERMANENT_REDIRECT, hop).unwrap();
                for name in ["authorization", "cookie", "x-chan-csrf"] {
                    assert!(!req.headers().contains_key(name));
                }
                assert_eq!(req.method(), Method::POST);
                assert_eq!(req.body().unwrap().as_bytes().unwrap(), b"{}");
            }
        }
        for location in [
            "ftp://local.test/",
            "//user:secret@local.test/",
            "//:secret@local.test/",
        ] {
            let error = redirect(&mut request(), StatusCode::FOUND, location).unwrap_err();
            assert!(!error.contains("secret"));
        }
    }

    #[test]
    fn relative_redirects_preserve_session_and_strip_replaced_content() {
        for status in [
            StatusCode::MOVED_PERMANENTLY,
            StatusCode::FOUND,
            StatusCode::SEE_OTHER,
        ] {
            for method in [Method::GET, Method::HEAD, Method::PUT, Method::POST] {
                let mut req = request();
                *req.method_mut() = method.clone();
                redirect(&mut req, status, "finish").unwrap();
                assert_eq!(req.url().path(), "/api/finish");
                assert_eq!(
                    req.method(),
                    if method == Method::HEAD {
                        Method::HEAD
                    } else {
                        Method::GET
                    }
                );
                assert!(req.body().is_none());
                assert!(!req.headers().contains_key(header::CONTENT_LENGTH));
                assert!(!req.headers().contains_key(header::CONTENT_TYPE));
                for name in ["authorization", "cookie", "x-chan-csrf"] {
                    assert!(req.headers().contains_key(name));
                }
            }
        }
    }
}
