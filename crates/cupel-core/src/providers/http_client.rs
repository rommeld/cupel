use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};

use reqwest::{Client, ClientBuilder, RequestBuilder, Url};

use crate::error::{InferenceError, Result, with_causes};

pub(crate) const LOCALHOST_ADDRESSES: [IpAddr; 2] = [
    IpAddr::V6(Ipv6Addr::LOCALHOST),
    IpAddr::V4(Ipv4Addr::LOCALHOST),
];

pub(crate) enum Endpoint {
    Https(Url),
    LoopbackHttp(Url),
}

impl Endpoint {
    pub(crate) fn parse(url: &str) -> Result<Self> {
        let url = Url::parse(url).map_err(|error| {
            InferenceError::Config(format!("invalid provider endpoint URL: {error}"))
        })?;
        match (url.scheme(), url.host_str()) {
            ("https", Some(_)) => Ok(Self::Https(url)),
            ("http", Some(host)) if is_loopback(host) => Ok(Self::LoopbackHttp(url)),
            _ => Err(InferenceError::Config(
                "provider endpoint must use HTTPS unless it is on loopback".into(),
            )),
        }
    }

    pub(crate) fn url(&self) -> &Url {
        match self {
            Self::Https(url) | Self::LoopbackHttp(url) => url,
        }
    }
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

type CachedClient = Arc<OnceLock<core::result::Result<Client, String>>>;

#[derive(Clone, Default)]
pub(crate) struct HttpClient {
    https: CachedClient,
    loopback: CachedClient,
}

impl HttpClient {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn post(&self, url: &str) -> Result<RequestBuilder> {
        let (client, url) = match Endpoint::parse(url)? {
            Endpoint::Https(url) => (
                self.https
                    .get_or_init(|| build(Client::builder().https_only(true))),
                url,
            ),
            Endpoint::LoopbackHttp(url) => (
                self.loopback.get_or_init(|| {
                    build(Client::builder().no_proxy().resolve_to_addrs(
                        "localhost",
                        &LOCALHOST_ADDRESSES.map(|address| SocketAddr::new(address, 0)),
                    ))
                }),
                url,
            ),
        };
        let client = client.as_ref().map_err(|error| {
            InferenceError::Config(format!("could not build provider HTTP client: {error}"))
        })?;
        Ok(client.post(url))
    }
}

fn build(builder: ClientBuilder) -> core::result::Result<Client, String> {
    builder
        .connect_timeout(core::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| with_causes(&error))
}
