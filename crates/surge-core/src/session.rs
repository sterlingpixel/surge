//! Per-connection router: multiplexes transfers, casts and media requests
//! over one QUIC connection.
//!
//! * Every incoming **bi** stream starts with a [`Msg`] naming its purpose and is
//!   handed to the application handler as an [`Incoming`].
//! * Every incoming **uni** stream starts with a [`DataHello`] and is routed to
//!   the transfer that registered that id in the [`DataRegistry`].

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use quinn::{RecvStream, SendStream, VarInt};
use tokio::sync::mpsc;

use crate::{
    frame::{read_msg, read_msg_opt},
    protocol::{DataHello, Msg},
    transport::PeerConn,
};

/// Routes incoming data streams to registered transfers.
#[derive(Clone, Default)]
pub struct DataRegistry {
    inner: Arc<Mutex<HashMap<[u8; 16], mpsc::UnboundedSender<RecvStream>>>>,
}

impl DataRegistry {
    /// Register a transfer id; data streams carrying it arrive on the receiver.
    pub fn register(&self, id: [u8; 16]) -> DataStreams {
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner.lock().unwrap().insert(id, tx);
        DataStreams { id, rx, registry: self.clone() }
    }

    fn route(&self, id: &[u8; 16], stream: RecvStream) -> Result<(), RecvStream> {
        let guard = self.inner.lock().unwrap();
        match guard.get(id) {
            Some(tx) => tx.send(stream).map_err(|e| e.0),
            None => Err(stream),
        }
    }
}

/// Receiving half of a registration; unregisters on drop.
pub struct DataStreams {
    id: [u8; 16],
    pub rx: mpsc::UnboundedReceiver<RecvStream>,
    registry: DataRegistry,
}

impl Drop for DataStreams {
    fn drop(&mut self) {
        self.registry.inner.lock().unwrap().remove(&self.id);
    }
}

/// One incoming bi-directional request.
pub struct Incoming {
    pub peer: PeerConn,
    pub first: Msg,
    pub send: SendStream,
    pub recv: RecvStream,
    pub registry: DataRegistry,
}

/// Serve a connection until it closes, calling `handler` for each request.
pub async fn serve<H, F>(peer: PeerConn, handler: H) -> Result<()>
where
    H: Fn(Incoming) -> F + Send + Sync + 'static,
    F: Future<Output = Result<()>> + Send + 'static,
{
    let registry = DataRegistry::default();
    let handler = Arc::new(handler);

    // Data-stream acceptor.
    let uni_conn = peer.conn.clone();
    let uni_reg = registry.clone();
    let uni_task = tokio::spawn(async move {
        while let Ok(mut r) = uni_conn.accept_uni().await {
            let reg = uni_reg.clone();
            tokio::spawn(async move {
                let hello: Result<Option<DataHello>> =
                    match tokio::time::timeout(Duration::from_secs(10), read_msg_opt(&mut r)).await {
                        Ok(r) => r,
                        Err(_) => Ok(None),
                    };
                match hello {
                    Ok(Some(h)) => {
                        if let Err(mut s) = reg.route(&h.transfer_id, r) {
                            let _ = s.stop(VarInt::from_u32(404));
                        }
                    }
                    _ => {
                        let _ = r.stop(VarInt::from_u32(400));
                    }
                }
            });
        }
    });

    // Request acceptor.
    loop {
        let (send, mut recv) = match peer.conn.accept_bi().await {
            Ok(s) => s,
            Err(_) => break,
        };
        let peer = peer.clone();
        let registry = registry.clone();
        let handler = handler.clone();
        tokio::spawn(async move {
            let first: Msg = match read_msg(&mut recv).await {
                Ok(m) => m,
                Err(e) => {
                    tracing::debug!("bad request stream: {e:#}");
                    return;
                }
            };
            if let Err(e) = handler(Incoming { peer, first, send, recv, registry }).await {
                tracing::warn!("request failed: {e:#}");
            }
        });
    }
    uni_task.abort();
    Ok(())
}
