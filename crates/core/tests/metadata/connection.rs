use super::*;
use mpmp_core::metadata::provider::ProviderError;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

// Exercise the real worker and hyper connection driver on loopback. Keep
// the test client alive even after the job ends so dropping the test fixture
// cannot accidentally close the socket. Production remains HTTPS-only.
struct Loopback {
    address: SocketAddr,
    client: OnceLock<reqwest::Client>,
    timeout: bool,
}

impl Transport for Loopback {
    fn get<'a>(
        &'a self,
        endpoint: Endpoint,
        _: &'a std::sync::atomic::AtomicBool,
    ) -> Reply<'a, Response> {
        Box::pin(async move {
            let client = self.client.get_or_init(|| {
                #[expect(
                    deprecated,
                    reason = "use the same ring provider as the built-in client"
                )]
                let provider = rustls::crypto::ring::default_provider();
                let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(rustls::RootCertStore::from_iter(
                        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                    ))
                    .with_no_client_auth();
                reqwest::Client::builder()
                    .tls_backend_preconfigured(config)
                    .no_proxy()
                    .pool_idle_timeout(None)
                    .build()
                    .unwrap()
            });
            let mut request = client.get(format!("http://{}{}", self.address, endpoint.path()));
            if self.timeout {
                request = request.timeout(Duration::from_secs(2));
            }
            let response = request.send().await.map_err(|e| {
                assert!(e.is_timeout() && self.timeout);
                // Exhaust the fake job budget too, so no retry is scheduled.
                ELAPSED.fetch_add(20_000, Ordering::Relaxed);
                ProviderError::Timeout
            })?;
            Ok(Response {
                status: response.status().as_u16(),
                content_type: "application/json".into(),
                retry_after: None,
                chunks: vec![response.bytes().await.unwrap().to_vec()],
            })
        })
    }
}

fn read_request(peer: &mut BufReader<TcpStream>, path: &str) {
    let mut line = String::new();
    peer.read_line(&mut line).unwrap();
    assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
    loop {
        line.clear();
        assert_ne!(peer.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            return;
        }
    }
}

#[test]
fn lookup_reuses_one_connection_and_closes_it_on_every_exit() {
    enum Ending {
        Success,
        Failure,
        Timeout,
        Cancel,
        Revoke,
        Shutdown,
    }
    use Ending::*;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    for ending in [Success, Failure, Timeout, Cancel, Revoke, Shutdown] {
        let f = Fixture::new();
        let http = Arc::new(Loopback {
            address: listener.local_addr().unwrap(),
            client: OnceLock::new(),
            timeout: matches!(ending, Timeout),
        });
        let c = f.core_with_transport(f.dir.path(), http.clone());
        enable(&c);
        let id = ok(&c, lookup(1, false))["job"].clone();
        let mut accepted = None;
        wait(|| match listener.accept() {
            Ok((socket, _)) => {
                accepted = Some(socket);
                true
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => false,
            Err(e) => panic!("{e}"),
        });
        let socket = accepted.unwrap();
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut peer = BufReader::new(socket);
        read_request(&mut peer, "/api/search");
        match ending {
            Success => {
                peer.get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]")
                    .unwrap();
                read_request(&mut peer, "/api/search");
                let body = format!("[{GET}]");
                write!(
                    peer.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                assert_eq!(finish(&c, &id)["outcome"]["report"]["state"], "ready");
            }
            Failure => {
                peer.get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n?")
                    .unwrap();
                assert_eq!(
                    finish(&c, &id)["outcome"]["error"]["code"],
                    "provider_bad_response"
                );
            }
            Timeout => assert_eq!(
                finish(&c, &id)["outcome"]["error"]["code"],
                "provider_timeout"
            ),
            Cancel => {
                ok(&c, json!({"type":"cancel_metadata","job":id}));
            }
            Revoke => {
                ok(
                    &c,
                    json!({"type":"set_metadata_network","enabled":false,"allow_metered":false}),
                );
            }
            Shutdown => c.shutdown_with_result(Duration::from_secs(3)).unwrap(),
        }
        // No subsequent lookup or runtime poll should be needed to see EOF.
        peer.get_mut()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}
