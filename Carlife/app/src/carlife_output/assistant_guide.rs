//! The pinned MD has the AssistantGuide protobuf but no HostCommand for it.
//! Share its traced, ordered transmitter only for the explicit parked HUD probe.
use openlife_md::{
    Chunk, frame, service,
    transport::{Receiver, Sender, Transport, WriteStart},
    wire::{AssistantGuide, Message},
};
use std::{io, sync::Arc};
use tokio::sync::{Mutex, mpsc};

pub(super) struct SharedTransport<R, W>(R, SharedTx<W>);
pub(super) struct SharedTx<W>(Arc<Mutex<W>>);

impl<R: Receiver, W: Sender> Transport for SharedTransport<R, W> {
    type Rx = R;
    type Tx = SharedTx<W>;
    fn split(self) -> (R, Self::Tx) {
        (self.0, self.1)
    }
}

impl<W: Sender> Sender for SharedTx<W> {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        self.0.lock().await.send(chunk).await
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        self.start_confirmed(chunk).await?.wait().await
    }

    async fn start_confirmed(&mut self, chunk: Chunk) -> io::Result<WriteStart> {
        self.0.lock().await.start_confirmed(chunk).await
    }
}

pub(super) fn attach<T: Transport>(
    transport: T,
    mut probes: mpsc::Receiver<AssistantGuide>,
) -> (SharedTransport<T::Rx, T::Tx>, impl Future<Output = io::Result<()>>) {
    let (rx, tx) = transport.split();
    let tx = Arc::new(Mutex::new(tx));
    let shared = SharedTransport(rx, SharedTx(tx.clone()));
    let writer = async move {
        while let Some(guide) = probes.recv().await {
            let body = frame::encode(1, service::ASSISTANT_GUIDE, 0, &guide.encode_to_vec());
            tx.lock().await.send(Chunk { channel: 1, body }).await?;
        }
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "HUD guide queue closed"))
    };
    (shared, writer)
}
