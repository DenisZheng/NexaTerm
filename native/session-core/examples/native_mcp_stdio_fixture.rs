//! Test-only executable. No actual profiles, disk access or network.
use session_core::mcp_protocol::{ConnectionProjection, Session, SnapshotReview, serve};
use std::io::{self, BufReader};

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let approval = match (args.next(), args.next()) {
        (None, None) => false,
        (Some(flag), None) if flag == "--approved-synthetic" => true,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported fixture option",
            ));
        }
    };
    let (mut session, _owner) = if approval {
        let row = ConnectionProjection::new(
            "fixture-a".into(),
            "Synthetic A 雪".into(),
            "a.fixture.invalid".into(),
            22,
            "fixture-user".into(),
        )
        .expect("constant fixture");
        let review = SnapshotReview::new(vec![row]).expect("constant fixture");
        let (grant, owner) = review.approve(true).expect("explicit synthetic flag");
        (Session::with_grant(grant), Some(owner))
    } else {
        (Session::default(), None)
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    serve(&mut session, &mut reader, &mut writer)?;
    Ok(())
}
