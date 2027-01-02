//! Owned in-memory peer: stream begins after SecurityResult=0. This tests
//! the graphics handoff only, never authenticates or opens a remote socket.
use super::*;
use crate::Screen;
use std::time::Duration;
use tokio::io::{duplex, DuplexStream};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(2);

async fn open() -> (VncClient, DuplexStream) {
    open_mode(false).await
}

async fn open_mode(timed: bool) -> (VncClient, DuplexStream) {
    let (stream, mut peer) = duplex(4096);
    let peer_setup = async move {
        // No replay of greeting/security/VNC challenge; first byte is ClientInit.
        assert_eq!(peer.read_u8().await.unwrap(), 1);
        peer.write_u16(2).await.unwrap();
        peer.write_u16(2).await.unwrap();
        peer.write_all(&Vec::<u8>::from(PixelFormat::bgra()))
            .await
            .unwrap();
        peer.write_u32(0).await.unwrap();
        let mut pf = [0; 20];
        peer.read_exact(&mut pf).await.unwrap();
        assert_eq!(&pf[..4], &[0; 4]);
        assert_eq!(&pf[4..], Vec::<u8>::from(PixelFormat::bgra()).as_slice());
        let mut encodings = [0; 8];
        peer.read_exact(&mut encodings).await.unwrap();
        assert_eq!(encodings, [2, 0, 0, 1, 0, 0, 0, 0]);
        let mut request = [0; 10];
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [3, 0, 0, 0, 0, 0, 0, 2, 0, 2]);
        peer
    };
    let (client, peer) = timeout(WAIT, async {
        tokio::join!(
            async {
                if timed {
                    VncClient::from_authenticated_raw_stream_with_update_start(stream).await
                } else {
                    VncClient::from_authenticated_raw_stream(stream).await
                }
            },
            peer_setup
        )
    })
    .await
    .unwrap();
    (client.unwrap(), peer)
}

fn raw_rect(x: u16, y: u16, width: u16, height: u16, encoding: i32) -> Vec<u8> {
    let mut data = Vec::new();
    for field in [x, y, width, height] {
        data.extend_from_slice(&field.to_be_bytes());
    }
    data.extend_from_slice(&encoding.to_be_bytes());
    data
}

fn raw_update() -> Vec<u8> {
    let mut update = vec![0, 0, 0, 1];
    update.extend(raw_rect(0, 0, 2, 2, 0));
    update.extend(0_u8..16);
    update
}

#[tokio::test]
async fn strict_timed_raw_marker_precedes_even_partial_header() {
    let (client, mut peer) = open_mode(true).await;
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::SetResolution(_)
    ));
    assert!(timeout(Duration::from_millis(50), client.recv_event())
        .await
        .is_err());
    let before = tokio::time::Instant::now();
    peer.write_u8(0).await.unwrap(); // only type; no padding/rectangle count
    let marker = timeout(WAIT, client.recv_event_with_lease())
        .await
        .unwrap()
        .unwrap();
    let (event, lease) = marker.into_parts();
    assert!(lease.is_none());
    assert!(matches!(event, VncEvent::StrictRawUpdateStarted(stamp)
        if stamp >= before && stamp <= tokio::time::Instant::now()));
    assert!(timeout(Duration::from_millis(50), client.recv_event())
        .await
        .is_err());
    let update = raw_update();
    peer.write_all(&update[1..]).await.unwrap();
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::RawImage(_, _)
    ));
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::FramebufferUpdateComplete
    ));
    // A lease-expired refresh is never admitted; only the subsequent
    // reviewed live refresh can send its single incremental wire request.
    assert!(client
        .refresh_strict_raw(tokio::time::Instant::now(), || true)
        .await
        .is_err());
    assert!(timeout(Duration::from_millis(50), peer.read_u8())
        .await
        .is_err());
    client
        .refresh_strict_raw(tokio::time::Instant::now() + WAIT, || true)
        .await
        .unwrap();
    let mut request = [0; 10];
    peer.read_exact(&mut request).await.unwrap();
    assert_eq!(request, [3, 1, 0, 0, 0, 0, 0, 2, 0, 2]);

    // Empty update still carries its own ordered marker then completion.
    let before_empty = tokio::time::Instant::now();
    peer.write_all(&[0, 0, 0, 0]).await.unwrap();
    assert!(
        matches!(client.recv_event().await.unwrap(), VncEvent::StrictRawUpdateStarted(stamp)
        if stamp >= before_empty)
    );
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::FramebufferUpdateComplete
    ));
    assert!(timeout(Duration::from_millis(50), client.recv_event())
        .await
        .is_err());
    client.close_and_join_raw_workers().await.unwrap();
}

#[tokio::test]
async fn strict_timed_raw_rejects_unsupported_kind_before_reading_body() {
    let (client, mut peer) = open_mode(true).await;
    assert!(matches!(
        client.recv_event().await.unwrap(),
        VncEvent::SetResolution(_)
    ));
    peer.write_u8(3).await.unwrap(); // clipboard; intentionally omit the rest
    assert!(matches!(
        timeout(WAIT, client.recv_event()).await.unwrap().unwrap(),
        VncEvent::Error(_)
    ));
    client.close_and_join_raw_workers().await.unwrap();
}

#[tokio::test]
async fn owned_stream_clientinit_only_and_exact_raw_frame_with_lease() {
    let (client, mut peer) = open().await;
    assert!(matches!(
        timeout(WAIT, client.recv_event()).await.unwrap().unwrap(),
        VncEvent::SetResolution(Screen {
            width: 2,
            height: 2
        })
    ));
    peer.write_all(&raw_update()).await.unwrap();
    let (event, lease) = timeout(WAIT, client.recv_event_with_lease())
        .await
        .unwrap()
        .unwrap()
        .into_parts();
    assert!(
        matches!(event, VncEvent::RawImage(Rect {x:0,y:0,width:2,height:2}, ref pixels) if pixels == &(0_u8..16).collect::<Vec<u8>>())
    );
    let lease = lease.unwrap();
    assert_eq!(lease.bytes(), 16);
    assert_eq!(lease.metrics().snapshot().current_bytes, 16);
    drop(event);
    drop(lease);
    assert!(matches!(
        timeout(WAIT, client.recv_event()).await.unwrap().unwrap(),
        VncEvent::FramebufferUpdateComplete
    ));
    client.close().await.unwrap();
    assert_eq!(
        timeout(WAIT, peer.read(&mut [0])).await.unwrap().unwrap(),
        0
    );
}

#[tokio::test]
async fn caps_reject_initial_dimensions_and_name_before_payload() {
    for (w, h, name_len) in [
        (2049, 1200, None),
        (2048, 1201, None),
        (0, 1, None),
        (2, 2, Some(4097)),
    ] {
        let (stream, mut peer) = duplex(256);
        let bad_peer = async move {
            assert_eq!(peer.read_u8().await.unwrap(), 1);
            peer.write_u16(w).await.unwrap();
            peer.write_u16(h).await.unwrap();
            if let Some(length) = name_len {
                peer.write_all(&Vec::<u8>::from(PixelFormat::bgra()))
                    .await
                    .unwrap();
                peer.write_u32(length).await.unwrap();
            }
            // No name bytes, frame payload, or extra greeting provided.
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        };
        let (client, ()) = timeout(WAIT, async {
            tokio::join!(VncClient::from_authenticated_raw_stream(stream), bad_peer)
        })
        .await
        .unwrap();
        assert!(client.is_err());
    }
}

#[tokio::test]
async fn rejects_unadvertised_bounds_count_and_whole_update_budget_before_payload() {
    let mut unsupported = vec![0, 0, 0, 1];
    unsupported.extend(raw_rect(0, 0, 2, 2, 7));
    let mut outside = vec![0, 0, 0, 1];
    outside.extend(raw_rect(1, 0, 2, 2, 0));
    let too_many = vec![0, 0, 1, 1]; // 257 rectangles, cap 256.
    let mut repetitive = vec![0, 0, 0, 3];
    for _ in 0..2 {
        repetitive.extend(raw_rect(0, 0, 2, 2, 0));
        repetitive.extend([0; 16]);
    }
    repetitive.extend(raw_rect(0, 0, 2, 2, 0)); // No third payload: must reject before read.
    for (bad, raw_before_error) in [
        (unsupported, 0),
        (outside, 0),
        (too_many, 0),
        (repetitive, 2),
    ] {
        let (client, mut peer) = open().await;
        assert!(matches!(
            client.recv_event().await.unwrap(),
            VncEvent::SetResolution(_)
        ));
        peer.write_all(&bad).await.unwrap();
        let seen = timeout(WAIT, async {
            let mut seen = 0;
            loop {
                match client.recv_event_with_lease().await.unwrap().into_parts().0 {
                    VncEvent::RawImage(_, _) => seen += 1,
                    VncEvent::Error(_) => break seen,
                    VncEvent::FramebufferUpdateComplete => panic!("malformed update completed"),
                    other => panic!("unexpected event {other:?}"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(seen, raw_before_error);
        assert_eq!(
            timeout(WAIT, peer.read(&mut [0])).await.unwrap().unwrap(),
            0
        );
        client.close().await.unwrap();
    }
}

#[tokio::test]
async fn cancel_initialization_drops_owned_stream_without_starting_decoder() {
    let (stream, mut peer) = duplex(256);
    let cancelled = timeout(
        Duration::from_millis(100),
        VncClient::from_authenticated_raw_stream(stream),
    );
    let probe = async {
        assert_eq!(peer.read_u8().await.unwrap(), 1);
        // Deliberately withhold ServerInit; no credentials or repeat ClientInit.
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(cancelled, probe) })
        .await
        .unwrap();
    assert!(result.is_err());
}

#[tokio::test]
async fn close_releases_peer_even_when_decoded_output_is_full() {
    let (client, mut peer) = open().await;
    // SetResolution is still undrained. The next RawImage fills capacity=2,
    // and decoder cannot queue completion until consumer drains it.
    peer.write_all(&raw_update()).await.unwrap();
    timeout(WAIT, async {
        loop {
            if client.output_ch.lock().await.len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    timeout(WAIT, client.close()).await.unwrap().unwrap();
    assert!(matches!(
        client.input(X11Event::Refresh).await,
        Err(VncError::ClientNotRunning)
    ));
    assert_eq!(
        timeout(WAIT, peer.read(&mut [0])).await.unwrap().unwrap(),
        0
    );
    // Queued events may remain; do not render after owner retirement.
    timeout(WAIT, async {
        while client.recv_event_with_lease().await.is_ok() {}
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn strict_raw_join_stops_both_tasks_and_drains_queued_pixel_leases() {
    let (client, mut peer) = open().await;
    assert!(matches!(
        client.recv_event_with_lease().await.unwrap().event(),
        VncEvent::SetResolution(_)
    ));
    peer.write_all(&raw_update()).await.unwrap();
    let (event, lease) = timeout(WAIT, client.recv_event_with_lease())
        .await
        .unwrap()
        .unwrap()
        .into_parts();
    let metrics = lease.as_ref().unwrap().metrics();
    drop(event);
    drop(lease);
    // Send a second update while the event consumer is idle. This can
    // fill the bounded queue, which must not prevent stop or join.
    peer.write_all(&raw_update()).await.unwrap();
    timeout(WAIT, async {
        while metrics.snapshot().current_bytes == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    timeout(WAIT, client.close_and_join_raw_workers())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(metrics.snapshot().current_bytes, 0);
    assert!(client.recv_event_with_lease().await.is_err());
    assert_eq!(
        timeout(WAIT, peer.read(&mut [0])).await.unwrap().unwrap(),
        0
    );
    // Consumed join proof cannot be replayed.
    assert!(client.close_and_join_raw_workers().await.is_err());
}

#[tokio::test]
async fn strict_raw_join_waits_for_decoder_after_partial_rectangle() {
    let (client, mut peer) = open().await;
    assert!(matches!(
        client.recv_event_with_lease().await.unwrap().event(),
        VncEvent::SetResolution(_)
    ));
    let mut partial = vec![0, 0, 0, 1];
    partial.extend(raw_rect(0, 0, 2, 2, 0));
    partial.extend([0; 8]);
    peer.write_all(&partial).await.unwrap();
    // Decoder can be blocked reading the remainder and network can be
    // blocked on socket read. No peer shutdown is necessary before join.
    timeout(WAIT, client.close_and_join_raw_workers())
        .await
        .unwrap()
        .unwrap();
    assert!(client.recv_event_with_lease().await.is_err());
    assert_eq!(
        timeout(WAIT, peer.read(&mut [0])).await.unwrap().unwrap(),
        0
    );
}

#[test]
fn reviewed_ascii_text_validation_is_bounded_and_exact() {
    for bad in ["", "a\n", "a\r", "\t", "\0", "\u{7f}", "é", "中"] {
        assert!(ReviewedAsciiText::from_reviewed_text(bad.into()).is_err());
    }
    assert!(ReviewedAsciiText::from_reviewed_text("x".repeat(1025)).is_err());
    assert!(ReviewedAsciiText::from_reviewed_text("x".repeat(1024)).is_ok());
}

#[tokio::test]
async fn strict_raw_text_has_exact_ascii_wire_and_no_generic_bypass() {
    let (client, mut peer) = open().await;
    let deadline = tokio::time::Instant::now() + WAIT;
    for result in [
        client
            .input(X11Event::CopyText("invalid generic route".into()))
            .await,
        client
            .input_strict_raw(
                X11Event::CopyText("invalid strict route".into()),
                deadline,
                || true,
            )
            .await,
        client
            .send_reviewed_ascii_text_strict_raw(
                ReviewedAsciiText::from_reviewed_text("denied".into()).unwrap(),
                deadline,
                || false,
            )
            .await,
    ] {
        assert!(matches!(result, Err(VncError::ClientNotRunning)));
    }
    assert!(timeout(Duration::from_millis(50), peer.read_u8())
        .await
        .is_err());
    // Synthetic lease only; this vendor test does not certify an actual UI review.
    client
        .send_reviewed_ascii_text_strict_raw(
            ReviewedAsciiText::from_reviewed_text("a Z~".into()).unwrap(),
            deadline,
            || true,
        )
        .await
        .unwrap();
    let mut wire = [0; 12];
    timeout(WAIT, peer.read_exact(&mut wire))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&wire, b"\x06\0\0\0\0\0\0\x04a Z~");
    assert!(timeout(Duration::from_millis(50), peer.read_u8())
        .await
        .is_err());
    client.close_and_join_raw_workers().await.unwrap();
}

#[tokio::test]
async fn reviewed_ascii_text_guard_denies_next_partial_write_and_flush() {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    // Deterministically revoke from inside the first underlying poll after
    // accepting some bytes. The next wrapper poll must not reach the stream.
    // This also models revocation just after a complete write, before flush.
    struct RevokeOnWrite {
        live: Arc<AtomicBool>,
        partial: bool,
        accepted: usize,
        writes: usize,
        flushes: usize,
    }

    impl AsyncWrite for RevokeOnWrite {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.writes += 1;
            let count = if self.partial {
                1.min(bytes.len())
            } else {
                bytes.len()
            };
            self.accepted += count;
            self.live.store(false, Ordering::Release);
            Poll::Ready(Ok(count))
        }

        fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flushes += 1;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            panic!("strict writer must not shut down transport")
        }
    }

    for partial in [false, true] {
        let live = Arc::new(AtomicBool::new(true));
        let mut stream = RevokeOnWrite {
            live: Arc::clone(&live),
            partial,
            accepted: 0,
            writes: 0,
            flushes: 0,
        };
        let bytes = b"\x06\0\0\0\0\0\0\x03a z";
        let check_live = || live.load(Ordering::Acquire);
        {
            let mut writer = GuardedStrictWriter {
                stream: &mut stream,
                live: &check_live,
                deadline: tokio::time::Instant::now() + WAIT,
            };
            if partial {
                let error = writer.write_all(bytes).await.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            } else {
                writer.write_all(bytes).await.unwrap();
            }
            let error = writer.flush().await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        assert_eq!(stream.writes, 1);
        assert_eq!(stream.flushes, 0);
        assert_eq!(stream.accepted, if partial { 1 } else { bytes.len() });
    }
}
