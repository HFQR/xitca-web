use std::{
    fmt,
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};

use tokio::sync::watch;
use xitca_http::{
    HttpServiceBuilder,
    config::{DEFAULT_HEADER_LIMIT, DEFAULT_READ_BUF_LIMIT, DEFAULT_WRITE_BUF_LIMIT, HttpServiceConfig},
    runtime::{TokioRuntime, TokioTimer},
};
pub use xitca_server::ServerHandle;
use xitca_server::{Builder, net::IntoListener};
use xitca_service::ServiceExt;

use crate::{
    body::{Body, RequestBody},
    bytes::Bytes,
    http::{Request, RequestExt, Response},
    service::{Service, ready::ReadyService},
};

macro_rules! service_builder {
    ($this:ident) => {{
        let rx = $this.cancel_tx.subscribe();
        HttpServiceBuilder::with_config($this.config).with_runtime(TokioRuntime::new().with_timer(
            TokioTimer::new().with_cancel_handler(move || {
                let mut rx = rx.clone();
                async move {
                    let _ = rx.changed().await;
                }
            }),
        ))
    }};
}

/// multi protocol handling http server
pub struct HttpServer<
    S,
    const HEADER_LIMIT: usize = DEFAULT_HEADER_LIMIT,
    const READ_BUF_LIMIT: usize = DEFAULT_READ_BUF_LIMIT,
    const WRITE_BUF_LIMIT: usize = DEFAULT_WRITE_BUF_LIMIT,
> {
    service: Arc<S>,
    builder: Builder,
    enable_io_uring: bool,
    config: HttpServiceConfig<HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT>,
    cancel_tx: watch::Sender<()>,
}

impl<S> HttpServer<S>
where
    S: Send + Sync + 'static,
{
    pub fn serve(service: S) -> Self {
        Self {
            service: Arc::new(service),
            builder: Builder::new(),
            enable_io_uring: false,
            config: HttpServiceConfig::default(),
            cancel_tx: watch::Sender::new(()),
        }
    }
}

impl<S, const HEADER_LIMIT: usize, const READ_BUF_LIMIT: usize, const WRITE_BUF_LIMIT: usize>
    HttpServer<S, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT>
where
    S: Send + Sync + 'static,
{
    /// Set number of threads dedicated to accepting connections.
    ///
    /// Default set to 1.
    ///
    /// # Panics:
    /// When receive 0 as number of server thread.
    pub fn server_threads(mut self, num: usize) -> Self {
        self.builder = self.builder.server_threads(num);
        self
    }

    /// Set number of workers to start.
    ///
    /// Default set to available logical cpu as workers count.
    ///
    /// # Panics:
    /// When received 0 as number of worker thread.
    pub fn worker_threads(mut self, num: usize) -> Self {
        self.builder = self.builder.worker_threads(num);
        self
    }

    /// Set max number of threads for each worker's blocking task thread pool.
    ///
    /// One thread pool is set up **per worker**; not shared across workers.
    pub fn worker_max_blocking_threads(mut self, num: usize) -> Self {
        self.builder = self.builder.worker_max_blocking_threads(num);
        self
    }

    /// Disable signal listening.
    ///
    /// `tokio::signal` is used for listening and it only functions in tokio runtime 1.x.
    /// Disabling it would enable server runs in other async runtimes.
    pub fn disable_signal(mut self) -> Self {
        self.builder = self.builder.disable_signal();
        self
    }

    /// Set how many seconds workers have to finish in-flight requests during graceful shutdown.
    ///
    /// The default is 75 seconds. Set this to 0 to stop without waiting for pending requests.
    pub fn shutdown_timeout(mut self, secs: u64) -> Self {
        self.builder = self.builder.shutdown_timeout(secs);
        self
    }

    pub fn backlog(mut self, num: u32) -> Self {
        self.builder = self.builder.backlog(num);
        self
    }

    /// Disable vectored write even when IO is able to perform it.
    ///
    /// This is beneficial when dealing with small size of response body.
    pub fn disable_vectored_write(mut self) -> Self {
        self.config = self.config.disable_vectored_write();
        self
    }

    /// Change keep alive duration for Http/1 and Http/2 connection.
    ///
    /// Connection kept idle for this duration would be closed.
    pub fn keep_alive_timeout(mut self, dur: Duration) -> Self {
        self.config = self.config.keep_alive_timeout(dur);
        self
    }

    /// Change request timeout for Http/1 connection.
    ///
    /// Connection can not finish it's request for this duration would be closed.
    ///
    /// This timeout is also used in Http/2 connection handshake phrase.
    pub fn request_head_timeout(mut self, dur: Duration) -> Self {
        self.config = self.config.request_head_timeout(dur);
        self
    }

    /// Change tls accept timeout for Http/1 and Http/2 connection.
    ///
    /// Connection can not finish tls handshake for this duration would be closed.
    pub fn tls_accept_timeout(mut self, dur: Duration) -> Self {
        self.config = self.config.tls_accept_timeout(dur);
        self
    }

    /// Enable HTTP/2 cleartext (h2c) with prior knowledge.
    ///
    /// When enabled, the server peeks at the first bytes of each connection to detect whether
    /// the client is speaking HTTP/2 (via the connection preface) or HTTP/1.1, and dispatches
    /// accordingly. This allows a single listener to serve both protocols without TLS-based
    /// ALPN negotiation.
    ///
    /// Typically required for gRPC over plaintext, as most gRPC clients expect HTTP/2.
    pub fn h2c_prior_knowledge(mut self) -> Self {
        self.config = self.config.peek_protocol();
        self
    }

    /// Change max size for request head.
    ///
    /// Request has a bigger head than it would be reject with error.
    /// Request body has a bigger continuous read would be force to yield.
    ///
    /// Default to 1mb.
    pub fn max_read_buf_size<const READ_BUF_LIMIT_2: usize>(
        self,
    ) -> HttpServer<S, HEADER_LIMIT, READ_BUF_LIMIT_2, WRITE_BUF_LIMIT> {
        self.mutate_const_generic::<HEADER_LIMIT, READ_BUF_LIMIT_2, WRITE_BUF_LIMIT>()
    }

    /// Change max size for write buffer size.
    ///
    /// When write buffer hit limit it would force a drain write to Io stream until it's empty
    /// (or connection closed by error or remote peer).
    ///
    /// Default to 408kb.
    pub fn max_write_buf_size<const WRITE_BUF_LIMIT_2: usize>(
        self,
    ) -> HttpServer<S, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT_2> {
        self.mutate_const_generic::<HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT_2>()
    }

    /// Change max header fields for one request.
    ///
    /// Default to 64.
    pub fn max_request_headers<const HEADER_LIMIT_2: usize>(
        self,
    ) -> HttpServer<S, HEADER_LIMIT_2, READ_BUF_LIMIT, WRITE_BUF_LIMIT> {
        self.mutate_const_generic::<HEADER_LIMIT_2, READ_BUF_LIMIT, WRITE_BUF_LIMIT>()
    }

    #[doc(hidden)]
    pub fn on_worker_start<FS, Fut>(mut self, on_start: FS) -> Self
    where
        FS: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future + Send + 'static,
    {
        self.builder = self.builder.on_worker_start(on_start);
        self
    }

    #[cfg(feature = "io-uring")]
    pub fn enable_io_uring(mut self) -> Self {
        self.enable_io_uring = true;
        self
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn bind<A, ResB>(mut self, addr: A) -> std::io::Result<Self>
    where
        A: std::net::ToSocketAddrs,
        S: Service + 'static,
        S::Response: ReadyService + Service<Request<RequestExt<RequestBody>>, Response = Response<ResB>> + 'static,
        S::Error: fmt::Debug,
        <S::Response as Service<Request<RequestExt<RequestBody>>>>::Error: fmt::Debug,
        ResB: Body<Data = Bytes> + 'static,
        ResB::Error: fmt::Debug + 'static,
    {
        let http = service_builder!(self);
        let service = self.service.clone();
        let name = "xitca-web";

        self.builder = if self.enable_io_uring {
            #[cfg(feature = "io-uring")]
            {
                self.builder.bind(name, addr, service.enclosed(http.io_uring()))?
            }

            #[cfg(not(feature = "io-uring"))]
            unreachable!()
        } else {
            self.builder.bind(name, addr, service.enclosed(http))?
        };

        Ok(self)
    }

    pub fn listen<ResB, L>(mut self, listener: L) -> std::io::Result<Self>
    where
        S: Service + 'static,
        S::Response: ReadyService + Service<Request<RequestExt<RequestBody>>, Response = Response<ResB>> + 'static,
        S::Error: fmt::Debug,
        <S::Response as Service<Request<RequestExt<RequestBody>>>>::Error: fmt::Debug,
        ResB: Body<Data = Bytes> + 'static,
        ResB::Error: fmt::Debug + 'static,
        L: IntoListener + 'static,
    {
        let http = service_builder!(self);
        let service = self.service.clone();
        let name = "xitca-web";

        self.builder = if self.enable_io_uring {
            #[cfg(feature = "io-uring")]
            {
                self.builder.listen(name, listener, service.enclosed(http.io_uring()))
            }

            #[cfg(not(feature = "io-uring"))]
            unreachable!()
        } else {
            self.builder.listen(name, listener, service.enclosed(http))
        };

        Ok(self)
    }

    #[cfg(feature = "openssl")]
    pub fn bind_openssl<A: std::net::ToSocketAddrs, ResB>(
        mut self,
        addr: A,
        mut builder: xitca_tls::openssl::ssl::SslAcceptorBuilder,
    ) -> std::io::Result<Self>
    where
        S: Service + 'static,
        S::Response: ReadyService + Service<Request<RequestExt<RequestBody>>, Response = Response<ResB>> + 'static,
        S::Error: fmt::Debug,
        <S::Response as Service<Request<RequestExt<RequestBody>>>>::Error: fmt::Debug,
        ResB: Body<Data = Bytes> + 'static,
        ResB::Error: fmt::Debug + 'static,
    {
        const H11: &[u8] = b"\x08http/1.1";

        const H2: &[u8] = b"\x02h2";

        builder.set_alpn_select_callback(|_, protocols| {
            if protocols.windows(3).any(|window| window == H2) {
                #[cfg(feature = "http2")]
                {
                    Ok(b"h2")
                }
                #[cfg(not(feature = "http2"))]
                Err(xitca_tls::openssl::ssl::AlpnError::ALERT_FATAL)
            } else if protocols.windows(9).any(|window| window == H11) {
                Ok(b"http/1.1")
            } else {
                Err(xitca_tls::openssl::ssl::AlpnError::NOACK)
            }
        });

        #[cfg(not(feature = "http2"))]
        let protos = H11.to_vec();

        #[cfg(feature = "http2")]
        let protos = H11.iter().chain(H2).cloned().collect::<Vec<_>>();

        builder.set_alpn_protos(&protos)?;

        let acceptor = builder.build();
        let name = "xitca-web-openssl";
        let http = service_builder!(self).openssl(acceptor);
        let service = self.service.clone();

        self.builder = if self.enable_io_uring {
            #[cfg(feature = "io-uring")]
            {
                self.builder.bind(name, addr, service.enclosed(http.io_uring()))?
            }

            #[cfg(not(feature = "io-uring"))]
            unreachable!()
        } else {
            self.builder.bind(name, addr, service.enclosed(http))?
        };

        Ok(self)
    }

    #[cfg(feature = "rustls")]
    pub fn bind_rustls<A: std::net::ToSocketAddrs, ResB>(
        mut self,
        addr: A,
        #[cfg_attr(not(all(feature = "http1", feature = "http2")), allow(unused_mut))]
        mut config: xitca_tls::rustls::ServerConfig,
    ) -> std::io::Result<Self>
    where
        S: Service + 'static,
        S::Response: ReadyService + Service<Request<RequestExt<RequestBody>>, Response = Response<ResB>> + 'static,
        S::Error: fmt::Debug,
        <S::Response as Service<Request<RequestExt<RequestBody>>>>::Error: fmt::Debug,
        ResB: Body<Data = Bytes> + 'static,
        ResB::Error: fmt::Debug + 'static,
    {
        #[cfg(feature = "http2")]
        config.alpn_protocols.push("h2".into());

        #[cfg(feature = "http1")]
        config.alpn_protocols.push("http/1.1".into());

        let config = std::sync::Arc::new(config);
        let http = service_builder!(self).rustls(config);
        let service = self.service.clone();
        let name = "xitca-web-rustls";

        self.builder = if self.enable_io_uring {
            #[cfg(feature = "io-uring")]
            {
                self.builder.bind(name, addr, service.enclosed(http.io_uring()))?
            }

            #[cfg(not(feature = "io-uring"))]
            unreachable!()
        } else {
            self.builder.bind(name, addr, service.enclosed(http))?
        };

        Ok(self)
    }

    #[cfg(unix)]
    pub fn bind_unix<P: AsRef<std::path::Path>, ResB>(mut self, path: P) -> std::io::Result<Self>
    where
        S: Service + 'static,
        S::Response: ReadyService + Service<Request<RequestExt<RequestBody>>, Response = Response<ResB>> + 'static,
        S::Error: fmt::Debug,
        <S::Response as Service<Request<RequestExt<RequestBody>>>>::Error: fmt::Debug,
        ResB: Body<Data = Bytes> + 'static,
        ResB::Error: fmt::Debug + 'static,
    {
        let http = service_builder!(self);
        let name = "xitca-web";
        let service = self.service.clone();
        self.builder = if self.enable_io_uring {
            #[cfg(feature = "io-uring")]
            {
                self.builder.bind_unix(name, path, service.enclosed(http.io_uring()))?
            }

            #[cfg(not(feature = "io-uring"))]
            unreachable!()
        } else {
            self.builder.bind_unix(name, path, service.enclosed(http))?
        };

        Ok(self)
    }

    #[cfg(feature = "http3")]
    pub fn bind_h3<A: std::net::ToSocketAddrs, ResB>(
        mut self,
        addr: A,
        config: xitca_io::net::QuicConfig,
    ) -> std::io::Result<Self>
    where
        S: Service + 'static,
        S::Response: ReadyService + Service<Request<RequestExt<RequestBody>>, Response = Response<ResB>> + 'static,
        S::Error: fmt::Debug,
        <S::Response as Service<Request<RequestExt<RequestBody>>>>::Error: fmt::Debug,
        ResB: Body<Data = Bytes> + 'static,
        ResB::Error: fmt::Debug + 'static,
    {
        let service = self.service.clone().enclosed(service_builder!(self));

        self.builder = self.builder.bind_h3("xitca-web", addr, config, service)?;
        Ok(self)
    }

    pub fn run(self) -> ServerFuture {
        ServerFuture {
            server: self.builder.build().run_to_shutdown(),
            cancel_tx: self.cancel_tx,
        }
    }

    fn mutate_const_generic<const HEADER_LIMIT2: usize, const READ_BUF_LIMIT2: usize, const WRITE_BUF_LIMIT2: usize>(
        self,
    ) -> HttpServer<S, HEADER_LIMIT2, READ_BUF_LIMIT2, WRITE_BUF_LIMIT2> {
        HttpServer {
            service: self.service,
            enable_io_uring: self.enable_io_uring,
            builder: self.builder,
            config: self
                .config
                .mutate_const_generic::<HEADER_LIMIT2, READ_BUF_LIMIT2, WRITE_BUF_LIMIT2>(),
            cancel_tx: self.cancel_tx,
        }
    }
}

#[must_use = "ServerFuture must be .await/ spawn as task / consumed with ServerFuture::wait."]
pub struct ServerFuture {
    server: xitca_server::ServerRunFuture,
    cancel_tx: watch::Sender<()>,
}

impl ServerFuture {
    pub fn handle(&mut self) -> io::Result<ServerHandle> {
        self.server.handle()
    }

    pub fn wait(self) -> io::Result<()> {
        let shutdown = self.server.wait()?;
        self.cancel_tx.send_replace(());
        shutdown.shutdown();
        Ok(())
    }
}

impl Future for ServerFuture {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let shutdown = ready!(Pin::new(&mut this.server).poll(cx))?;
        this.cancel_tx.send_replace(());
        shutdown.shutdown();
        Poll::Ready(Ok(()))
    }
}

#[cfg(all(test, feature = "http1", not(target_family = "wasm")))]
mod test {
    use std::{
        future::pending,
        io::{self, Read, Write},
        net::{TcpListener, TcpStream},
        sync::{Arc, Mutex, mpsc},
        thread,
        time::{Duration, Instant},
    };

    use tokio::sync::oneshot;

    use crate::{App, handler::handler_service, route::get};

    #[test]
    fn shutdown_timeout_limits_graceful_stop_with_pending_request() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let (tx, rx) = mpsc::channel();
        let handler = handler_service(move || {
            tx.send(()).unwrap();
            pending::<&'static str>()
        });
        let mut server = App::new()
            .at("/", get(handler))
            .serve()
            .disable_signal()
            .worker_threads(1)
            .max_request_headers::<16>()
            .shutdown_timeout(1)
            .listen(listener)?
            .run();
        let handle = server.handle()?;

        let mut client = TcpStream::connect(addr)?;
        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
        rx.recv_timeout(Duration::from_secs(5)).expect("handler did not start");

        let start = Instant::now();
        handle.stop(true);
        server.wait()?;
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_secs(1), "stopped too early: {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(5),
            "ignored shutdown timeout: {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn graceful_shutdown_closes_idle_keep_alive_and_drains_inflight() -> io::Result<()> {
        for use_future_poll in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = oneshot::channel();
            let gate = Arc::new(Mutex::new(Some((entered_tx, release_rx))));
            let gate2 = gate.clone();

            let mut server = App::new()
                .at("/ok", get(handler_service(async || "ok")))
                .at(
                    "/slow",
                    get(handler_service(move || {
                        let (tx, rx) = gate2.lock().unwrap().take().unwrap();
                        async move {
                            tx.send(()).unwrap();
                            let _ = rx.await;
                            "done"
                        }
                    })),
                )
                .serve()
                .disable_signal()
                .worker_threads(1)
                .listen(listener)?
                .run();
            let handle = server.handle()?;

            let mut idle = TcpStream::connect(addr)?;
            idle.set_read_timeout(Some(Duration::from_secs(5)))?;
            idle.write_all(b"GET /ok HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
            let mut buf = [0u8; 256];
            let n = idle.read(&mut buf)?;
            assert!(std::str::from_utf8(&buf[..n]).unwrap().ends_with("ok"));

            let mut inflight = TcpStream::connect(addr)?;
            inflight.set_read_timeout(Some(Duration::from_secs(5)))?;
            inflight.write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let start = Instant::now();
            let client_join = thread::spawn(move || -> io::Result<()> {
                assert_eq!(idle.read(&mut buf)?, 0);
                let _ = release_tx.send(());
                let mut resp = String::new();
                inflight.read_to_string(&mut resp)?;
                assert!(resp.starts_with("HTTP/1.1 200 OK"), "unexpected response: {resp}");
                assert!(resp.ends_with("done"), "unexpected response: {resp}");
                Ok(())
            });

            handle.stop(true);

            if use_future_poll {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(server)?;
            } else {
                server.wait()?;
            }

            client_join.join().unwrap()?;
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "graceful shutdown stalled on keep-alive timer (poll={use_future_poll}): {:?}",
                start.elapsed()
            );
        }
        Ok(())
    }
}
