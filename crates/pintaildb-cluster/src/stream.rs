//! The frames of an exchange between processes: [`serve`] gives those a worker wrote, [`pump`] puts them into the
//! exchange of the process that reads them.

use crate::service::{FrameStream, Peer, reason};
use crate::wire::StreamTicket;
use arrow_flight::FlightData;
use bytes::Bytes;
use pintaildb_common::{Result, vector::codec::EncodedFrame};
use pintaildb_core::execution::exchange::{ExchangeId, ExchangeTransport, Fetch, Frame};
use std::sync::Arc;
use std::time::Duration;
use tonic::{Code, Status};

/// How long a wait lasts before it looks again whether it still makes sense.
pub(crate) const WAIT_SLICE: Duration = Duration::from_millis(10);

/// How many frames wait between the exchange and the connection, whose window holds more.
const FRAMES_AHEAD: usize = 2;

/// The bytes of a frame that the exchange shares.
struct FrameBytes(Arc<EncodedFrame>);

impl AsRef<[u8]> for FrameBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0.bytes
    }
}

fn to_flight(frame: Frame) -> std::result::Result<FlightData, Status> {
    let Frame::Encoded(frame) = frame else {
        return Err(Status::internal("a frame between processes that is not encoded"));
    };
    Ok(FlightData {
        flight_descriptor: None,
        data_header: Bytes::new(),
        app_metadata: Bytes::copy_from_slice(&frame.rows.to_le_bytes()),
        data_body: Bytes::from_owner(FrameBytes(frame)),
    })
}

fn from_flight(data: FlightData) -> std::result::Result<Frame, Status> {
    let rows: [u8; 8] = data
        .app_metadata
        .as_ref()
        .try_into()
        .map_err(|_| Status::internal("a frame without its number of rows"))?;
    Ok(Frame::Encoded(Arc::new(EncodedFrame {
        bytes: data.data_body.into(),
        rows: u64::from_le_bytes(rows),
    })))
}

/// The frames of partition `partition` of exchange `id`, until the exchange has finished. `served` is called once
/// they were all taken. A reader that goes away early still lets the producers end: the rest is dropped.
pub(crate) fn serve(
    transport: Arc<dyn ExchangeTransport>,
    id: ExchangeId,
    partition: usize,
    served: impl FnOnce() + Send + 'static,
) -> FrameStream {
    let (sender, receiver) = tokio::sync::mpsc::channel(FRAMES_AHEAD);
    tokio::task::spawn_blocking(move || {
        let mut sequence = 0;
        loop {
            let frame = match transport.fetch(id, partition, sequence) {
                Ok(Fetch::Frame(frame)) => frame,
                Ok(Fetch::Finished) => break,
                Ok(Fetch::NotReady) => {
                    transport.wait_readable(id, partition, sequence, WAIT_SLICE);
                    continue;
                }
                Err(error) => {
                    let _ = sender.blocking_send(Err(Status::aborted(error.message)));
                    return;
                }
            };
            let _ = sender.blocking_send(to_flight(frame));
            if transport.acknowledge(id, partition, sequence).is_err() {
                // the exchange failed meanwhile, as the next fetch says
                continue;
            }
            sequence += 1;
        }
        // the stream ends once the receiver has what was sent
        drop(sender);
        served();
    });
    Box::pin(futures::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|frame| (frame, receiver))
    }))
}

/// Takes the frames of `ticket` from `peer` and puts them into partition `partition` of exchange `id` of `into`, as
/// it has room, then ends `producers` of its producers. A stream that fails fails the exchange; `broken` is told
/// before that of one that broke, rather than say that the fragments behind it failed.
pub(crate) async fn pump(
    peer: Peer,
    ticket: StreamTicket,
    into: Arc<dyn ExchangeTransport>,
    id: ExchangeId,
    partition: usize,
    producers: usize,
    broken: impl Fn(&str) + Send + Sync,
) -> Result<()> {
    let failed = |status: Status| {
        let why = reason(&status);
        // what `serve` says of an exchange that failed
        if status.code() != Code::Aborted {
            broken(&why);
        }
        into.fail(id, &why);
        // what the exchange's readers get, and so an echo of the failure of the fragment behind the stream
        into.fetch(id, partition, u64::MAX)
            .err()
            .unwrap_or_else(|| crate::io_error(why))
    };
    let mut frames = peer.frames(&ticket).await.map_err(failed)?;
    while let Some(data) = frames.message().await.map_err(failed)? {
        if !into.push(id, partition, from_flight(data).map_err(failed)?)? {
            while !into.wait_writable(id, Duration::ZERO) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }
    for _ in 0..producers {
        into.producer_done(id)?;
    }
    Ok(())
}
