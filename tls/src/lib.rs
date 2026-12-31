#[cfg(feature = "native-tls")]
pub mod native_tls;

#[cfg(feature = "openssl")]
pub mod openssl;
#[cfg(feature = "openssl-poll")]
pub mod openssl_poll;

#[cfg(feature = "rustls")]
pub mod rustls;
#[cfg(any(feature = "rustls-poll-ring-crypto", feature = "rustls-poll-aws-crypto"))]
pub mod rustls_poll;

#[cfg(any(feature = "openssl", feature = "native-tls"))]
pub(crate) mod bridge;

#[cfg(any(feature = "native-tls", feature = "openssl", feature = "rustls"))]
#[cold]
#[inline(never)]
pub(crate) fn poll_to_complete_err() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "previous call to future didn't polled to completion",
    )
}
