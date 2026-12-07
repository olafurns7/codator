use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use codator_core::cancel::Cancel;
use http::{StatusCode, Uri};
use percent_encoding::percent_decode;

type Query = BTreeMap<Vec<u8>, Vec<Vec<u8>>>;

fn query(uri: &Uri) -> Result<Query, &'static str> {
    let parse = |text: &str| {
        let bytes = text.as_bytes();
        for (index, &byte) in bytes.iter().enumerate() {
            if byte == b'%'
                && !bytes
                    .get(index + 1..index + 3)
                    .is_some_and(|chars| chars.iter().all(u8::is_ascii_hexdigit))
            {
                return Err("invalid query escape");
            }
        }
        Ok(percent_decode(text.replace('+', " ").as_bytes()).collect::<Vec<_>>())
    };
    let mut values = Query::new();
    for pair in uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
    {
        if pair.contains(';') {
            return Err("invalid query separator");
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        values.entry(parse(key)?).or_default().push(parse(value)?);
    }
    Ok(values)
}

fn parse_uri(value: &str) -> Option<Uri> {
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let uri: Uri = value.parse().ok()?;
    let authority = uri.authority()?;
    (!authority.host().is_empty() && !authority.as_str().contains('@')).then_some(uri)
}

fn loopback(uri: &Uri) -> Option<(&str, u16)> {
    let host = uri.host()?;
    let port = uri.port_u16().filter(|&port| port != 0)?;
    (uri.scheme_str() == Some("http") && matches!(host, "127.0.0.1" | "localhost" | "[::1]"))
        .then_some((host, port))
}

pub(crate) fn authorization_url(value: &str) -> bool {
    parse_uri(value).is_some_and(|uri| {
        uri.scheme_str() == Some("https") || (!value.contains('#') && loopback(&uri).is_some())
    })
}

fn one<'a>(query: &'a Query, key: &[u8]) -> Option<&'a [u8]> {
    match query.get(key)?.as_slice() {
        [value] if !value.is_empty() => Some(value),
        _ => None,
    }
}

fn callback_uri(authorization: &str, callback: &str) -> Result<Uri, &'static str> {
    let auth = parse_uri(authorization).ok_or("authorization URL is invalid")?;
    let auth = query(&auth).map_err(
        |_| "authorization URL does not support a pasted callback; complete it through the browser",
    )?;
    let (Some(redirect), Some(state)) = (one(&auth, b"redirect_uri"), one(&auth, b"state")) else {
        return Err(
            "authorization URL does not support a pasted callback; complete it through the browser",
        );
    };
    let expected = std::str::from_utf8(redirect)
        .ok()
        .filter(|value| !value.contains('#'))
        .and_then(parse_uri)
        .filter(|uri| loopback(uri).is_some())
        .ok_or("this login uses an external callback; complete it through the browser")?;
    let callback = callback.trim();
    let actual = parse_uri(callback).filter(|actual| {
        !callback.contains('#') && loopback(actual).is_some()
            && actual.authority().zip(expected.authority()).is_some_and(|(a, b)| a.as_str() == b.as_str())
            && actual.path() == expected.path()
    }).ok_or("callback does not match this login's listener and path; paste the full URL from the current login")?;
    let actual_query = query(&actual).map_err(
        |_| "callback belongs to a different or expired login; use the current authorization URL",
    )?;
    if one(&actual_query, b"state") != Some(state) {
        return Err(
            "callback belongs to a different or expired login; use the current authorization URL",
        );
    }
    let expected_query = query(&expected).map_err(|_| "configured callback query is invalid")?;
    for (key, values) in &expected_query {
        if actual_query.get(key) != Some(values) {
            return Err("callback does not match the configured query");
        }
    }
    let duplicates = [b"code".as_slice(), b"error"]
        .iter()
        .any(|&key| actual_query.get(key).is_some_and(|values| values.len() > 1));
    if duplicates || one(&actual_query, b"code").is_some() == one(&actual_query, b"error").is_some()
    {
        return Err("callback is missing the OAuth result; paste the full URL");
    }
    Ok(actual)
}

/// Send the exact path and query to Codex's own loopback listener. A direct
/// connection neither consults ambient proxies nor follows redirects.
pub(crate) fn relay(
    authorization: &str,
    callback: &str,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<(), String> {
    let uri = callback_uri(authorization, callback)?;
    let (host, port) = loopback(&uri).expect("validated loopback callback");
    let deadline = deadline.min(Instant::now() + Duration::from_secs(10));
    let unavailable = "could not reach this login's callback listener; it may have expired";
    let ipv4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let ipv6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
    let ips = match host {
        "127.0.0.1" => &[ipv4][..],
        "[::1]" => &[ipv6][..],
        _ => &[ipv4, ipv6][..],
    };
    let mut stream = None;
    for &ip in ips {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if cancel.is_cancelled() || remaining.is_zero() {
            return Err(unavailable.into());
        }
        if let Ok(connected) = TcpStream::connect_timeout(
            &SocketAddr::new(ip, port),
            remaining.min(Duration::from_millis(100)),
        ) {
            stream = Some(connected);
            break;
        }
    }
    let mut stream = stream.ok_or(unavailable)?;
    let io_wait = Some(Duration::from_millis(20));
    stream.set_read_timeout(io_wait).map_err(|_| unavailable)?;
    stream.set_write_timeout(io_wait).map_err(|_| unavailable)?;
    let target = uri
        .path_and_query()
        .map_or_else(|| "/".to_owned(), ToString::to_string);
    let authority = uri.authority().expect("validated loopback authority");
    let request =
        format!("GET {target} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    let mut bytes = request.as_bytes();
    while !bytes.is_empty() {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(unavailable.into());
        }
        match stream.write(bytes) {
            Ok(0) => return Err(unavailable.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(err) if pending(&err) => {}
            Err(_) => return Err(unavailable.into()),
        }
    }
    let mut response = Vec::new();
    let mut chunk = [0; 4096];
    let status = loop {
        if cancel.is_cancelled() || Instant::now() >= deadline || response.len() >= 16 * 1024 {
            return Err(unavailable.into());
        }
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut parsed = httparse::Response::new(&mut headers);
        match parsed.parse(&response) {
            Ok(httparse::Status::Partial) => {}
            Ok(httparse::Status::Complete(length)) => {
                let code = parsed
                    .code
                    .and_then(|code| StatusCode::from_u16(code).ok())
                    .ok_or(unavailable)?;
                if !code.is_informational() {
                    break code;
                }
                response.drain(..length);
                continue;
            }
            Err(_) => return Err(unavailable.into()),
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err(unavailable.into()),
            Ok(n) => response.extend_from_slice(&chunk[..n]),
            Err(err) if pending(&err) => {}
            Err(_) => return Err(unavailable.into()),
        }
    };
    if status.is_success() || status.is_redirection() {
        Ok(())
    } else {
        Err(format!(
            "Codex callback listener rejected the callback (HTTP {})",
            status.as_u16()
        ))
    }
}

fn pending(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    )
}

#[cfg(test)]
#[path = "tests/callback.rs"]
mod tests;
