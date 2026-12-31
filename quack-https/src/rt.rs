//! Local `hyper::rt` adapters over tokio's I/O traits and timer.
//!
//! hyper-util's `tokio` feature enables `tokio/net`, which Requirement 8.1 forbids,
//! so these few lines replace its `TokioIo` and `TokioTimer`.
use alloc::boxed::Box;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;
use hyper::rt::{Read, ReadBufCursor, Sleep, Timer, Write};
use std::io;
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncWrite};
/// Adapts a tokio `AsyncRead + AsyncWrite` stream to hyper's `Read + Write`.
#[derive(Debug)]
pub struct TokioIo<T>(T);
impl<T> TokioIo<T> {
    /// Wrap `inner`.
    pub fn new(inner: T) -> Self {
        Self(inner)
    }
}
impl<T: AsyncRead + Unpin> Read for TokioIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        // SAFETY: `ReadBuf::uninit` only exposes the uninitialised tail through its
        // checked API, and `filled().len()` bytes were initialised by the reader.
        let n = unsafe {
            let mut tbuf = tokio::io::ReadBuf::uninit(buf.as_mut());
            match Pin::new(&mut self.0).poll_read(cx, &mut tbuf) {
                Poll::Ready(Ok(())) => tbuf.filled().len(),
                other => return other,
            }
        };
        // SAFETY: the first `n` bytes of the cursor were initialised above.
        unsafe { buf.advance(n) };
        Poll::Ready(Ok(()))
    }
}
impl<T: AsyncWrite + Unpin> Write for TokioIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }
}
/// hyper timer backed by `tokio::time`, so it follows tokio's (pausable) clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioTimer;
struct TokioSleep(Pin<Box<tokio::time::Sleep>>);
impl Future for TokioSleep {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.0.as_mut().poll(cx)
    }
}
impl Sleep for TokioSleep {}
impl Timer for TokioTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Sleep>> {
        Box::pin(TokioSleep(Box::pin(tokio::time::sleep(duration))))
    }
    fn sleep_until(&self, deadline: Instant) -> Pin<Box<dyn Sleep>> {
        Box::pin(TokioSleep(Box::pin(tokio::time::sleep_until(
            tokio::time::Instant::from_std(deadline),
        ))))
    }
    fn reset(&self, sleep: &mut Pin<Box<dyn Sleep>>, new_deadline: Instant) {
        if let Some(s) = sleep.as_mut().downcast_mut_pin::<TokioSleep>() {
            s.get_mut()
                .0
                .as_mut()
                .reset(tokio::time::Instant::from_std(new_deadline));
        }
    }
    fn now(&self) -> Instant {
        tokio::time::Instant::now().into_std()
    }
}
