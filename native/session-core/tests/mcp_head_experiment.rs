//! Pure bridge proof: actual parsed heads still require actual policy admission.
use session_core::{
    mcp_head_experiment::{HeadCollector, HeadProgress},
    mcp_managed::{ManagedReview, PolicyError},
    mcp_protocol::{ConnectionProjection, SnapshotReview},
};
use std::{net::SocketAddr, num::NonZeroU16};
use zeroize::Zeroizing;

#[test]
fn pure_parser_does_not_grant_authority_or_claim_live_transport() {
    let row = ConnectionProjection::new(
        "fixture".into(),
        "Synthetic A".into(),
        "fixture.invalid".into(),
        22,
        "fixture".into(),
    )
    .unwrap();
    let review = ManagedReview::new(
        NonZeroU16::new(18765).unwrap(),
        "synthetic client".into(),
        SnapshotReview::new(vec![row]).unwrap(),
    )
    .unwrap();
    let (owner, gateway, presentation) = review.approve(true).unwrap();
    let token = presentation
        .reveal(&owner)
        .unwrap()
        .disclose(|t| Zeroizing::new(t.to_owned()))
        .unwrap();
    let peer = SocketAddr::from(([127, 0, 0, 1], 41000));
    let collect = |wire: &[u8]| {
        let mut collector = HeadCollector::new(owner.endpoint()).unwrap();
        let mut progress = HeadProgress::Pending;
        for &byte in wire {
            progress = collector.push_byte(byte).unwrap();
        }
        assert_eq!(progress, HeadProgress::Complete);
        collector.finish().unwrap().into_request()
    };
    let unauthed = collect(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\n\r\n");
    assert!(matches!(
        gateway.admit(gateway.capture_peer(peer).unwrap(), &unauthed),
        Err(PolicyError::Unauthorized)
    ));
    let wire = Zeroizing::new(format!(
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nAuthorization: Bearer {}\r\n\r\n",
        token.as_str()
    ));
    let request = collect(wire.as_bytes());
    let permit = gateway
        .admit(gateway.capture_peer(peer).unwrap(), &request)
        .unwrap();
    assert_eq!(permit.expected_body_len(), 0);
    let reply = gateway
        .finish(permit, &[])
        .unwrap()
        .authorize_write(&gateway)
        .unwrap();
    let payload: serde_json::Value = serde_json::from_slice(reply.body().unwrap()).unwrap();
    assert_eq!(payload["transport_bound"], false);
    drop(reply);
    assert!(!gateway.status().unwrap().transport_bound);
    let stale = gateway.capture_peer(peer).unwrap();
    owner.stop();
    assert!(matches!(
        gateway.admit(stale, &request),
        Err(PolicyError::Retired)
    ));
}
