use core::{fmt, marker::PhantomData, pin::pin};

use xitca_io::{
    io::{AsyncBufRead, AsyncBufWrite},
    net::{Stream, TcpStream},
};
use xitca_service::{Service, ready::ReadyService};

use super::{
    body::{Body, RequestBody},
    builder::marker,
    bytes::{Bytes, BytesMut},
    config::HttpServiceConfig,
    date::{DateTime, DateTimeService},
    error::HttpServiceError,
    http::{Request, RequestExt, Response},
    runtime::{Runtime, TokioRuntime},
    util::timer::{KeepAlive, Timeout},
    version::AsVersion,
};

// Layered sub-traits for conditional TLS acceptor bounds.
// Each sub-trait is independently cfg'd, avoiding combinatorial #[cfg] explosion
// on where clauses (which Rust doesn't support).
pub(crate) trait TlsAcceptTcp<E>:
    Service<TcpStream, Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static, Error: Into<E>>
{
}

impl<T, E> TlsAcceptTcp<E> for T where
    T: Service<TcpStream, Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static, Error: Into<E>>
{
}

#[cfg(unix)]
pub(crate) trait TlsAcceptUnix<E>:
    Service<xitca_io::net::UnixStream, Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static, Error: Into<E>>
{
}

#[cfg(unix)]
impl<T, E> TlsAcceptUnix<E> for T where
    T: Service<xitca_io::net::UnixStream, Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static, Error: Into<E>>
{
}

#[cfg(not(unix))]
pub(crate) trait TlsAcceptUnix<E> {}

#[cfg(not(unix))]
impl<T, E> TlsAcceptUnix<E> for T {}

#[cfg(feature = "io-uring")]
pub(crate) trait TlsAcceptUring<E>:
    Service<
        xitca_io::net::io_uring::TcpStream,
        Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static,
        Error: Into<E>,
    >
{
}

#[cfg(feature = "io-uring")]
impl<T, E> TlsAcceptUring<E> for T where
    T: Service<
            xitca_io::net::io_uring::TcpStream,
            Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static,
            Error: Into<E>,
        >
{
}

#[cfg(not(feature = "io-uring"))]
pub(crate) trait TlsAcceptUring<E> {}

#[cfg(not(feature = "io-uring"))]
impl<T, E> TlsAcceptUring<E> for T {}

#[cfg(feature = "io-uring")]
pub(crate) trait TlsAcceptUnixUring<E>:
    Service<
        xitca_io::net::io_uring::UnixStream,
        Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static,
        Error: Into<E>,
    >
{
}

#[cfg(feature = "io-uring")]
impl<T, E> TlsAcceptUnixUring<E> for T where
    T: Service<
            xitca_io::net::io_uring::UnixStream,
            Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static,
            Error: Into<E>,
        >
{
}

#[cfg(not(feature = "io-uring"))]
pub(crate) trait TlsAcceptUnixUring<E> {}

#[cfg(not(feature = "io-uring"))]
impl<T, E> TlsAcceptUnixUring<E> for T {}

pub(crate) trait TlsAccept<E>:
    TlsAcceptTcp<E> + TlsAcceptUnix<E> + TlsAcceptUring<E> + TlsAcceptUnixUring<E>
{
}
impl<T, E> TlsAccept<E> for T where T: TlsAcceptTcp<E> + TlsAcceptUnix<E> + TlsAcceptUring<E> + TlsAcceptUnixUring<E> {}

pub struct HttpService<
    V,
    Io,
    St,
    S,
    A,
    const HEADER_LIMIT: usize,
    const READ_BUF_LIMIT: usize,
    const WRITE_BUF_LIMIT: usize,
    R: Runtime = TokioRuntime,
> {
    pub(crate) config: HttpServiceConfig<HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT>,
    pub(crate) date: DateTimeService<R::TaskHandle>,
    pub(crate) service: S,
    pub(crate) tls_acceptor: A,
    pub(crate) rt: R,
    _marker: PhantomData<(V, Io, St)>,
}

impl<V, Io, St, S, A, const HEADER_LIMIT: usize, const READ_BUF_LIMIT: usize, const WRITE_BUF_LIMIT: usize, R>
    HttpService<V, Io, St, S, A, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT, R>
where
    R: Runtime,
{
    pub(crate) fn new(
        config: HttpServiceConfig<HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT>,
        service: S,
        tls_acceptor: A,
        rt: R,
    ) -> Self {
        let date = DateTimeService::new(&rt);
        Self {
            config,
            date,
            service,
            tls_acceptor,
            rt,
            _marker: PhantomData,
        }
    }

    // keep alive start with timer for `HttpServiceConfig.tls_accept_timeout`.
    // It would be re-used for all following timer operation.
    // This is an optimization for reducing heap allocation of multiple timers.
    pub(crate) fn keep_alive(&self) -> KeepAlive<R::Timer> {
        let accept_dur = self.config.tls_accept_timeout;
        let deadline = self.date.get().now() + accept_dur;
        KeepAlive::new(self.rt.timer(deadline))
    }
}

impl<S, Io, B, A, const HEADER_LIMIT: usize, const READ_BUF_LIMIT: usize, const WRITE_BUF_LIMIT: usize, R>
    HttpService<marker::Http, Io, Stream, S, A, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT, R>
where
    S: Service<Request<RequestExt<RequestBody>>, Response = Response<B>>,
    S::Error: fmt::Debug,
    B: Body<Data = Bytes>,
    B::Error: fmt::Debug,
    R: Runtime,
{
    async fn dispatch<St>(
        &self,
        io: St,
        _addr: core::net::SocketAddr,
    ) -> Result<(), HttpServiceError<S::Error, B::Error>>
    where
        A: Service<
                St,
                Response: AsVersion + AsyncBufRead + AsyncBufWrite + 'static,
                Error: Into<HttpServiceError<S::Error, B::Error>>,
            >,
    {
        let mut timer = pin!(self.keep_alive());

        let _tls_stream = self
            .tls_acceptor
            .call(io)
            .timeout(timer.as_mut())
            .await?
            .map_err(Into::into)?;

        #[allow(unused_mut)]
        let mut version = _tls_stream.as_version();
        #[allow(unused_mut)]
        let mut _read_buf = BytesMut::new();

        #[cfg(feature = "http2")]
        if self.config.peek_protocol {
            // TODO: more precise error handling
            let (ver, buf) = super::h2::dispatcher::peek_version(&_tls_stream, BytesMut::new())
                .timeout(timer.as_mut())
                .await?;
            version = ver;
            _read_buf = buf;
        }

        match version {
            #[cfg(feature = "http1")]
            super::http::Version::HTTP_11 | super::http::Version::HTTP_10 => super::h1::Dispatcher::run(
                _tls_stream,
                _addr,
                _read_buf,
                timer.as_mut(),
                self.config,
                &self.service,
                self.date.get(),
            )
            .await
            .map_err(From::from),
            #[cfg(feature = "http2")]
            super::http::Version::HTTP_2 => super::h2::dispatcher::run(
                _tls_stream,
                _addr,
                _read_buf,
                timer.as_mut(),
                &self.service,
                self.date.get(),
                &self.config,
            )
            .await
            .map_err(|e| super::h2::Error::Io(e).into()),
            version => Err(HttpServiceError::UnSupportedVersion(version)),
        }
    }
}

#[cfg(feature = "io-uring")]
impl<S, B, A, const HEADER_LIMIT: usize, const READ_BUF_LIMIT: usize, const WRITE_BUF_LIMIT: usize, R> Service<Stream>
    for HttpService<marker::Http, marker::Uring, Stream, S, A, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT, R>
where
    S: Service<Request<RequestExt<RequestBody>>, Response = Response<B>>,
    S::Error: fmt::Debug,
    A: TlsAccept<HttpServiceError<S::Error, B::Error>>,
    B: Body<Data = Bytes>,
    B::Error: fmt::Debug,
    R: Runtime,
{
    type Response = ();
    type Error = HttpServiceError<S::Error, B::Error>;

    async fn call(&self, io: Stream) -> Result<Self::Response, Self::Error> {
        match io {
            #[cfg(feature = "http3")]
            Stream::Udp(io, addr) => super::h3::Dispatcher::new(io, addr, &self.service)
                .run()
                .await
                .map_err(From::from),
            Stream::Tcp(io, addr) => {
                let io = xitca_io::net::io_uring::TcpStream::from_std(io);
                self.dispatch(io, addr).await
            }
            #[cfg(unix)]
            Stream::Unix(io, _) => {
                let io = xitca_io::net::io_uring::UnixStream::from_std(io);
                self.dispatch(io, crate::unspecified_socket_addr()).await
            }
        }
    }
}

impl<S, B, A, const HEADER_LIMIT: usize, const READ_BUF_LIMIT: usize, const WRITE_BUF_LIMIT: usize, R> Service<Stream>
    for HttpService<marker::Http, marker::Poll, Stream, S, A, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT, R>
where
    S: Service<Request<RequestExt<RequestBody>>, Response = Response<B>>,
    S::Error: fmt::Debug,
    A: TlsAccept<HttpServiceError<S::Error, B::Error>>,
    B: Body<Data = Bytes>,
    B::Error: fmt::Debug,
    R: Runtime,
{
    type Response = ();
    type Error = HttpServiceError<S::Error, B::Error>;

    async fn call(&self, io: Stream) -> Result<Self::Response, Self::Error> {
        match io {
            #[cfg(feature = "http3")]
            Stream::Udp(io, addr) => super::h3::Dispatcher::new(io, addr, &self.service)
                .run()
                .await
                .map_err(From::from),
            Stream::Tcp(io, addr) => {
                let io = TcpStream::from_std(io).expect("TODO: handle io error");
                self.dispatch(io, addr).await
            }
            #[cfg(unix)]
            Stream::Unix(io, _) => {
                let io = xitca_io::net::UnixStream::from_std(io).expect("TODO: handle io error");
                self.dispatch(io, crate::unspecified_socket_addr()).await
            }
        }
    }
}

impl<V, Io, St, S, A, const HEADER_LIMIT: usize, const READ_BUF_LIMIT: usize, const WRITE_BUF_LIMIT: usize, R>
    ReadyService for HttpService<V, Io, St, S, A, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT, R>
where
    S: ReadyService,
    R: Runtime,
{
    type Ready = S::Ready;

    #[inline]
    async fn ready(&self) -> Self::Ready {
        self.service.ready().await
    }
}
