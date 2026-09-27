//! The runtime every fake runs on: a zbus connection on a tokio runtime of its own, driven by one
//! worker thread, so the fake answers calls whatever the test's thread is doing (blocked in a
//! `wait`, or running a runtime of its own).
//!
//! The fakes' methods are blocking: [`Service::run`] hands a future to the fake's runtime and
//! waits for its result on a plain channel, which works from any thread, inside a test's own
//! tokio runtime included (it blocks that thread briefly, never the fake's).

use std::future::Future;
use std::sync::mpsc;

use zbus::Connection;
use zbus::connection::Builder;

use crate::PATIENCE;

pub(crate) struct Service {
    runtime: Option<tokio::runtime::Runtime>,
    connection: Connection,
    /// The well-known names it owns, released first when it is dropped so that their owners
    /// change before the drop returns.
    names: Vec<String>,
}

impl Service {
    /// Connects to the bus at `address` with the objects and names `build` adds.
    pub(crate) fn start(
        address: &str,
        what: &str,
        build: impl FnOnce(Builder<'static>) -> zbus::Result<Builder<'static>> + Send + 'static,
    ) -> Service {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("skarn-testkit")
            .enable_all()
            .build()
            .expect("cannot make a tokio runtime");
        let address = address.to_owned();
        let connection = run_on(&runtime, async move {
            let builder = Builder::address(address.as_str())?;
            build(builder)?.build().await
        })
        .unwrap_or_else(|err| panic!("cannot start {what}: {err}"));
        Service {
            runtime: Some(runtime),
            connection,
            names: Vec::new(),
        }
    }

    /// Remembers a name to release first when the service is dropped.
    pub(crate) fn owns(&mut self, name: &str) {
        self.names.push(name.to_owned());
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Runs `future` on the fake's runtime and waits for its result.
    pub(crate) fn run<T: Send + 'static>(&self, future: impl Future<Output = T> + Send + 'static) -> T {
        run_on(self.runtime.as_ref().unwrap(), future)
    }

    /// Runs `future` on the fake's runtime without waiting.
    pub(crate) fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        self.runtime.as_ref().unwrap().spawn(future);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let connection = self.connection.clone();
        let names = std::mem::take(&mut self.names);
        if let Some(runtime) = self.runtime.take() {
            let (done_tx, done_rx) = mpsc::channel();
            runtime.spawn(async move {
                for name in names {
                    if let Ok(name) = zbus::names::WellKnownName::try_from(name) {
                        let _ = connection.release_name(name).await;
                    }
                }
                let _ = done_tx.send(());
            });
            let _ = done_rx.recv_timeout(PATIENCE);
            // A runtime may not be dropped inside another one's context (a test's `#[tokio::test]`):
            // drop it on a thread of its own, which also closes the connection.
            let _ = std::thread::spawn(move || drop(runtime)).join();
        }
    }
}

fn run_on<T: Send + 'static>(runtime: &tokio::runtime::Runtime, future: impl Future<Output = T> + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    runtime.spawn(async move {
        let _ = tx.send(future.await);
    });
    rx.recv_timeout(PATIENCE).expect("a fake's call did not finish in time")
}
