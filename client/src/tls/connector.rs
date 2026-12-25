use crate::{
    error::Error,
    http::Version,
    service::{Service, ServiceDyn},
};

use super::TlsStream;

/// Input passed to a TLS [Connector] service.
pub struct TlsConnect<'n> {
    pub hostname: &'n str,
    /// Expected HTTP version; connectors should restrict ALPN to `http/1.1` when `< HTTP_2`.
    pub version: Version,
    pub io: TlsStream,
}

/// Connector for tls connections.
///
/// All connections are passed to tls connector. Non tls connections would be returned
/// with a noop pass through.
pub type Connector =
    Box<dyn for<'n> ServiceDyn<TlsConnect<'n>, Response = (TlsStream, Version), Error = Error> + Send + Sync>;

#[cfg(any(feature = "openssl", feature = "rustls", feature = "rustls-ring-crypto"))]
const H1_ALPN: &[&[u8]] = &[b"http/1.1"];

#[cfg(any(feature = "openssl", feature = "rustls", feature = "rustls-ring-crypto"))]
struct AlpnConfig<T> {
    h1: T,
    alpn: T,
}

#[cfg(any(feature = "openssl", feature = "rustls", feature = "rustls-ring-crypto"))]
impl<T> AlpnConfig<T> {
    fn select(&self, version: Version) -> &T {
        if version < Version::HTTP_2 {
            &self.h1
        } else {
            &self.alpn
        }
    }
}

#[cfg(any(feature = "openssl", feature = "rustls", feature = "rustls-ring-crypto"))]
fn negotiated_version(alpn: Option<&[u8]>) -> Version {
    alpn.map_or(Version::HTTP_11, |proto| {
        if proto.windows(2).any(|w| w == b"h2") {
            Version::HTTP_2
        } else {
            Version::HTTP_11
        }
    })
}

pub(crate) fn nop() -> Connector {
    struct Nop;

    impl<'n> Service<TlsConnect<'n>> for Nop {
        type Response = (TlsStream, Version);
        type Error = Error;

        async fn call(&self, _req: TlsConnect<'n>) -> Result<Self::Response, Self::Error> {
            #[cfg(not(feature = "dangerous"))]
            {
                Err(crate::error::FeatureError::DangerNotEnabled.into())
            }

            #[cfg(feature = "dangerous")]
            {
                Ok((_req.io, _req.version))
            }
        }
    }

    Box::new(Nop)
}

#[cfg(feature = "openssl")]
pub(crate) mod openssl {
    use xitca_http::bytes::BufMut;
    use xitca_tls::openssl_poll::{
        self,
        ssl::{SslConnector, SslMethod},
    };

    use super::*;

    impl<'n> Service<TlsConnect<'n>> for AlpnConfig<SslConnector> {
        type Response = (TlsStream, Version);
        type Error = Error;

        async fn call(&self, req: TlsConnect<'n>) -> Result<Self::Response, Self::Error> {
            let ssl = self.select(req.version).configure()?.into_ssl(req.hostname)?;
            let stream = openssl_poll::TlsStream::connect(ssl, req.io).await?;
            let version = negotiated_version(stream.session().selected_alpn_protocol());
            Ok((Box::new(stream), version))
        }
    }

    fn build_connector(protocols: &[&[u8]]) -> SslConnector {
        let mut alpn = Vec::with_capacity(20);
        for proto in protocols {
            alpn.put_u8(proto.len() as u8);
            alpn.put(*proto);
        }

        let mut ssl = SslConnector::builder(SslMethod::tls()).unwrap();

        ssl.set_alpn_protos(&alpn)
            .unwrap_or_else(|e| panic!("Can not set ALPN protocol: {e:?}"));

        ssl.build()
    }

    pub(crate) fn connect(protocols: &[&[u8]]) -> Connector {
        let h1 = build_connector(H1_ALPN);
        let alpn = if protocols == H1_ALPN {
            h1.clone()
        } else {
            build_connector(protocols)
        };

        Box::new(AlpnConfig { h1, alpn })
    }
}

#[cfg(any(feature = "rustls", feature = "rustls-ring-crypto"))]
pub(crate) mod rustls {
    use std::sync::Arc;

    use webpki_roots::TLS_SERVER_ROOTS;
    use xitca_tls::rustls_poll::{self, ClientConfig, ClientConnection, RootCertStore, pki_types::ServerName};

    use super::*;

    impl<'n> Service<TlsConnect<'n>> for AlpnConfig<Arc<ClientConfig>> {
        type Response = (TlsStream, Version);
        type Error = Error;

        async fn call(&self, req: TlsConnect<'n>) -> Result<Self::Response, Self::Error> {
            let name = ServerName::try_from(req.hostname)
                .map_err(|_| crate::error::RustlsError::InvalidDnsName)?
                .to_owned();

            let conn = ClientConnection::new(self.select(req.version).clone(), name).unwrap();

            let stream = rustls_poll::TlsStream::handshake(req.io, conn)
                .await
                .map_err(crate::error::RustlsError::Io)?;

            let version = negotiated_version(stream.session().alpn_protocol());
            Ok((Box::new(stream), version))
        }
    }

    pub(crate) fn connect(protocols: &[&[u8]]) -> Connector {
        let mut root_certs = RootCertStore::empty();

        root_certs.extend(TLS_SERVER_ROOTS.iter().cloned());

        let mut h1_config = ClientConfig::builder()
            .with_root_certificates(root_certs)
            .with_no_client_auth();
        h1_config.alpn_protocols = vec![b"http/1.1".to_vec()];

        let h1 = Arc::new(h1_config);
        let alpn = if protocols == H1_ALPN {
            h1.clone()
        } else {
            let mut alpn_config = (*h1).clone();
            alpn_config.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
            Arc::new(alpn_config)
        };

        Box::new(AlpnConfig { h1, alpn })
    }
}

#[cfg(all(test, feature = "http1", feature = "http2", feature = "websocket"))]
mod alpn_tests {
    use tokio::net::TcpListener;

    use crate::{Client, Service, TlsConnect, TlsStream, error::Error, http::Version};

    #[cfg(any(feature = "rustls", feature = "rustls-ring-crypto"))]
    async fn capture_client_hello_alpn(listener: &TcpListener) -> Vec<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        use xitca_tls::rustls_poll::server::Acceptor;

        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut acceptor = Acceptor::default();
        let mut buf = [0u8; 4096];
        loop {
            let n = tcp.read(&mut buf).await.unwrap();
            assert!(n > 0);
            acceptor.read_tls(&mut &buf[..n]).unwrap();
            if let Some(accepted) = acceptor.accept().unwrap() {
                return accepted
                    .client_hello()
                    .alpn()
                    .map(|it| it.map(ToOwned::to_owned).collect())
                    .unwrap_or_default();
            }
        }
    }

    #[cfg(any(feature = "rustls", feature = "rustls-ring-crypto"))]
    #[tokio::test]
    async fn rustls_ws_restricts_alpn_to_http11_when_http2_enabled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("wss://localhost:{}/ws", listener.local_addr().unwrap().port());
        let client = Client::builder().rustls().finish();

        let (ws_res, alpn_h1) = tokio::join!(client.ws(&url).send(), capture_client_hello_alpn(&listener));
        assert!(ws_res.is_err());
        assert_eq!(alpn_h1, [b"http/1.1".as_slice()]);

        let (ws2_res, alpn_h2) = tokio::join!(client.ws2(&url).send(), capture_client_hello_alpn(&listener));
        assert!(ws2_res.is_err());
        assert_eq!(alpn_h2, [b"h2".as_slice(), b"http/1.1".as_slice()]);
    }

    #[tokio::test]
    async fn pool_rejects_h2_alpn_for_http1_ws_request() {
        struct BadAlpnConnector;

        impl<'n> Service<TlsConnect<'n>> for BadAlpnConnector {
            type Response = (TlsStream, Version);
            type Error = Error;

            async fn call(&self, req: TlsConnect<'n>) -> Result<Self::Response, Self::Error> {
                assert_eq!(req.version, Version::HTTP_11);
                Ok((req.io, Version::HTTP_2))
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("wss://localhost:{}/ws", listener.local_addr().unwrap().port());
        let client = Client::builder().tls_connector(BadAlpnConnector).finish();

        let (res, _) = tokio::join!(client.ws(&url).send(), listener.accept());
        let err = res.err().unwrap();
        assert!(
            matches!(err, Error::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidData),
            "got {err:?}"
        );
    }
}
