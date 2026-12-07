use super::*;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;

#[test]
fn relay_requires_matching_destination_state_and_query_without_following_redirects() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let target = format!("{base}/callback/server?fixed=value");
    let encoded =
        percent_encoding::utf8_percent_encode(&target, percent_encoding::NON_ALPHANUMERIC);
    let auth = format!(
        "https://issuer.example.test/authorize?redirect_uri={encoded}&state=state%2Bwith%26chars"
    );
    assert!(authorization_url(&auth));
    let callback = format!(
        "{target}&state=state%2Bwith%26chars&code=synthetic%2Bcode%26value&iss=https%3A%2F%2Fissuer.example.test%2F"
    );
    let reject = [
        callback.replace("state%2Bwith%26chars", "stale-state"),
        callback.replace("/callback/server", "/callback/another"),
        callback.replace(&base, &format!("http://{}", other.local_addr().unwrap())),
        callback.replace("http://", "https://"),
        callback.replace("fixed=value", "fixed=changed"),
        format!("{callback}&state=duplicate"),
        format!("{callback}&code=extra"),
        format!("{callback}&error=denied"),
        format!("{callback}#fragment"),
        "http://example.test/callback?code=synthetic&state=state".into(),
        callback.replace("%2B", "%zz"),
    ];
    let deadline = Instant::now() + Duration::from_secs(3);
    let cancel = Cancel::new();
    for invalid in reject {
        let error = relay(&auth, &invalid, deadline, &cancel).unwrap_err();
        assert!(!error.contains("synthetic"), "{error}");
    }
    listener.set_nonblocking(true).unwrap();
    assert!(listener.accept().is_err());
    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (mut client, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("missing callback connection: {err}"),
                }
            };
            client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(&mut client);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            assert_eq!(request, format!("GET {} HTTP/1.1\r\n", callback.strip_prefix(&base).unwrap()));
            loop {
                request.clear();
                reader.read_line(&mut request).unwrap();
                if request == "\r\n" || request.is_empty() {
                    break;
                }
            }
            write!(client, "HTTP/1.1 302 Found\r\nLocation: http://{}/?code=synthetic\r\nContent-Length: 0\r\n\r\n", other.local_addr().unwrap()).unwrap();
        });
        relay(&auth, &callback, deadline, &cancel).unwrap();
        server.join().unwrap();
    });
    assert!(other.accept().is_err());
    for bad in [
        "http://localhost:0",
        "http://localhost",
        "http://localhost:70000",
        "http://localhost:80/#x",
        "http://other.example:80/",
        "https://u:pw@issuer.example.test/",
        "https://issuer.example.test/a b",
        "https:///issuer.example.test",
    ] {
        assert!(!authorization_url(bad), "{bad}");
    }
    assert!(authorization_url("http://[::1]:8042/auth"));
    assert!(authorization_url("http://localhost:8042/auth"));
}

#[test]
fn relay_adds_root_path_for_callback_with_a_query_and_no_path() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let redirect = format!("http://{}?fixed=value", listener.local_addr().unwrap());
    let encoded =
        percent_encoding::utf8_percent_encode(&redirect, percent_encoding::NON_ALPHANUMERIC);
    let authorization =
        format!("https://issuer.example.test/authorize?redirect_uri={encoded}&state=current");
    let callback = format!("{redirect}&code=synthetic&state=current");
    let deadline = Instant::now() + Duration::from_secs(3);

    std::thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (mut client, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("missing callback connection: {err}"),
                }
            };
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&mut client);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            client
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            request
        });
        relay(&authorization, &callback, deadline, &Cancel::new()).unwrap();
        assert_eq!(
            server.join().unwrap(),
            "GET /?fixed=value&code=synthetic&state=current HTTP/1.1\r\n"
        );
    });
}
