//! wasm32 stand-in for `step::vu_pool`: the host has one event loop, so
//! every VU task lands on it regardless of its HTTP client shard.

pub(crate) fn spawn_on_shard<F>(_shard: usize, fut: F) -> crate::rt::JoinHandle<F::Output>
where
    F: std::future::Future + 'static,
    F::Output: 'static,
{
    crate::rt::spawn(fut)
}
