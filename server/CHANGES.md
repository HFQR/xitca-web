# unreleased 0.8.0
## Add
- add `ServerFuture::run_to_shutdown`, `ServerRunFuture::{handle, wait}`, and `ServerShutdownFuture::shutdown`

## Change
- treat `SIGINT` and `SIGQUIT` OS signals as graceful shutdown alongside `SIGTERM`
- update default `Builder::shutdown_timeout` to `75s`
- update `xitca-io` to `0.7.0`

# 0.7.0
## Change
- update `xitca-io` to `0.6.0`
- update `tokio-uring-xitca` to `0.2.0`

# 0.6.1
## Fix
- fix MSRV

# 0.6.0
## Change
- update `socket2` to `0.6.0`
- update `tokio` to `1.48`
- update `xitca-io` to `0.5.0`

# 0.5.0
## Add
- add `net::Listen` trait for customizable connection accepting

## Change
- bump MSRV to `1.85` and Rust edition 2024
- rename `net::AsListener` trait to `IntoListener`. improve it's interface and reduce possibility of panicing
- update `xitca-service` to `0.3.0`

# 0.4.0
## Change
- bump MSRV to `1.79`
- update `xitca-io` to `0.4.0`
- update `xitca-service` to `0.2.0`
- update `xitca-unsafe-collection` to `0.2.0`
- update `tokio-uring` to `0.5.0`

# 0.3.0
## Remove
- remove `Builder::listen_unix`

## Change
- rename `http3` feature to `quic`
- `Builder::listen` is able to accept generic socket listener
- update `xitca-io` to `0.3.0`

# 0.2.0
## Change
- update `xitca-io` to `0.2.0`
