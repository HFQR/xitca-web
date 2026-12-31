use crate::{
    body::{BoxBody, Empty, Full},
    date::SystemTimeDateTimeHandler,
    http::{HeaderValue, Response},
};

use super::*;

#[test]
fn append_header() {
    let mut ctx = Context::<_, 64>::new(&SystemTimeDateTimeHandler);

    let mut res = Response::new(BoxBody::new(Full::new(Bytes::new())));

    res.headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    res.headers_mut()
        .append(CONNECTION, HeaderValue::from_static("upgrade"));

    let (parts, body) = res.into_parts();

    let mut buf = BytesMut::new();
    ctx.encode_head(parts, &body, &mut buf).unwrap();

    let mut header = [httparse::EMPTY_HEADER; 8];
    let mut res = httparse::Response::new(&mut header);

    let httparse::Status::Complete(_) = res.parse(buf.as_ref()).unwrap() else {
        panic!("failed to parse response")
    };

    for h in header {
        if h.name == "connection" {
            assert_eq!(h.value, b"keep-alive, upgrade");
        }
    }
}

#[test]
fn multi_set_cookie() {
    let mut ctx = Context::<_, 64>::new(&SystemTimeDateTimeHandler);

    let mut res = Response::new(BoxBody::new(Full::new(Bytes::new())));

    res.headers_mut()
        .insert(SET_COOKIE, HeaderValue::from_static("foo=foo"));
    res.headers_mut()
        .append(SET_COOKIE, HeaderValue::from_static("bar=bar"));

    let (parts, body) = res.into_parts();

    let mut buf = BytesMut::new();
    ctx.encode_head(parts, &body, &mut buf).unwrap();

    let mut header = [httparse::EMPTY_HEADER; 8];
    let mut res = httparse::Response::new(&mut header);

    let httparse::Status::Complete(_) = res.parse(buf.as_ref()).unwrap() else {
        panic!("failed to parse response")
    };

    assert_eq!(header[0].name, "set-cookie");
    assert_eq!(header[0].value, b"foo=foo");
    assert_eq!(header[1].name, "set-cookie");
    assert_eq!(header[1].value, b"bar=bar");
}

fn assert_skip_body<B: Body>(head: bool, res: Response<B>, check: impl FnOnce(u16, &[httparse::Header<'_>])) {
    let mut ctx = Context::<_, 64>::new(&SystemTimeDateTimeHandler);
    if head {
        ctx.set_head_method();
    }
    let (parts, body) = res.into_parts();
    let mut buf = BytesMut::new();
    assert!(ctx.encode_head(parts, &body, &mut buf).unwrap().is_eof());

    let mut headers = [httparse::EMPTY_HEADER; 8];
    let mut parsed = httparse::Response::new(&mut headers);
    assert!(matches!(parsed.parse(&buf), Ok(httparse::Status::Complete(_))));
    check(parsed.code.unwrap(), parsed.headers);
}

#[test]
fn skip_body_responses() {
    let res = Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(CONTENT_LENGTH, "500")
        .body(Empty::<Bytes>::new())
        .unwrap();
    assert_skip_body(false, res, |code, hdrs| {
        assert_eq!(code, 304);
        assert!(hdrs.iter().any(|h| h.name == "content-length" && h.value == b"500"));
    });

    let res = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Empty::<Bytes>::new())
        .unwrap();
    assert_skip_body(false, res, |code, hdrs| {
        assert_eq!(code, 204);
        assert!(
            !hdrs
                .iter()
                .any(|h| matches!(h.name, "content-length" | "transfer-encoding"))
        );
    });

    assert_skip_body(
        true,
        Response::new(Full::new(Bytes::from_static(b"hello"))),
        |code, hdrs| {
            assert_eq!(code, 200);
            assert!(hdrs.iter().any(|h| h.name == "content-length" && h.value == b"5"));
        },
    );
}
