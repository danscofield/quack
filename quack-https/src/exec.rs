use core::future::Future;

/// hyper executor that spawns on the current thread's `LocalSet`.
///
/// `TcpStream` holds an `Rc` to the core's stack, so connection futures are `!Send`.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalExec;

impl<F> hyper::rt::Executor<F> for LocalExec
where
    F: Future + 'static,
    F::Output: 'static,
{
    fn execute(&self, fut: F) {
        drop(tokio::task::spawn_local(fut));
    }
}
