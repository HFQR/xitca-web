use core::{cell::Cell, convert::Infallible, time::Duration};
use std::{rc::Rc, time::Instant};

use ::tokio::{
    net::{TcpListener, TcpStream as TokioTcp},
    sync::{oneshot, watch},
};
use xitca_io::{
    io::{AsyncBufRead, AsyncBufWrite},
    net::TcpStream,
};
use xitca_service::{Service, ServiceExt, fn_service};

use crate::{
    HttpServiceBuilder, Request, Response, ResponseBody,
    config::HttpServiceConfig,
    http::{IntoResponse, RequestExt},
};

#[cfg(feature = "http1")]
use super::{Runtime, TaskHandle};
use super::{TokioRuntime, tokio as tokio_rt};

#[cfg(feature = "http1")]
#[derive(Clone, Default)]
struct RecordingRt(Rc<Cell<[usize; 4]>>);

#[cfg(feature = "http1")]
impl Drop for RecordingRt {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 2 {
            // Only `rec` in the test and `self` remain; `RecordingHandle` must already have aborted.
            let mut s = self.0.get();
            assert_eq!(s[2], 1);
            s[3] += 1;
            self.0.set(s);
        }
    }
}

#[cfg(feature = "http1")]
struct RecordingHandle(::tokio::task::JoinHandle<()>);

#[cfg(feature = "http1")]
impl TaskHandle for (RecordingHandle, Rc<Cell<[usize; 4]>>) {
    fn abort(&self) {
        let mut s = self.1.get();
        assert_eq!(s[3], 0, "TaskHandle::abort ran after Runtime dropped");
        s[2] += 1;
        self.1.set(s);
        self.0.0.abort();
    }
}

#[cfg(feature = "http1")]
impl Service for RecordingRt {
    type Response = Self;
    type Error = Infallible;
    async fn call(&self, _: ()) -> Result<Self, Infallible> {
        Ok(self.clone())
    }
}

#[cfg(feature = "http1")]
impl Runtime for RecordingRt {
    type Timer = ::tokio::time::Sleep;
    type TaskHandle = (RecordingHandle, Rc<Cell<[usize; 4]>>);

    fn timer(&self, deadline: Instant) -> Self::Timer {
        let mut s = self.0.get();
        s[0] += 1;
        self.0.set(s);
        ::tokio::time::sleep_until(::tokio::time::Instant::from_std(deadline))
    }

    fn spawn_local<F: Future<Output = ()> + 'static>(&self, fut: F) -> Self::TaskHandle {
        let mut s = self.0.get();
        s[1] += 1;
        self.0.set(s);
        (RecordingHandle(::tokio::task::spawn_local(fut)), Rc::clone(&self.0))
    }
}

#[cfg(feature = "http1")]
#[test]
fn custom_runtime_and_cancel_timer_short_circuit_keep_alive() {
    use crate::h1;
    const CFG: HttpServiceConfig = HttpServiceConfig::new();
    let _ = const { HttpServiceBuilder::new() };
    let _ = const { HttpServiceBuilder::with_config(CFG) };

    ::tokio::runtime::LocalRuntime::new().unwrap().block_on(async {
        let rec = RecordingRt::default();
        let svc = fn_service(|req: Request<RequestExt<h1::RequestBody>>| async move {
            Ok::<Response<ResponseBody>, Infallible>(req.into_response("ok"))
        })
        .enclosed(HttpServiceBuilder::h1().with_runtime(rec.clone()))
        .call(())
        .await
        .unwrap();
        assert_eq!(rec.0.get(), [1, 1, 0, 0]);
        drop(svc);
        assert_eq!(rec.0.get(), [1, 1, 1, 1]);

        let (tx, rx) = watch::channel(());
        let cancel_rt = TokioRuntime::new().with_timer(tokio_rt::Timer::new().with_cancel_handler(move || {
            let mut rx = rx.clone();
            async move {
                let _ = rx.changed().await;
            }
        }));

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let slow = Rc::new(Cell::new(Some((entered_tx, release_rx))));
        let slow2 = Rc::clone(&slow);

        let svc = Rc::new(
            fn_service(move |req: Request<RequestExt<h1::RequestBody>>| {
                let hooks = (req.uri().path() == "/slow").then(|| slow2.take()).flatten();
                async move {
                    if let Some((etx, rrx)) = hooks {
                        let _ = etx.send(());
                        let _ = rrx.await;
                    }
                    Ok::<Response<ResponseBody>, Infallible>(req.into_response("done"))
                }
            })
            .enclosed(
                HttpServiceBuilder::h1()
                    .config(CFG.keep_alive_timeout(Duration::from_secs(60)))
                    .with_runtime(cancel_rt),
            )
            .call(())
            .await
            .unwrap(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let idle_cli = TokioTcp::connect(addr).await.unwrap();
        let (idle_srv, peer) = listener.accept().await.unwrap();
        let svc2 = Rc::clone(&svc);
        let idle_task = ::tokio::task::spawn_local(async move {
            svc2.call((TcpStream::from_std(idle_srv.into_std().unwrap()).unwrap(), peer))
                .await
        });

        idle_cli
            .write_all(&b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n"[..])
            .await
            .0
            .unwrap();
        let (res, buf) = idle_cli.read(Vec::with_capacity(256)).await;
        res.unwrap();
        assert!(buf.ends_with(b"done"));

        let partial_cli = TokioTcp::connect(addr).await.unwrap();
        let (partial_srv, peer) = listener.accept().await.unwrap();
        let svc2 = Rc::clone(&svc);
        let partial_task = ::tokio::task::spawn_local(async move {
            svc2.call((TcpStream::from_std(partial_srv.into_std().unwrap()).unwrap(), peer))
                .await
        });
        partial_cli.write_all(&b"GET / HTTP/1.1\r\n"[..]).await.0.unwrap();

        let active_cli = TokioTcp::connect(addr).await.unwrap();
        let (active_srv, peer) = listener.accept().await.unwrap();
        let svc2 = Rc::clone(&svc);
        let active_task = ::tokio::task::spawn_local(async move {
            svc2.call((TcpStream::from_std(active_srv.into_std().unwrap()).unwrap(), peer))
                .await
        });

        active_cli
            .write_all(&b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n"[..])
            .await
            .0
            .unwrap();
        entered_rx.await.unwrap();
        ::tokio::task::yield_now().await;

        let start = Instant::now();
        tx.send_replace(());
        idle_task.await.unwrap().unwrap();
        partial_task.await.unwrap().unwrap();
        let (res, pbuf) = partial_cli.read(Vec::with_capacity(64)).await;
        assert_eq!((res.unwrap(), pbuf.len()), (0, 0));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!active_task.is_finished());

        release_tx.send(()).unwrap();
        active_task.await.unwrap().unwrap();
        let (res, buf) = active_cli.read(Vec::with_capacity(256)).await;
        res.unwrap();
        assert!(buf.ends_with(b"done"));

        // Post-cancel accept aborts immediately during setup with TimeoutError::Cancel.
        let _post_cli = TokioTcp::connect(addr).await.unwrap();
        let (post_srv, peer) = listener.accept().await.unwrap();
        let err = svc
            .call((TcpStream::from_std(post_srv.into_std().unwrap()).unwrap(), peer))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            crate::error::HttpServiceError::Timeout(crate::error::TimeoutError::Cancel)
        ));
    });
}

#[cfg(feature = "http2")]
#[test]
fn h2_cancel_timer_graceful_go_away_and_ping_timeout() {
    fn req_frame(id: u8, path: &[u8], end_stream: bool) -> Vec<u8> {
        // 0x82 (:method GET) / 0x83 (:method POST), 0x86 (:scheme http), 0x04 (:path)
        let method = if end_stream { 0x82 } else { 0x83 };
        let mut hpack = vec![method, 0x86, 0x04, path.len() as u8];
        hpack.extend_from_slice(path);
        let flags = if end_stream { 0x5 } else { 0x4 };
        let mut frame = vec![0, 0, hpack.len() as u8, 0x1, flags, 0, 0, 0, id];
        frame.extend_from_slice(&hpack);
        frame
    }

    fn data_frame(id: u8, body: &[u8]) -> Vec<u8> {
        let mut frame = vec![0, 0, body.len() as u8, 0x0, 0x1, 0, 0, 0, id];
        frame.extend_from_slice(body);
        frame
    }

    const PREFACE_AND_SETTINGS: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00";

    ::tokio::runtime::LocalRuntime::new().unwrap().block_on(async {
        // 1. Graceful GOAWAY(NO_ERROR) drains in-flight Stream 1 and drops post-GOAWAY Stream 3.
        let (tx, rx) = watch::channel(());
        let cancel_rt = TokioRuntime::new().with_timer(tokio_rt::Timer::new().with_cancel_handler(move || {
            let mut rx = rx.clone();
            async move {
                let _ = rx.changed().await;
            }
        }));

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let hooks = Rc::new(Cell::new(Some((entered_tx, release_rx))));
        let hooks2 = Rc::clone(&hooks);
        let served = Rc::new(Cell::new(0usize));
        let served2 = Rc::clone(&served);

        let cfg = HttpServiceConfig::new()
            .keep_alive_timeout(Duration::from_secs(60))
            .request_head_timeout(Duration::from_secs(60));

        let svc = fn_service(move |req: Request<RequestExt<crate::h2::RequestBody>>| {
            served2.set(served2.get() + 1);
            let h = (req.uri().path() == "/slow").then(|| hooks2.take()).flatten();
            async move {
                if let Some((etx, rrx)) = h {
                    let _ = etx.send(());
                    let _ = rrx.await;
                }
                Ok::<Response<ResponseBody>, Infallible>(req.into_response("done"))
            }
        })
        .enclosed(HttpServiceBuilder::h2().config(cfg).with_runtime(cancel_rt))
        .call(())
        .await
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cli = TokioTcp::connect(addr).await.unwrap();
        let (srv_io, peer) = listener.accept().await.unwrap();
        let srv_task = ::tokio::task::spawn_local(async move {
            svc.call((TcpStream::from_std(srv_io.into_std().unwrap()).unwrap(), peer))
                .await
        });

        cli.write_all(PREFACE_AND_SETTINGS).await.0.unwrap();
        let (res, sbuf) = cli.read(Vec::with_capacity(64)).await;
        assert!(res.unwrap() > 0 && !sbuf.is_empty());
        cli.write_all(req_frame(1, b"/slow", true)).await.0.unwrap();
        entered_rx.await.unwrap();

        tx.send_replace(());

        // Read frames until we observe GOAWAY(last_stream_id = 1, NO_ERROR = 0).
        let mut raw = Vec::new();
        let goaway = [0, 0, 8, 0x7, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        while !raw.windows(goaway.len()).any(|w| w == goaway) {
            let (res, chunk) = cli.read(Vec::with_capacity(256)).await;
            assert!(res.unwrap() > 0);
            raw.extend_from_slice(&chunk);
        }
        assert!(!srv_task.is_finished());

        // Post-GOAWAY multi-frame POST (HEADERS + DATA) on Stream 3 must be dropped
        // without triggering PROTOCOL_ERROR while Stream 1 finishes normally.
        let mut post3 = req_frame(3, b"/", false);
        post3.extend_from_slice(&data_frame(3, b"dropped"));
        cli.write_all(post3).await.0.unwrap();
        ::tokio::task::yield_now().await;
        release_tx.send(()).unwrap();

        while !raw.windows(4).any(|w| w == b"done") {
            let (res, chunk) = cli.read(Vec::with_capacity(256)).await;
            assert!(res.unwrap() > 0);
            raw.extend_from_slice(&chunk);
        }
        assert_eq!(served.get(), 1);
        drop(cli);
        srv_task.await.unwrap().unwrap();

        // 2. Timer remains reusable for PingPong timeout during a hung post-GOAWAY drain.
        let (tx, rx) = watch::channel(());
        let cancel_rt = TokioRuntime::new().with_timer(tokio_rt::Timer::new().with_cancel_handler(move || {
            let mut rx = rx.clone();
            async move {
                let _ = rx.changed().await;
            }
        }));
        let (entered_tx, entered_rx) = oneshot::channel();
        let entered = Rc::new(Cell::new(Some(entered_tx)));
        let entered2 = Rc::clone(&entered);
        let cfg = HttpServiceConfig::new()
            .tls_accept_timeout(Duration::from_millis(50))
            .keep_alive_timeout(Duration::from_millis(50))
            .request_head_timeout(Duration::from_millis(50));
        let svc = fn_service(move |_req: Request<RequestExt<crate::h2::RequestBody>>| {
            let etx = entered2.take();
            async move {
                if let Some(etx) = etx {
                    let _ = etx.send(());
                }
                core::future::pending::<Result<Response<ResponseBody>, Infallible>>().await
            }
        })
        .enclosed(HttpServiceBuilder::h2().config(cfg).with_runtime(cancel_rt))
        .call(())
        .await
        .unwrap();

        let cli = TokioTcp::connect(addr).await.unwrap();
        let (srv_io, peer) = listener.accept().await.unwrap();
        let srv_task = ::tokio::task::spawn_local(async move {
            svc.call((TcpStream::from_std(srv_io.into_std().unwrap()).unwrap(), peer))
                .await
        });
        cli.write_all(PREFACE_AND_SETTINGS).await.0.unwrap();
        let (res, _) = cli.read(Vec::with_capacity(64)).await;
        assert!(res.unwrap() > 0);
        cli.write_all(req_frame(1, b"/hang", true)).await.0.unwrap();
        entered_rx.await.unwrap();
        let start = Instant::now();
        tx.send_replace(());

        let err = srv_task.await.unwrap().unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            err,
            crate::error::HttpServiceError::H2(crate::h2::Error::Io(ref e))
                if e.kind() == std::io::ErrorKind::TimedOut
        ));
        drop(cli);
    });
}
