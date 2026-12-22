//! The only network boundary for built-in lyrics. Neither a provider nor
//! the JSON API can supply a URL, an arbitrary header or a request body.
use super::{provider::*, valid_fields};
use reqwest::{
    Client, Method, Request, StatusCode, Url,
    header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, HeaderValue, RETRY_AFTER, USER_AGENT},
};
use rustls::{ClientConfig, RootCertStore, client::WebPkiServerVerifier, crypto::CryptoProvider};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

type Result<T> = std::result::Result<T, ProviderError>;

// Options (and therefore Http) may be shared across workers. Only the
// authorized requests in one lookup may share a connection pool.
tokio::task_local! {
    static CLIENT: OnceLock<Result<Client>>;
}

pub(super) async fn lookup_scope<F: Future>(lookup: F) -> F::Output {
    CLIENT.scope(OnceLock::new(), lookup).await
}

pub(super) struct Http {
    version: &'static str,
}

impl Http {
    pub fn new(version: &'static str) -> Self {
        Self { version }
    }

    async fn fetch(&self, endpoint: Endpoint, cancelled: &AtomicBool) -> Result<Response> {
        check_cancelled(cancelled)?;
        let request = request(&endpoint, self.version)?;
        // The authorized adapter holds its permit for this first poll.
        // prepare() can be interrupted by revocation and must stay inert.
        let client = CLIENT
            .try_with(|slot| slot.get_or_init(build_client).clone())
            .map_err(|_| ProviderError::Rejected)??;
        check_cancelled(cancelled)?;
        let mut response = client.execute(request).await.map_err(classify)?;
        let status = response.status();
        let headers = response.headers();
        if status.is_redirection() && matches!(endpoint, Endpoint::MbArtist(_)) {
            if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Err(ProviderError::Gone);
            }
            let id = headers
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|location| artist_redirect(response.url(), location))
                .ok_or(ProviderError::Gone)?;
            return Ok(Response {
                status: status.as_u16(),
                content_type: String::new(),
                retry_after: None,
                chunks: vec![id.into_bytes()],
            });
        }
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let mut result = Response {
            status: status.as_u16(),
            content_type: content_type.to_owned(),
            retry_after: headers
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            chunks: Vec::new(),
        };
        if needs_body(status, content_type, endpoint.is_image())? {
            let bytes = read_body(&mut response, endpoint.body_limit(), cancelled).await?;
            result.chunks.push(bytes);
        }
        Ok(result)
    }
}

impl Transport for Http {
    fn get<'a>(&'a self, request: Endpoint, cancelled: &'a AtomicBool) -> Reply<'a, Response> {
        Box::pin(self.fetch(request, cancelled))
    }
}

fn roots() -> RootCertStore {
    RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
}

fn verifier(
    roots: RootCertStore,
    provider: Arc<CryptoProvider>,
) -> Result<Arc<WebPkiServerVerifier>> {
    WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
        .build()
        .map_err(|_| ProviderError::Rejected)
}

fn tls_config() -> Result<ClientConfig> {
    // Explicit provider and trust store, independent of process defaults, the
    // platform certificate store and the Android platform verifier's JVM.
    #[expect(
        deprecated,
        reason = "P1 explicitly selects ring, which lacks post-quantum exchange"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = verifier(roots(), provider.clone())?;
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| ProviderError::Rejected)?
        .with_webpki_verifier(verifier)
        .with_no_client_auth())
}

fn build_client() -> Result<Client> {
    Client::builder()
        .tls_backend_preconfigured(tls_config()?)
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(None)
        // hyper-util enables SO_KEEPALIVE if *any* of these are set.
        .tcp_keepalive(None)
        .tcp_keepalive_interval(None)
        .tcp_keepalive_retries(None)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .gzip(true)
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .build()
        .map_err(classify)
}

fn artist_redirect(from: &Url, location: &str) -> Option<String> {
    let url = from.join(location).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some("musicbrainz.org")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let id = url
        .path()
        .strip_prefix("/ws/2/artist/")?
        .trim_end_matches('/');
    super::artist_provider::mbid(id).then(|| id.to_owned())
}

fn request(endpoint: &Endpoint, version: &str) -> Result<Request> {
    use super::artist_provider::mbid;
    let origin = match endpoint {
        Endpoint::MbSearch(_) | Endpoint::MbArtist(_) | Endpoint::MbReleaseGroups { .. } => {
            "https://musicbrainz.org"
        }
        Endpoint::AudioDbMedia(_) => "https://r2.theaudiodb.com",
        Endpoint::AudioDbArtist { .. } => "https://www.theaudiodb.com",
        _ => ORIGIN,
    };
    let mut url = Url::parse(origin).map_err(|_| ProviderError::Rejected)?;
    url.set_path(&endpoint.path());
    match endpoint {
        Endpoint::Get {
            track_name,
            artist_name,
            album_name,
            duration,
        } => {
            if !valid_fields(track_name, artist_name, album_name.as_deref())
                || duration.is_some_and(|s| !(1..=3600).contains(&s))
            {
                return Err(ProviderError::Rejected);
            }
            let mut query = url.query_pairs_mut();
            query
                .append_pair("track_name", track_name)
                .append_pair("artist_name", artist_name);
            if let Some(album) = album_name {
                query.append_pair("album_name", album);
            }
            if let Some(seconds) = duration {
                query.append_pair("duration", &seconds.to_string());
            }
        }
        Endpoint::Search {
            track_name,
            artist_name,
        } => {
            if !super::valid_field(track_name)
                || (!artist_name.is_empty() && !super::valid_field(artist_name))
            {
                return Err(ProviderError::Rejected);
            }
            let mut query = url.query_pairs_mut();
            query.append_pair("track_name", track_name);
            if !artist_name.is_empty() {
                query.append_pair("artist_name", artist_name);
            }
        }
        Endpoint::MbSearch(name) if super::valid_field(name) => {
            let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
            url.query_pairs_mut()
                .append_pair(
                    "query",
                    &format!("artist:\"{escaped}\" OR alias:\"{escaped}\""),
                )
                .append_pair("limit", "100")
                .append_pair("fmt", "json");
        }
        Endpoint::MbArtist(id) if mbid(id) => {
            url.query_pairs_mut()
                .append_pair("inc", "aliases")
                .append_pair("fmt", "json");
        }
        Endpoint::MbReleaseGroups { mbid: id, offset }
            if mbid(id) && matches!(*offset, 0 | 100) =>
        {
            url.query_pairs_mut()
                .append_pair("artist", id)
                .append_pair("limit", "100")
                .append_pair("offset", &offset.to_string())
                .append_pair("fmt", "json");
        }
        Endpoint::AudioDbArtist { mbid: id, key } if mbid(id) && super::valid_api_key(&key.0) => {
            url.set_path(&format!("/api/v1/json/{}/artist-mb.php", key.0));
            url.query_pairs_mut().append_pair("i", id);
        }
        Endpoint::AudioDbMedia(path)
            if super::theaudiodb::allowed_path(path.path())
                && super::theaudiodb::allowed_path(url.path()) => {}
        Endpoint::ById(0) => return Err(ProviderError::Rejected),
        Endpoint::ById(_) => {}
        _ => return Err(ProviderError::Rejected),
    }
    let mut request = Request::new(Method::GET, url);
    let agent = format!("mpmp/{version} (https://github.com/mpmp-music/core) reqwest/0.13.5");
    let headers = request.headers_mut();
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&agent).map_err(|_| ProviderError::Rejected)?,
    );
    headers.insert(
        ACCEPT,
        HeaderValue::from_static(if endpoint.is_image() {
            "image/jpeg, image/png, image/webp"
        } else {
            "application/json"
        }),
    );
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
    Ok(request)
}

fn needs_body(status: StatusCode, content_type: &str, image: bool) -> Result<bool> {
    if status.is_redirection() {
        return Err(ProviderError::Rejected);
    }
    if status != StatusCode::OK {
        return Ok(false);
    }
    if !image && !is_json(content_type) {
        return Err(ProviderError::BadResponse);
    }
    Ok(true)
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(ProviderError::Cancelled)
    } else {
        Ok(())
    }
}

// reqwest yields decoded chunks. Content-Length, if present, can describe
// compressed input and is never the authority for allocation or the limit.
trait DecodedBody {
    async fn next_chunk(&mut self) -> Result<Option<impl AsRef<[u8]>>>;
}

impl DecodedBody for reqwest::Response {
    async fn next_chunk(&mut self) -> Result<Option<impl AsRef<[u8]>>> {
        self.chunk().await.map_err(classify)
    }
}

async fn read_body(
    source: &mut impl DecodedBody,
    limit: usize,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        check_cancelled(cancelled)?;
        let Some(chunk) = source.next_chunk().await? else {
            return Ok(bytes);
        };
        check_cancelled(cancelled)?;
        let chunk = chunk.as_ref();
        if chunk.len() > limit - bytes.len() {
            return Err(ProviderError::TooLarge);
        }
        bytes.extend_from_slice(chunk);
    }
}

// Never retain or format the reqwest error, its source chain or its URL.
fn classify(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else if error.is_decode() {
        ProviderError::BadResponse
    } else if error.is_redirect() || error.is_builder() {
        ProviderError::Rejected
    } else {
        ProviderError::Transport
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{
        CertificateError, Error,
        client::danger::ServerCertVerifier,
        pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject},
    };
    use std::{collections::VecDeque, time::Duration};

    #[test]
    fn only_typed_fields_are_encoded_and_headers_are_fixed() {
        let title = "A & B #?//user@untrusted.invalid/歌";
        let artist = "A + B";
        let endpoint = Endpoint::Get {
            track_name: title.into(),
            artist_name: artist.into(),
            album_name: Some("album&token=1".into()),
            duration: Some(182),
        };
        let r = request(&endpoint, "0.1.0-stage2").unwrap();
        assert_eq!(r.method(), Method::GET);
        assert!(r.body().is_none());
        assert_eq!(r.url().origin().ascii_serialization(), "https://lrclib.net");
        assert_eq!(r.url().username(), "");
        assert!(r.url().password().is_none() && r.url().fragment().is_none());
        assert_eq!(r.url().path(), "/api/get");
        assert_eq!(
            r.url().query_pairs().into_owned().collect::<Vec<_>>(),
            [
                ("track_name".into(), title.into()),
                ("artist_name".into(), artist.into()),
                ("album_name".into(), "album&token=1".into()),
                ("duration".into(), "182".into()),
            ]
        );
        assert_eq!(r.headers().len(), 3);
        assert_eq!(
            r.headers()[USER_AGENT],
            "mpmp/0.1.0-stage2 (https://github.com/mpmp-music/core) reqwest/0.13.5"
        );
        assert_eq!(r.headers()[ACCEPT], "application/json");
        assert_eq!(r.headers()[ACCEPT_ENCODING], "gzip");
        let search = request(
            &Endpoint::Search {
                track_name: "a".into(),
                artist_name: "b".into(),
            },
            "1",
        )
        .unwrap();
        assert_eq!(
            search.url().as_str(),
            "https://lrclib.net/api/search?track_name=a&artist_name=b"
        );
        let title_only = request(
            &Endpoint::Search {
                track_name: "a".into(),
                artist_name: String::new(),
            },
            "1",
        )
        .unwrap();
        assert_eq!(
            title_only.url().as_str(),
            "https://lrclib.net/api/search?track_name=a"
        );
        let by_id = request(&Endpoint::ById(78), "1").unwrap();
        assert_eq!(by_id.url().as_str(), "https://lrclib.net/api/get/78");
        assert!(request(&Endpoint::ById(0), "1").is_err());
        assert!(request(&endpoint, "1\r\nCookie: unwanted").is_err());
    }

    #[test]
    fn artist_network_requests_only_contain_the_public_service_parameters() {
        let id = "12345678-9abc-4def-8123-456789abcdef";
        let cases = [
            (
                Endpoint::MbSearch("AC/DC & \"Friends\"".into()),
                "musicbrainz.org",
                vec!["query", "limit", "fmt"],
            ),
            (
                Endpoint::MbArtist(id.into()),
                "musicbrainz.org",
                vec!["inc", "fmt"],
            ),
            (
                Endpoint::MbReleaseGroups {
                    mbid: id.into(),
                    offset: 100,
                },
                "musicbrainz.org",
                vec!["artist", "limit", "offset", "fmt"],
            ),
        ];
        for (endpoint, host, expected_keys) in cases {
            let req = request(&endpoint, "1").unwrap();
            assert_eq!(req.url().host_str(), Some(host));
            assert_eq!(req.url().scheme(), "https");
            assert!(req.body().is_none());
            assert_eq!(req.headers().len(), 3);
            assert_eq!(
                req.url()
                    .query_pairs()
                    .map(|(key, _)| key.into_owned())
                    .collect::<Vec<_>>(),
                expected_keys
            );
        }
        let details = request(&Endpoint::MbArtist(id.into()), "1").unwrap();
        assert_eq!(details.url().query(), Some("inc=aliases&fmt=json"));
        let query = request(&Endpoint::MbSearch("AC/DC & \"Friends\"".into()), "1").unwrap();
        assert_eq!(
            query.url().query_pairs().next().unwrap().1,
            r#"artist:"AC/DC & \"Friends\"" OR alias:"AC/DC & \"Friends\"""#
        );
        assert!(
            request(
                &Endpoint::MbReleaseGroups {
                    mbid: id.into(),
                    offset: 200
                },
                "1"
            )
            .is_err()
        );
    }

    #[test]
    fn audiodb_request_only_sends_the_validated_mbid_and_credential_to_the_api() {
        let id = "12345678-9abc-4def-8123-456789abcdef";
        let invented = "fixture_7s0Bb";
        let endpoint = Endpoint::AudioDbArtist {
            mbid: id.into(),
            key: crate::contract::MetadataApiKey(invented.into()),
        };
        let request = request(&endpoint, "test").unwrap();
        assert_eq!(request.url().host_str(), Some("www.theaudiodb.com"));
        assert_eq!(
            request.url().path(),
            format!("/api/v1/json/{invented}/artist-mb.php")
        );
        assert_eq!(request.url().query(), Some(format!("i={id}").as_str()));
        assert!(!endpoint.path().contains(invented));

        let media = super::super::provider::MediaPath {
            path: "/images/media/artist/thumb/invented.jpg/medium".into(),
        };
        let req = super::request(&Endpoint::AudioDbMedia(media.clone()), "test").unwrap();
        assert_eq!(req.url().host_str(), Some("r2.theaudiodb.com"));
        assert!(req.url().query().is_none());
        assert!(!req.url().as_str().contains(invented));
    }

    #[test]
    fn merged_artist_redirects_are_confined_to_https_artist_details() {
        let base = Url::parse(
            "https://musicbrainz.org/ws/2/artist/12345678-9abc-4def-8123-456789abcdef?fmt=json",
        )
        .unwrap();
        let other = "f2345678-9abc-4def-8123-456789abcdef";
        assert_eq!(
            artist_redirect(&base, &format!("/ws/2/artist/{other}?fmt=json")).as_deref(),
            Some(other)
        );
        for url in [
            format!("https://example.org/ws/2/artist/{other}"),
            format!("http://musicbrainz.org/ws/2/artist/{other}"),
            format!("/ws/2/release-group/{other}"),
            format!("/ws/2/artist/{other}/relationships"),
            format!("/ws/2/artist/{other}#fragment"),
        ] {
            assert!(artist_redirect(&base, &url).is_none());
        }
    }

    #[test]
    fn refuses_redirects_and_ignores_error_bodies() {
        for code in 300..=399 {
            assert_eq!(
                needs_body(
                    StatusCode::from_u16(code).unwrap(),
                    "application/json",
                    false
                ),
                Err(ProviderError::Rejected)
            );
        }
        assert_eq!(
            needs_body(StatusCode::TOO_MANY_REQUESTS, "text/html", false),
            Ok(false)
        );
        assert_eq!(
            needs_body(StatusCode::OK, "application/octet-stream", true),
            Ok(true)
        );
        assert_eq!(
            needs_body(StatusCode::OK, "text/html", false),
            Err(ProviderError::BadResponse)
        );
        assert_eq!(
            needs_body(StatusCode::OK, "Application/JSON; charset=utf-8", false),
            Ok(true)
        );
    }

    #[tokio::test]
    async fn client_is_lazy_and_errors_drop_the_entire_url() {
        let http = Http::new("0.1.0");
        assert!(matches!(
            http.get(Endpoint::ById(1), &AtomicBool::new(false)).await,
            Err(ProviderError::Rejected)
        ));
        lookup_scope(async {
            http.prepare().unwrap();
            assert!(CLIENT.with(|slot| slot.get().is_none()));
            let cancelled = AtomicBool::new(true);
            assert!(matches!(
                http.get(Endpoint::ById(1), &cancelled).await,
                Err(ProviderError::Cancelled)
            ));
            assert!(CLIENT.with(|slot| slot.get().is_none()));
            CLIENT.with(|slot| slot.set(build_client()).unwrap());
        })
        .await;
        lookup_scope(async {
            assert!(CLIENT.with(|slot| slot.get().is_none()));
        })
        .await;
        // Construct the actual client to check that reqwest recognized our
        // preconfigured rustls type. Never send a request.
        let client = build_client().unwrap();
        let err = client
            .get("invalid URL")
            .build()
            .unwrap_err()
            .with_url(Url::parse("https://lrclib.net/api/get?track_name=private").unwrap());
        assert_eq!(format!("{:?}", classify(err)), "Rejected");
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(3));
        assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(10));
    }

    struct Stream(VecDeque<Vec<u8>>);
    impl DecodedBody for Stream {
        async fn next_chunk(&mut self) -> Result<Option<impl AsRef<[u8]>>> {
            Ok(self.0.pop_front())
        }
    }

    #[tokio::test]
    async fn decoded_stream_stops_at_limit_without_content_length() {
        let cancelled = AtomicBool::new(false);
        for (endpoint, limit) in [
            (Endpoint::ById(1), 2 << 20),
            (
                Endpoint::Search {
                    track_name: "a".into(),
                    artist_name: "b".into(),
                },
                8 << 20,
            ),
        ] {
            assert_eq!(endpoint.body_limit(), limit);
            let mut chunks = Stream(VecDeque::from([vec![0; limit - 1], vec![1]]));
            assert_eq!(
                read_body(&mut chunks, limit, &cancelled)
                    .await
                    .unwrap()
                    .len(),
                limit
            );
            let mut chunks = Stream(VecDeque::from([vec![0; limit], vec![1], vec![2]]));
            assert_eq!(
                read_body(&mut chunks, limit, &cancelled).await,
                Err(ProviderError::TooLarge)
            );
            assert_eq!(chunks.0.len(), 1);
            let cancelled = AtomicBool::new(true);
            assert_eq!(
                read_body(&mut chunks, limit, &cancelled).await,
                Err(ProviderError::Cancelled)
            );
            assert_eq!(chunks.0.len(), 1);
        }
    }

    #[test]
    fn only_bundled_roots_are_trusted_and_hostname_is_checked() {
        let config = tls_config().unwrap();
        let provider = config.crypto_provider();
        let store = roots();
        assert_eq!(store.roots, webpki_roots::TLS_SERVER_ROOTS);
        assert!(!store.is_empty());
        let chain = include_bytes!("../../../../test-data/metadata/tls-test-chain.pem");
        let mut certs = CertificateDer::pem_slice_iter(chain);
        let leaf = certs.next().unwrap().unwrap();
        let ca = certs.next().unwrap().unwrap();
        let now = UnixTime::since_unix_epoch(Duration::from_secs(1_893_456_000)); // 2030-01-01
        let name = ServerName::try_from("music.invalid").unwrap();
        let actual = verifier(store, provider.clone()).unwrap();
        assert!(matches!(
            actual.verify_server_cert(&leaf, &[], &name, &[], now),
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
        ));
        // Use the same verifier with just the fixture CA to distinguish
        // hostname rejection from a broken certificate fixture.
        let mut test_store = RootCertStore::empty();
        test_store.add(ca).unwrap();
        let test = verifier(test_store, provider.clone()).unwrap();
        test.verify_server_cert(&leaf, &[], &name, &[], now)
            .unwrap();
        let wrong = ServerName::try_from("lrclib.net").unwrap();
        assert!(matches!(
            test.verify_server_cert(&leaf, &[], &wrong, &[], now),
            Err(Error::InvalidCertificate(
                CertificateError::NotValidForNameContext { .. }
            ))
        ));
    }
}
