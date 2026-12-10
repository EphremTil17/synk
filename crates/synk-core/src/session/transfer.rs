//! Streaming transfers: an async sender that never holds the whole payload, and a synchronous
//! receiver state machine that validates everything a peer sends.

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;
use tracing::debug;

use crate::crypto::Sha256Stream;
use crate::error::{SynkError, SynkResult};
use crate::protocol::{ControlFrame, TransferKind, TRANSFER_CHUNK_BYTES};

use super::BulkItem;

/// Stream `total_bytes` from `reader` as Offer, in-order chunks, Complete (SHA-256 of all bytes,
/// hashed while streaming) through the bulk lane. `progress` receives the bytes sent so far.
///
/// Each chunk is read straight into the `Vec` that travels through `bulk`, so memory use is bounded
/// by the lane's capacity. If the source fails or ends early, the peer is told with `TransferCancel`.
/// To cancel from outside, abort the task running this and call `cancel_transfer`. The peer's
/// `TransferResult` arrives on the session's `incoming`.
pub async fn send_transfer<R: AsyncRead + Unpin>(
    bulk: &mpsc::Sender<BulkItem>,
    transfer_id: u64,
    kind: TransferKind,
    name: &str,
    mut reader: R,
    total_bytes: u64,
    mut progress: impl FnMut(u64),
) -> SynkResult<()> {
    push(
        bulk,
        BulkItem::Frame(ControlFrame::TransferOffer {
            transfer_id,
            kind,
            name: name.to_owned(),
            total_bytes,
        }),
    )
    .await?;

    let mut hasher = Sha256Stream::new();
    let mut sent = 0u64;
    while sent < total_bytes {
        let want = usize::try_from((total_bytes - sent).min(TRANSFER_CHUNK_BYTES as u64))
            .unwrap_or(TRANSFER_CHUNK_BYTES);
        let mut chunk = Vec::with_capacity(want);
        let mut limited = (&mut reader).take(want as u64);
        while chunk.len() < want {
            match limited.read_buf(&mut chunk).await {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) => return abandon(bulk, transfer_id, SynkError::Io(err)).await,
            }
        }
        if chunk.len() < want {
            let ended_early = std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
            return abandon(bulk, transfer_id, SynkError::Io(ended_early)).await;
        }
        hasher.update(&chunk);
        let len = chunk.len() as u64;
        push(
            bulk,
            BulkItem::Chunk {
                transfer_id,
                offset: sent,
                data: chunk,
            },
        )
        .await?;
        sent += len;
        progress(sent);
    }

    push(
        bulk,
        BulkItem::Frame(ControlFrame::TransferComplete {
            transfer_id,
            sha256: hasher.finish(),
        }),
    )
    .await
}

/// Tell the peer to drop an outgoing transfer, in order with the chunks already queued.
pub async fn cancel_transfer(bulk: &mpsc::Sender<BulkItem>, transfer_id: u64) -> SynkResult<()> {
    push(
        bulk,
        BulkItem::Frame(ControlFrame::TransferCancel { transfer_id }),
    )
    .await
}

async fn push(bulk: &mpsc::Sender<BulkItem>, item: BulkItem) -> SynkResult<()> {
    bulk.send(item).await.map_err(|_| SynkError::PeerClosed)
}

async fn abandon(
    bulk: &mpsc::Sender<BulkItem>,
    transfer_id: u64,
    err: SynkError,
) -> SynkResult<()> {
    let _ = cancel_transfer(bulk, transfer_id).await;
    Err(err)
}

/// An incoming transfer as offered by the peer.
pub struct Offer<'a> {
    pub transfer_id: u64,
    pub kind: TransferKind,
    /// Peer-supplied and untrusted: the sink must sanitize it before using it as a path.
    pub name: &'a str,
    pub total_bytes: u64,
}

/// Where incoming transfer bytes go (a temp file, an image buffer, ...). Called from the thread
/// driving the `TransferReceiver`, so blocking I/O is fine.
pub trait TransferSink {
    /// Accept or refuse the offer (receive disabled, bad name, no space, ...). An error becomes a
    /// failed `TransferResult`.
    fn begin(&mut self, offer: &Offer<'_>) -> SynkResult<()>;
    /// Append the next bytes, in order.
    fn write(&mut self, data: &[u8]) -> SynkResult<()>;
    /// End of the transfer. `ok = true` means every byte arrived and the hash matched: commit it
    /// (an error becomes a failed result, and `finish(false)` follows so partial output can be
    /// removed). `ok = false` means discard all partial data.
    fn finish(&mut self, ok: bool) -> SynkResult<()>;
}

struct Active {
    transfer_id: u64,
    total_bytes: u64,
    written: u64,
    hasher: Sha256Stream,
}

/// Validates one incoming transfer at a time and answers every offer with exactly one
/// `TransferResult`.
///
/// It enforces: offer before chunks, in-order offsets, never more than the declared size, the size
/// limit for the kind, and the SHA-256 on `TransferComplete`.
///
/// A new offer while one is active is refused (a conforming sender finishes or cancels first).
/// Frames for an unknown or already finished transfer are ignored. A failure never ends the session.
pub struct TransferReceiver<S: TransferSink> {
    sink: S,
    max_file_bytes: u64,
    max_image_bytes: u64,
    active: Option<Active>,
}

impl<S: TransferSink> TransferReceiver<S> {
    pub const fn new(sink: S, max_file_bytes: u64, max_image_bytes: u64) -> Self {
        Self {
            sink,
            max_file_bytes,
            max_image_bytes,
            active: None,
        }
    }

    pub fn active_id(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.transfer_id)
    }

    /// Feed one received frame. Returns the frame to send back to the peer, if any (send it on the
    /// session's `hi` lane). Frames that are not transfer frames are ignored.
    pub fn handle(&mut self, frame: &ControlFrame) -> Option<ControlFrame> {
        match frame {
            ControlFrame::TransferOffer {
                transfer_id,
                kind,
                name,
                total_bytes,
            } => self.offer(&Offer {
                transfer_id: *transfer_id,
                kind: *kind,
                name,
                total_bytes: *total_bytes,
            }),
            ControlFrame::TransferChunk {
                transfer_id,
                offset,
                data,
            } => self.chunk(*transfer_id, *offset, data),
            ControlFrame::TransferComplete {
                transfer_id,
                sha256,
            } => self.complete(*transfer_id, sha256),
            ControlFrame::TransferCancel { transfer_id } => {
                if self.active_id() == Some(*transfer_id) {
                    Some(self.fail(*transfer_id, "cancelled"))
                } else {
                    debug!("ignoring cancel for unknown transfer {transfer_id}");
                    None
                }
            }
            _ => None,
        }
    }

    /// Abort the active transfer locally (the user cancelled it): discards partial data and returns
    /// the `TransferCancel` that tells the sender to stop. No `TransferResult` is sent for it; the
    /// `TransferCancel` is the answer to that offer.
    pub fn cancel(&mut self) -> Option<ControlFrame> {
        let transfer_id = self.active_id()?;
        self.discard();
        Some(ControlFrame::TransferCancel { transfer_id })
    }

    /// An accepted offer is not answered yet: its one result is sent when the transfer ends.
    fn offer(&mut self, offer: &Offer<'_>) -> Option<ControlFrame> {
        let id = offer.transfer_id;
        if self.active_id() == Some(id) {
            // A second offer for the running id would otherwise earn that id two results.
            return Some(self.fail(id, "duplicate offer"));
        }
        let refusal = if self.active.is_some() {
            "another transfer is in progress".to_owned()
        } else if offer.total_bytes > self.limit(offer.kind) {
            "size over limit".to_owned()
        } else if let Err(err) = self.sink.begin(offer) {
            reason_of(&err)
        } else {
            self.active = Some(Active {
                transfer_id: id,
                total_bytes: offer.total_bytes,
                written: 0,
                hasher: Sha256Stream::new(),
            });
            return None;
        };
        Some(ControlFrame::transfer_result(id, false, &refusal))
    }

    const fn limit(&self, kind: TransferKind) -> u64 {
        match kind {
            TransferKind::File => self.max_file_bytes,
            TransferKind::ClipboardImage => self.max_image_bytes,
        }
    }

    fn chunk(&mut self, transfer_id: u64, offset: u64, data: &[u8]) -> Option<ControlFrame> {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|a| a.transfer_id == transfer_id)
        else {
            debug!("ignoring chunk for unknown transfer {transfer_id}");
            return None;
        };
        if offset != active.written {
            return Some(self.fail(transfer_id, "out-of-order chunk"));
        }
        if data.len() as u64 > active.total_bytes - active.written {
            return Some(self.fail(transfer_id, "data exceeds declared size"));
        }
        if let Err(err) = self.sink.write(data) {
            return Some(self.fail(transfer_id, &reason_of(&err)));
        }
        active.hasher.update(data);
        active.written += data.len() as u64;
        None
    }

    fn complete(&mut self, transfer_id: u64, sha256: &[u8; 32]) -> Option<ControlFrame> {
        let Some(active) = self.active.take_if(|a| a.transfer_id == transfer_id) else {
            debug!("ignoring completion of unknown transfer {transfer_id}");
            return None;
        };
        let failure = if active.written != active.total_bytes {
            Some("incomplete transfer".to_owned())
        } else if active.hasher.finish() != *sha256 {
            Some("hash mismatch".to_owned())
        } else {
            self.sink.finish(true).err().map(|err| reason_of(&err))
        };
        Some(match failure {
            None => ControlFrame::transfer_result(transfer_id, true, ""),
            Some(reason) => {
                let _ = self.sink.finish(false);
                ControlFrame::transfer_result(transfer_id, false, &reason)
            }
        })
    }

    fn fail(&mut self, transfer_id: u64, reason: &str) -> ControlFrame {
        self.discard();
        ControlFrame::transfer_result(transfer_id, false, reason)
    }

    fn discard(&mut self) {
        if self.active.take().is_some() {
            let _ = self.sink.finish(false);
        }
    }
}

impl<S: TransferSink> Drop for TransferReceiver<S> {
    fn drop(&mut self) {
        self.discard();
    }
}

/// A short reason for the peer; never includes OS error text, which can name local paths.
fn reason_of(err: &SynkError) -> String {
    match err {
        SynkError::Io(e) if e.kind() == std::io::ErrorKind::StorageFull => "disk full".into(),
        SynkError::Io(_) => "i/o error".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    use crate::crypto::sha256;

    use super::*;

    #[derive(Default)]
    struct Log {
        begun: Vec<(TransferKind, String, u64)>,
        data: Vec<u8>,
        finished: Vec<bool>,
        refuse_begin: bool,
        fail_write_with: Option<std::io::ErrorKind>,
    }

    #[derive(Clone, Default)]
    struct MockSink(Arc<Mutex<Log>>);

    #[expect(
        clippy::significant_drop_tightening,
        reason = "each mock method holds the log guard for its whole short body"
    )]
    impl TransferSink for MockSink {
        fn begin(&mut self, offer: &Offer<'_>) -> SynkResult<()> {
            let mut log = self.0.lock().unwrap();
            if log.refuse_begin {
                return Err(SynkError::Config("receive disabled".into()));
            }
            log.begun
                .push((offer.kind, offer.name.to_owned(), offer.total_bytes));
            Ok(())
        }
        fn write(&mut self, data: &[u8]) -> SynkResult<()> {
            let mut log = self.0.lock().unwrap();
            if let Some(kind) = log.fail_write_with {
                return Err(SynkError::Io(kind.into()));
            }
            log.data.extend_from_slice(data);
            Ok(())
        }
        fn finish(&mut self, ok: bool) -> SynkResult<()> {
            self.0.lock().unwrap().finished.push(ok);
            Ok(())
        }
    }

    const MB: u64 = 1024 * 1024;

    fn receiver() -> (TransferReceiver<MockSink>, MockSink) {
        let sink = MockSink::default();
        (TransferReceiver::new(sink.clone(), 100 * MB, 8 * MB), sink)
    }

    fn offer(id: u64, total: u64) -> ControlFrame {
        ControlFrame::TransferOffer {
            transfer_id: id,
            kind: TransferKind::File,
            name: "a.bin".into(),
            total_bytes: total,
        }
    }

    fn chunk(id: u64, offset: u64, data: &[u8]) -> ControlFrame {
        ControlFrame::TransferChunk {
            transfer_id: id,
            offset,
            data: data.to_vec(),
        }
    }

    fn complete(id: u64, all: &[u8]) -> ControlFrame {
        ControlFrame::TransferComplete {
            transfer_id: id,
            sha256: sha256(all),
        }
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "mirrors the `Option` the receiver returns, so it compares directly"
    )]
    fn result(id: u64, ok: bool, reason: &str) -> Option<ControlFrame> {
        Some(ControlFrame::transfer_result(id, ok, reason))
    }

    #[tokio::test]
    async fn five_mib_roundtrip_passes_the_hash_check_with_one_result() {
        let payload: Vec<u8> = (0..5 * usize::try_from(MB).unwrap())
            .map(|i| u8::try_from(i * 31 % 251).unwrap())
            .collect();
        let (bulk_tx, mut bulk_rx) = mpsc::channel(8);
        let source = payload.clone();
        let sender = tokio::spawn(async move {
            let mut last = 0;
            send_transfer(
                &bulk_tx,
                7,
                TransferKind::File,
                "big.bin",
                Cursor::new(source),
                5 * MB,
                |sent| {
                    assert!(sent > last);
                    last = sent;
                },
            )
            .await
            .unwrap();
            last
        });

        let (mut rx, sink) = receiver();
        let mut replies = Vec::new();
        let mut chunk_sizes = Vec::new();
        while let Some(item) = bulk_rx.recv().await {
            let frame = match item {
                BulkItem::Frame(frame) => frame,
                BulkItem::Chunk {
                    transfer_id,
                    offset,
                    data,
                } => {
                    chunk_sizes.push(data.len());
                    ControlFrame::TransferChunk {
                        transfer_id,
                        offset,
                        data,
                    }
                }
            };
            replies.extend(rx.handle(&frame));
        }
        assert_eq!(sender.await.unwrap(), 5 * MB);
        assert_eq!(replies, vec![result(7, true, "").unwrap()]);
        let log = sink.0.lock().unwrap();
        assert_eq!(log.data, payload);
        assert_eq!(log.finished, vec![true]);
        assert!(chunk_sizes[..chunk_sizes.len() - 1]
            .iter()
            .all(|&n| n == TRANSFER_CHUNK_BYTES));
    }

    #[tokio::test]
    async fn empty_transfer_is_offer_then_complete() {
        let (bulk_tx, mut bulk_rx) = mpsc::channel(8);
        send_transfer(
            &bulk_tx,
            1,
            TransferKind::File,
            "e",
            Cursor::new(Vec::new()),
            0,
            |_| {},
        )
        .await
        .unwrap();
        drop(bulk_tx);
        let (mut rx, _) = receiver();
        let mut replies = Vec::new();
        while let Some(BulkItem::Frame(frame)) = bulk_rx.recv().await {
            replies.extend(rx.handle(&frame));
        }
        assert_eq!(replies, vec![result(1, true, "").unwrap()]);
    }

    #[tokio::test]
    async fn sender_that_runs_dry_cancels_the_transfer() {
        let (bulk_tx, mut bulk_rx) = mpsc::channel(64);
        let err = send_transfer(
            &bulk_tx,
            3,
            TransferKind::File,
            "s",
            Cursor::new(vec![1u8; 100]),
            200,
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SynkError::Io(_)));
        drop(bulk_tx);
        let mut last = None;
        while let Some(item) = bulk_rx.recv().await {
            last = Some(item);
        }
        assert!(matches!(
            last,
            Some(BulkItem::Frame(ControlFrame::TransferCancel {
                transfer_id: 3
            }))
        ));
    }

    #[test]
    fn hash_mismatch_fails_the_transfer() {
        let (mut rx, sink) = receiver();
        assert_eq!(rx.handle(&offer(1, 4)), None);
        assert_eq!(rx.handle(&chunk(1, 0, b"abcd")), None);
        assert_eq!(
            rx.handle(&complete(1, b"abcX")),
            result(1, false, "hash mismatch")
        );
        assert_eq!(sink.0.lock().unwrap().finished, vec![false]);
        assert_eq!(rx.active_id(), None);
    }

    #[test]
    fn out_of_order_chunk_fails_and_later_frames_are_ignored() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 8));
        assert_eq!(
            rx.handle(&chunk(1, 4, b"abcd")),
            result(1, false, "out-of-order chunk")
        );
        assert_eq!(
            rx.handle(&chunk(1, 0, b"abcd")),
            None,
            "chunk after failure"
        );
        assert_eq!(rx.handle(&complete(1, b"abcd")), None, "no second result");
        let log = sink.0.lock().unwrap();
        assert_eq!(log.data, []);
        assert_eq!(log.finished, vec![false]);
    }

    #[test]
    fn repeated_offset_is_out_of_order_too() {
        let (mut rx, _) = receiver();
        rx.handle(&offer(1, 8));
        assert_eq!(rx.handle(&chunk(1, 0, b"ab")), None);
        assert_eq!(
            rx.handle(&chunk(1, 0, b"ab")),
            result(1, false, "out-of-order chunk")
        );
    }

    #[test]
    fn overflow_past_the_declared_size_is_not_written() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        assert_eq!(rx.handle(&chunk(1, 0, b"123456")), None);
        assert_eq!(
            rx.handle(&chunk(1, 6, b"789012")),
            result(1, false, "data exceeds declared size")
        );
        let log = sink.0.lock().unwrap();
        assert_eq!(
            log.data, b"123456",
            "the overflowing chunk must not reach the sink"
        );
        assert_eq!(log.finished, vec![false]);
    }

    #[test]
    fn complete_before_all_bytes_arrived_fails() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        rx.handle(&chunk(1, 0, b"12345"));
        assert_eq!(
            rx.handle(&complete(1, b"12345")),
            result(1, false, "incomplete transfer")
        );
        assert_eq!(sink.0.lock().unwrap().finished, vec![false]);
    }

    #[test]
    fn offers_over_the_limit_are_refused_without_touching_the_sink() {
        let (mut rx, sink) = receiver();
        assert_eq!(
            rx.handle(&offer(1, 100 * MB + 1)),
            result(1, false, "size over limit")
        );
        let image = ControlFrame::TransferOffer {
            transfer_id: 2,
            kind: TransferKind::ClipboardImage,
            name: "clip.png".into(),
            total_bytes: 8 * MB + 1,
        };
        assert_eq!(rx.handle(&image), result(2, false, "size over limit"));
        assert_eq!(sink.0.lock().unwrap().begun, []);
        assert_eq!(rx.active_id(), None);
        // Exactly at the limit is accepted.
        assert_eq!(rx.handle(&offer(3, 100 * MB)), None);
        assert_eq!(sink.0.lock().unwrap().begun.len(), 1);
    }

    #[test]
    fn cancel_mid_transfer_discards_data_and_answers_once() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        rx.handle(&chunk(1, 0, b"12345"));
        assert_eq!(
            rx.handle(&ControlFrame::TransferCancel { transfer_id: 1 }),
            result(1, false, "cancelled")
        );
        assert_eq!(sink.0.lock().unwrap().finished, vec![false]);
        assert_eq!(rx.handle(&chunk(1, 5, b"67890")), None);
        assert_eq!(rx.handle(&complete(1, b"1234567890")), None);
        assert_eq!(
            sink.0.lock().unwrap().finished,
            vec![false],
            "finish runs once"
        );
    }

    #[test]
    fn local_cancel_tells_the_sender_and_discards() {
        let (mut rx, sink) = receiver();
        assert_eq!(rx.cancel(), None);
        rx.handle(&offer(5, 10));
        assert_eq!(
            rx.cancel(),
            Some(ControlFrame::TransferCancel { transfer_id: 5 })
        );
        assert_eq!(sink.0.lock().unwrap().finished, vec![false]);
        assert_eq!(rx.active_id(), None);
    }

    #[test]
    fn dropping_the_receiver_discards_an_active_transfer() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 10));
        rx.handle(&chunk(1, 0, b"12345"));
        drop(rx);
        assert_eq!(sink.0.lock().unwrap().finished, vec![false]);

        let (rx, sink) = receiver();
        drop(rx);
        assert_eq!(sink.0.lock().unwrap().finished, []);
    }

    #[test]
    fn frames_for_unknown_transfers_are_ignored_and_the_receiver_keeps_working() {
        let (mut rx, sink) = receiver();
        assert_eq!(rx.handle(&chunk(99, 0, b"zz")), None);
        assert_eq!(rx.handle(&complete(99, b"zz")), None);
        assert_eq!(
            rx.handle(&ControlFrame::TransferCancel { transfer_id: 99 }),
            None
        );
        assert_eq!(rx.handle(&ControlFrame::Ping { timestamp_us: 1 }), None);

        rx.handle(&offer(1, 2));
        assert_eq!(
            rx.handle(&chunk(2, 0, b"zz")),
            None,
            "other id while active"
        );
        assert_eq!(rx.handle(&chunk(1, 0, b"ab")), None);
        assert_eq!(rx.handle(&complete(1, b"ab")), result(1, true, ""));
        assert_eq!(sink.0.lock().unwrap().data, b"ab");
    }

    #[test]
    fn a_second_offer_is_refused_and_the_active_transfer_continues() {
        let (mut rx, _) = receiver();
        rx.handle(&offer(1, 2));
        assert_eq!(
            rx.handle(&offer(2, 2)),
            result(2, false, "another transfer is in progress")
        );
        assert_eq!(rx.active_id(), Some(1));
        rx.handle(&chunk(1, 0, b"ab"));
        assert_eq!(rx.handle(&complete(1, b"ab")), result(1, true, ""));
        assert_eq!(rx.handle(&offer(3, 0)), None);
    }

    #[test]
    fn a_repeated_offer_for_the_active_id_fails_it_with_one_result() {
        let (mut rx, sink) = receiver();
        rx.handle(&offer(1, 4));
        rx.handle(&chunk(1, 0, b"ab"));
        assert_eq!(rx.handle(&offer(1, 4)), result(1, false, "duplicate offer"));
        assert_eq!(rx.active_id(), None);
        assert_eq!(rx.handle(&complete(1, b"abcd")), None);
        assert_eq!(sink.0.lock().unwrap().finished, vec![false]);
    }

    #[test]
    fn sink_failures_become_short_failed_results() {
        let (mut rx, sink) = receiver();
        sink.0.lock().unwrap().refuse_begin = true;
        assert_eq!(
            rx.handle(&offer(1, 4)),
            result(1, false, "configuration error: receive disabled")
        );
        sink.0.lock().unwrap().refuse_begin = false;

        rx.handle(&offer(2, 4));
        sink.0.lock().unwrap().fail_write_with = Some(std::io::ErrorKind::StorageFull);
        assert_eq!(
            rx.handle(&chunk(2, 0, b"abcd")),
            result(2, false, "disk full")
        );
        assert_eq!(sink.0.lock().unwrap().finished, vec![false]);
    }
}
