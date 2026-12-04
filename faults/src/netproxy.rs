//! A TCP relay between cluster nodes that the harness can cut or slow
//! (card #1181).
//!
//! Each node advertises the relay's port instead of its own, and is given
//! the relays of the others as peers: every byte one node sends another
//! passes through the relay of the node it goes to, while clients still
//! reach every node directly. Cutting a relay closes the connections it
//! carries and refuses new ones: nobody reaches that node, though it may
//! still reach the others (one relay per node, not per pair: the partition
//! is one way). A delay holds each chunk that long before passing it on.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::Res;

#[derive(Default)]
struct State {
    cut: AtomicBool,
    /// Moved by every cut, so the connections of before end.
    epoch: AtomicU64,
    delay_ms: AtomicU64,
}

#[derive(Clone)]
pub struct Relay {
    state: Arc<State>,
    pub port: u16,
    listening: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Relay {
    /// Relay `port` to `target` on 127.0.0.1.
    pub async fn spawn(port: u16, target: u16) -> Res<Relay> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let state = Arc::new(State::default());
        let mut relay = Relay {
            state: state.clone(),
            port,
            listening: Arc::default(),
        };
        let listening = tokio::spawn(async move {
            while let Ok((inbound, _)) = listener.accept().await {
                if state.cut.load(Ordering::SeqCst) {
                    drop(inbound);
                    continue;
                }
                let state = state.clone();
                tokio::spawn(async move {
                    // The node is dialled once the client has spoken, as a
                    // direct connection would reach it: a connection opened
                    // and left idle (a pooled one) would otherwise reach the
                    // node with nothing to read, and the node drops it after
                    // its protocol detection times out, failing the next
                    // request sent on it.
                    let mut inbound = inbound;
                    let mut first = vec![0u8; 64 * 1024];
                    let n = match inbound.read(&mut first).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    if state.cut.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(mut outbound) = TcpStream::connect(("127.0.0.1", target)).await else {
                        return;
                    };
                    if outbound.write_all(&first[..n]).await.is_err() {
                        return;
                    }
                    let epoch = state.epoch.load(Ordering::SeqCst);
                    let (ri, wi) = inbound.into_split();
                    let (ro, wo) = outbound.into_split();
                    let a = tokio::spawn(pump(ri, wo, state.clone(), epoch));
                    let b = tokio::spawn(pump(ro, wi, state, epoch));
                    let _ = tokio::join!(a, b);
                });
            }
        });
        relay.listening = Arc::new(std::sync::Mutex::new(Some(listening)));
        Ok(relay)
    }

    /// Stop listening and close what it carries: the port is free again.
    pub fn close(&self) {
        self.cut();
        if let Some(task) = self.listening.lock().unwrap().take() {
            task.abort();
        }
    }

    /// Close what the relay carries and refuse what comes.
    pub fn cut(&self) {
        self.state.cut.store(true, Ordering::SeqCst);
        self.state.epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub fn heal(&self) {
        self.state.cut.store(false, Ordering::SeqCst);
    }

    pub fn delay(&self, by: Duration) {
        self.state
            .delay_ms
            .store(by.as_millis() as u64, Ordering::SeqCst);
    }
}

/// Copy `from` to `to` until either closes or the relay is cut.
async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    state: Arc<State>,
    epoch: u64,
) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if state.epoch.load(Ordering::SeqCst) != epoch {
            return;
        }
        let n = match tokio::time::timeout(Duration::from_millis(100), from.read(&mut buf)).await {
            Err(_) => continue,
            Ok(Ok(0)) | Ok(Err(_)) => return,
            Ok(Ok(n)) => n,
        };
        let delay = state.delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if state.epoch.load(Ordering::SeqCst) != epoch || to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}
