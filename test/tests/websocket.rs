use core::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http_ws::{Message, ws};
use xitca_client::Client;
use xitca_http::{
    Request,
    body::{Body, BoxBody, StreamDataBody},
    http::{Protocol, RequestExt, Response, Version},
};
use xitca_io::bytes::Bytes;
use xitca_service::fn_service;
use xitca_test::{Error, test_h2_server};

#[tokio::test]
async fn message() -> Result<(), Error> {
    let mut handle = xitca_test::test_h1_server(fn_service(handler))?;

    let c = Client::new();

    let ws = c.ws(&format!("ws://{}", handle.ip_port_string())).send().await?;

    let (mut tx, mut rx) = ws.split();

    for _ in 0..9 {
        tx.send(Message::Text(Bytes::from("Hello,World!"))).await?;
    }

    for _ in 0..9 {
        let msg = rx.next().await.unwrap()?;
        assert_eq!(msg, Message::Text(Bytes::from("Hello,World!")));
    }

    tx.send(Message::Ping(Bytes::from("pingpong"))).await?;
    let msg = rx.next().await.unwrap()?;
    assert_eq!(msg, Message::Pong(Bytes::from("pingpong")));

    tx.send(Message::Close(None)).await?;
    let msg = rx.next().await.unwrap()?;
    assert_eq!(msg, Message::Close(None));

    handle.try_handle()?.stop(true);
    handle.await.map_err(Into::into)
}

#[tokio::test]
async fn h1_ws_exceeds_pool_capacity() -> Result<(), Error> {
    let mut handle = xitca_test::test_h1_server(fn_service(handler))?;
    let url = format!("ws://{}", handle.ip_port_string());

    // Default pool_capacity is 2; 8 concurrent upgrades verify Leaser::take releases permits.
    let c = Client::new();
    let mut conns = Vec::with_capacity(8);
    for _ in 0..8 {
        let ws = tokio::time::timeout(Duration::from_secs(5), c.ws(&url).send())
            .await
            .expect("websocket upgrade deadlocked on pool capacity")?;
        conns.push(ws);
    }

    for (idx, ws) in conns.iter_mut().enumerate() {
        let text = format!("conn-{idx}");
        ws.send_text(&text).await?;
        assert_eq!(ws.recv().await?, Message::Text(Bytes::from(text)));
    }

    for ws in &mut conns {
        ws.send_close(None).await?;
        assert_eq!(ws.recv().await?, Message::Close(None));
    }

    handle.try_handle()?.stop(true);
    handle.await.map_err(Into::into)
}

#[tokio::test]
async fn message_h2_slice_and_into_split() -> Result<(), Error> {
    let mut handle = test_h2_server(fn_service(handler))?;
    let server_url = format!("wss://{}/", handle.ip_port_string());

    {
        let c = Client::new();
        let mut ws = c.ws2(&server_url).send().await?;

        ws.send_text("direct-h2").await?;
        assert_eq!(ws.recv().await?, Message::Text(Bytes::from_static(b"direct-h2")));

        ws.feed_text("batch-a")?;
        ws.feed_binary(b"bin-b")?;
        ws.flush().await?;
        assert_eq!(ws.recv().await?, Message::Text(Bytes::from_static(b"batch-a")));
        assert_eq!(ws.recv().await?, Message::Binary(Bytes::from_static(b"bin-b")));

        let (mut tx, mut rx) = ws.into_split();
        let writer = tokio::spawn(async move {
            for i in 0..16 {
                tx.send_text(format!("h2-{i}")).await.unwrap();
            }
            tx.send_close(None).await.unwrap();
        });
        let reader = tokio::spawn(async move {
            for i in 0..16 {
                let msg = rx.recv().await.unwrap();
                assert_eq!(msg, Message::Text(Bytes::from(format!("h2-{i}"))));
            }
            assert_eq!(rx.recv().await.unwrap(), Message::Close(None));
        });

        tokio::try_join!(writer, reader)?;
    }

    handle.try_handle()?.stop(true);
    tokio::task::yield_now().await;
    handle.await.map_err(Into::into)
}

#[tokio::test]
async fn message_h2() -> Result<(), Error> {
    let mut handle = test_h2_server(fn_service(handler))?;

    let server_url = format!("wss://{}/", handle.ip_port_string());

    {
        let c = Client::new();
        let (mut tx, mut rx) = c.ws2(&server_url).send().await?.split();

        for _ in 0..9 {
            tx.send(Message::Text(Bytes::from("Hello,World!"))).await?;
        }

        for _ in 0..9 {
            let msg = rx.next().await.unwrap()?;
            assert_eq!(msg, Message::Text(Bytes::from("Hello,World!")));
        }

        tx.send(Message::Ping(Bytes::from("pingpong"))).await?;
        let msg = rx.next().await.unwrap()?;
        assert_eq!(msg, Message::Pong(Bytes::from("pingpong")));

        tx.send(Message::Close(None)).await?;
        let msg = rx.next().await.unwrap()?;
        assert_eq!(msg, Message::Close(None));
    }

    handle.try_handle()?.stop(true);
    tokio::task::yield_now().await;
    handle.await.map_err(Into::into)
}

async fn handler<B>(req: Request<RequestExt<B>>) -> Result<Response<BoxBody>, Error>
where
    B: Body<Data = Bytes> + Unpin + 'static,
    B::Error: 'static,
{
    let (parts, body) = req.into_parts();
    let req = Request::from_parts(parts, ());
    let (ext, body) = body.replace_body(());

    if req.version() == Version::HTTP_2 {
        assert_eq!(ext.protocol().unwrap(), Protocol::WEB_SOCKET);
    }

    let (mut decode, res, mut tx) = ws(&req, StreamDataBody::new(body))?;

    // spawn websocket message handling logic task.
    tokio::task::spawn_local(async move {
        while let Some(Ok(msg)) = decode.next().await {
            match msg {
                Message::Text(bytes) => {
                    tx.text(bytes).await.unwrap();
                }
                Message::Binary(bytes) => {
                    tx.binary(bytes).await.unwrap();
                }
                Message::Ping(bytes) => {
                    tx.pong(bytes).await.unwrap();
                }
                Message::Close(reason) => {
                    tx.close(reason).await.unwrap();
                    return;
                }
                _ => {}
            }
        }
    });

    Ok(res.map(|stream| BoxBody::new(StreamDataBody::new(stream))))
}
