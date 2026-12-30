//! Graceful shutdown. SIGTERM or SIGINT stops new connections, ends long polls
//! and live sockets so clients reconnect to the next process, stops claiming
//! automation runs and waits for in-flight work up to a deadline.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{mpsc, watch};

#[derive(Clone)]
pub struct Shutdown {
    flag: Arc<AtomicBool>,
    signal: watch::Sender<bool>,
    // Every guard holds a sender; the drain completes when all are dropped.
    work: Arc<std::sync::Mutex<Option<mpsc::Sender<()>>>>,
    done: Arc<tokio::sync::Mutex<mpsc::Receiver<()>>>,
}

/// Held by work that must finish before the process exits.
pub struct Guard(#[allow(dead_code)] mpsc::Sender<()>);

impl Default for Shutdown {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(1);
        Self {
            flag: Default::default(),
            signal: watch::channel(false).0,
            work: Arc::new(std::sync::Mutex::new(Some(tx))),
            done: Arc::new(tokio::sync::Mutex::new(rx)),
        }
    }
}

impl Shutdown {
    pub fn requested(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    /// Resolves once shutdown is requested.
    pub async fn wait(&self) {
        let mut rx = self.signal.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
    /// None once shutdown has begun, so callers start no new work.
    pub fn guard(&self) -> Option<Guard> {
        if self.requested() {
            return None;
        }
        let work = self.work.lock().ok()?;
        work.as_ref().map(|tx| Guard(tx.clone()))
    }
    pub fn begin(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.signal.send_replace(true);
    }
    /// Waits until every guard is dropped. Call after `begin`.
    pub async fn drained(&self) {
        if let Ok(mut work) = self.work.lock() {
            work.take();
        }
        let _ = self.done.lock().await.recv().await;
    }
}

pub async fn signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn drains_after_guards_drop() {
        let s = Shutdown::default();
        let g = s.guard().unwrap();
        s.begin();
        assert!(s.guard().is_none());
        let waiter = tokio::spawn({
            let s = s.clone();
            async move { s.drained().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        drop(g);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), s.wait())
            .await
            .unwrap();
    }
}
