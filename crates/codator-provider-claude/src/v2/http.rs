use std::fmt;
use std::io::{self, Read};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use codator_core::cancel::Cancel;
use serde_json::Value;
use ureq::tls::{RootCerts, TlsConfig};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};
use ureq::{Agent, Body, Error};

use super::{Http, HttpError, HttpResponse, UreqHttp};
use crate::usage::MAX_FRAME;

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

// This connector sits outside TCP and TLS, at the HTTP write boundary. A failed
// connect is known unsent. Once a write starts, partial transmission is possible
// even when the underlying transport returns an error.
#[derive(Clone, Debug)]
struct TrackSend {
    started: Arc<AtomicBool>,
    cancel: Cancel,
    deadline: Instant,
    finish_after_send: bool,
}

impl TrackSend {
    fn check(&self) -> Result<(), HttpError> {
        if self.cancel.is_cancelled()
            && !(self.finish_after_send && self.started.load(Ordering::Relaxed))
        {
            Err(HttpError::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(HttpError::Timeout)
        } else {
            Ok(())
        }
    }

    fn failure(&self, error: Error) -> HttpError {
        if self.started.load(Ordering::Relaxed) {
            HttpError::LostAfterSend
        } else if let Err(stopped) = self.check() {
            stopped
        } else if matches!(error, Error::Timeout(_)) {
            HttpError::Timeout
        } else {
            HttpError::BeforeSend
        }
    }
}

impl Connector<Box<dyn Transport>> for TrackSend {
    type Out = TrackedTransport;

    fn connect(
        &self,
        _: &ConnectionDetails<'_>,
        inner: Option<Box<dyn Transport>>,
    ) -> Result<Option<Self::Out>, Error> {
        Ok(inner.map(|inner| TrackedTransport {
            inner,
            phase: self.clone(),
        }))
    }
}

#[derive(Debug)]
struct TrackedTransport {
    inner: Box<dyn Transport>,
    phase: TrackSend,
}

impl Transport for TrackedTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.phase
            .check()
            .map_err(|_| io::Error::other("Claude HTTP request stopped"))?;
        self.phase.started.store(true, Ordering::Relaxed);
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.phase
            .check()
            .map_err(|_| io::Error::other("Claude HTTP request stopped"))?;
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

// The Phase 2 transport explicitly requires ring.
#[allow(deprecated)]
fn tls_config() -> TlsConfig {
    TlsConfig::builder()
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build()
}

fn request(
    deadline: Instant,
    cancel: &Cancel,
    finish_after_send: bool,
    send: impl FnOnce(&Agent) -> Result<ureq::http::Response<Body>, Error>,
) -> Result<HttpResponse, HttpError> {
    let phase = TrackSend {
        started: Arc::default(),
        cancel: cancel.clone(),
        deadline,
        finish_after_send,
    };
    phase.check()?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let config = Agent::config_builder()
        .timeout_global(Some(remaining))
        .timeout_resolve(Some(remaining))
        .timeout_connect(Some(remaining))
        .timeout_recv_body(Some(remaining))
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(None)
        .tls_config(tls_config())
        .build();
    let agent = Agent::with_parts(
        config,
        DefaultConnector::new().chain(phase.clone()),
        DefaultResolver::default(),
    );
    let response = send(&agent).map_err(|err| phase.failure(err))?;
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take((MAX_FRAME + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| HttpError::LostAfterSend)?;
    if body.len() > MAX_FRAME {
        return Err(HttpError::LostAfterSend);
    }
    Ok(HttpResponse {
        status,
        retry_after,
        body,
    })
}

impl Http for UreqHttp {
    fn get(
        &self,
        url: &str,
        bearer: &str,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<HttpResponse, HttpError> {
        let mut authorization = ureq::http::HeaderValue::try_from(format!("Bearer {bearer}"))
            .map_err(|_| HttpError::BeforeSend)?;
        authorization.set_sensitive(true);
        request(deadline, cancel, false, |agent| {
            agent
                .get(url)
                .header("authorization", authorization)
                .header("anthropic-beta", "oauth-2025-04-20")
                .call()
        })
    }

    fn post_form_json(
        &self,
        url: &str,
        body: &Value,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<HttpResponse, HttpError> {
        let body = serde_json::to_vec(body).map_err(|_| HttpError::BeforeSend)?;
        request(deadline, cancel, true, |agent| {
            agent
                .post(url)
                .header("content-type", "application/json")
                .send(&body[..])
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    fn loopback(
        response: impl FnOnce(TcpStream) + Send + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/fixture", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                match listener.accept() {
                    Ok((socket, _)) => {
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        socket
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        return response(socket);
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < until =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("loopback request did not arrive: {error}"),
                }
            }
        });
        (url, server)
    }

    fn read_request(socket: &mut TcpStream) -> (String, Vec<u8>) {
        let mut reader = BufReader::new(socket);
        let mut head = String::new();
        loop {
            let read = reader.read_line(&mut head).unwrap();
            assert!(read > 0);
            if head.ends_with("\r\n\r\n") {
                break;
            }
        }
        let length = head.lines().find_map(|line| {
            let (field, value) = line.split_once(':')?;
            field
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        });
        let mut body = vec![0; length.unwrap_or_default()];
        reader.read_exact(&mut body).unwrap();
        (head.to_ascii_lowercase(), body)
    }

    #[test]
    fn http_get_has_wire_headers_and_redacted_debug() {
        let (url, server) = loopback(|mut socket| {
            let (head, _) = read_request(&mut socket);
            assert!(head.starts_with("get /fixture http/1.1\r\n"));
            assert!(head.contains("\r\nauthorization: bearer fixture-private"));
            assert!(head.contains("\r\nanthropic-beta: oauth-2025-04-20"));
            assert!(!head.contains("gzip"));
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 25\r\ncontent-length: 15\r\n\r\nfixture-private").unwrap();
        });
        let response = UreqHttp
            .get(
                &url,
                "fixture-private",
                Instant::now() + Duration::from_secs(3),
                &Cancel::new(),
            )
            .unwrap();
        server.join().unwrap();
        assert_eq!(response.status, 429);
        assert_eq!(response.retry_after.as_deref(), Some("25"));
        assert!(!format!("{response:?}").contains("fixture-private"));
    }

    #[test]
    fn http_post_classifies_lost_response_and_known_unsent() {
        let cancel = Cancel::new();
        let remote_cancel = cancel.clone();
        let (url, server) = loopback(move |mut socket| {
            let (head, body) = read_request(&mut socket);
            assert!(head.starts_with("post /fixture http/1.1\r\n"));
            assert!(head.contains("\r\ncontent-type: application/json"));
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["refresh_token"],
                "fixture-rt"
            );
            remote_cancel.cancel();
        });
        let request = serde_json::json!({"refresh_token":"fixture-rt"});
        let deadline = Instant::now() + Duration::from_secs(3);
        assert_eq!(
            UreqHttp.post_form_json(&url, &request, deadline, &cancel),
            Err(HttpError::LostAfterSend)
        );
        server.join().unwrap();
        assert_eq!(
            UreqHttp.post_form_json(&url, &request, deadline, &cancel),
            Err(HttpError::Cancelled)
        );
        assert_eq!(
            UreqHttp.post_form_json("not an absolute URL", &request, deadline, &Cancel::new()),
            Err(HttpError::BeforeSend)
        );
        assert_eq!(
            UreqHttp.post_form_json(&url, &request, Instant::now(), &Cancel::new()),
            Err(HttpError::Timeout)
        );
    }

    #[test]
    fn cancelled_body_read_returns_an_error_read_to_end_will_not_retry() {
        let cancel = Cancel::new();
        cancel.cancel();
        let phase = TrackSend {
            started: Arc::new(AtomicBool::new(true)),
            cancel,
            deadline: Instant::now() + Duration::from_secs(3),
            finish_after_send: false,
        };
        let mut transport = TrackedTransport {
            inner: Box::new(()),
            phase,
        };
        let error = transport.await_input(NextTimeout::default()).unwrap_err();
        assert_eq!(error.into_io().kind(), io::ErrorKind::Other);
    }

    #[test]
    fn refresh_response_after_cancel_is_installed() {
        use crate::tests::{account, now, tempdir, wait_for_account_lock, write};
        use crate::v2::{Endpoints, Policy, prepare_launch};
        use codator_core::state::{AuthStatus, Loaded, StateIo};

        let root = tempdir();
        let (store, account) = account(root.path());
        let credentials = account.native_dir.join(".credentials.json");
        let expires_at = crate::timestamp::unix_millis(now() + Duration::from_secs(10));
        write(
            &credentials,
            serde_json::json!({"claudeAiOauth":{
                "accessToken":"old-access", "refreshToken":"old-refresh", "expiresAt":expires_at
            }})
            .to_string(),
            0o600,
        );
        let cancel = Cancel::new();
        let remote_cancel = cancel.clone();
        let (url, server) = loopback(move |mut socket| {
            let (_, request) = read_request(&mut socket);
            assert_eq!(
                serde_json::from_slice::<Value>(&request).unwrap()["refresh_token"],
                "old-refresh"
            );
            remote_cancel.cancel();
            // The refresh coordinator polls the caller flag while the request is in flight.
            thread::sleep(Duration::from_millis(200));
            let body =
                r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let mut endpoints = Endpoints::production();
        endpoints.token = url;
        let state = store.state_io();
        let _lock = wait_for_account_lock(&store, &account);
        let result = prepare_launch(
            &store,
            &state,
            &account,
            &Policy {
                refresh_enabled: true,
            },
            &UreqHttp,
            &endpoints,
            now(),
            &cancel,
        );
        server.join().unwrap();
        assert!(cancel.is_cancelled());
        result.unwrap();
        let disk: Value = serde_json::from_slice(&std::fs::read(credentials).unwrap()).unwrap();
        assert_eq!(disk["claudeAiOauth"]["refreshToken"], "new-refresh");
        let Loaded::Valid(saved) = state.load(&account).unwrap() else {
            panic!("no auth state")
        };
        let auth = saved.auth.unwrap();
        assert_eq!(auth.status, AuthStatus::Ok);
        assert!(auth.pending_refresh_fp.is_none());
    }

    #[test]
    fn http_caps_responses_at_one_mebibyte() {
        for size in [MAX_FRAME, MAX_FRAME + 1] {
            let (url, server) = loopback(move |mut socket| {
                read_request(&mut socket);
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n").unwrap();
                socket.write_all(&vec![b'x'; size]).unwrap();
            });
            let result = UreqHttp.get(
                &url,
                "fixture",
                Instant::now() + Duration::from_secs(3),
                &Cancel::new(),
            );
            server.join().unwrap();
            if size == MAX_FRAME {
                assert_eq!(result.unwrap().body.len(), MAX_FRAME);
            } else {
                assert_eq!(result, Err(HttpError::LostAfterSend));
            }
        }
    }
}
