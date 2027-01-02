use core::{fmt, net::SocketAddr, pin::pin};

use xitca_io::io::{AsyncBufRead, AsyncBufWrite};
use xitca_service::Service;

use crate::{
    body::Body,
    builder::marker,
    bytes::{Bytes, BytesMut},
    error::HttpServiceError,
    http::{Request, RequestExt, Response},
    runtime::{Runtime, TokioRuntime},
    service::HttpService,
    util::timer::Timeout,
};

use super::{body::RequestBody, dispatcher};

pub type H2Service<
    St,
    Io,
    S,
    A,
    const HEADER_LIMIT: usize,
    const READ_BUF_LIMIT: usize,
    const WRITE_BUF_LIMIT: usize,
    R = TokioRuntime,
> = HttpService<marker::Http2, Io, St, S, A, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT, R>;

impl<St, Io, S, B, A, TlsSt, const HEADER_LIMIT: usize, const READ_BUF_LIMIT: usize, const WRITE_BUF_LIMIT: usize, R>
    Service<(St, SocketAddr)> for H2Service<St, Io, S, A, HEADER_LIMIT, READ_BUF_LIMIT, WRITE_BUF_LIMIT, R>
where
    S: Service<Request<RequestExt<RequestBody>>, Response = Response<B>>,
    S::Error: fmt::Debug,
    A: Service<St, Response = TlsSt>,
    TlsSt: AsyncBufRead + AsyncBufWrite + 'static,
    HttpServiceError<S::Error, B::Error>: From<A::Error>,
    B: Body<Data = Bytes>,
    B::Error: fmt::Debug,
    R: Runtime,
{
    type Response = ();
    type Error = HttpServiceError<S::Error, B::Error>;

    async fn call(&self, (io, addr): (St, SocketAddr)) -> Result<Self::Response, Self::Error> {
        // tls accept timer.
        let mut timer = pin!(self.keep_alive());

        let io = self.tls_acceptor.call(io).timeout(timer.as_mut()).await??;

        dispatcher::run(
            io,
            addr,
            BytesMut::new(),
            timer,
            &self.service,
            self.date.get(),
            &self.config,
        )
        .await
        .map_err(|e| super::error::Error::Io(e).into())
    }
}
