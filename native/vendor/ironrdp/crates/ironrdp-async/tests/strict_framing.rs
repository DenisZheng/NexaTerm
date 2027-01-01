use bytes::BytesMut;
use ironrdp_async::{Framed, FramedRead, StreamWrapper};
use ironrdp_pdu::PduHint;
use std::{
    future::{Ready, ready},
    io,
    task::{Context, Poll, Waker},
};

#[derive(Debug)]
struct Hint(Option<(bool, usize)>);
impl PduHint for Hint {
    fn find_size(&self, _: &[u8]) -> ironrdp_core::DecodeResult<Option<(bool, usize)>> {
        Ok(self.0)
    }
}

#[derive(Default)]
struct Peer {
    reads: usize,
}
impl StreamWrapper for Peer {
    type InnerStream = Self;
    fn from_inner(s: Self) -> Self {
        s
    }
    fn into_inner(self) -> Self {
        self
    }
    fn get_inner(&self) -> &Self {
        self
    }
    fn get_inner_mut(&mut self) -> &mut Self {
        self
    }
}
impl FramedRead for Peer {
    type ReadFut<'a>
        = Ready<io::Result<usize>>
    where
        Self: 'a;
    fn read<'a>(&'a mut self, buf: &'a mut BytesMut) -> Self::ReadFut<'a> {
        self.reads += 1;
        let n = buf.capacity() - buf.len();
        assert!((1..=8192).contains(&n));
        buf.resize(buf.len() + n, 0x41);
        ready(Ok(n))
    }
}
fn run<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("mock read never parks"),
    }
}

#[test]
fn strict_declared_invalid_no_read() {
    for matched in [true, false] {
        for n in [0, 1024 * 1024 + 1] {
            let mut framed = Framed::<Peer>::new(Peer::default());
            framed.enable_strict_framing().unwrap();
            assert_eq!(
                run(framed.read_by_hint(&Hint(Some((matched, n))))).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(framed.get_inner().0.reads, 0);
            assert!(framed.peek().is_empty());
        }
    }
}

#[test]
fn strict_unknown_header_and_exact_boundary() {
    let mut framed = Framed::<Peer>::new(Peer::default());
    framed.enable_strict_framing().unwrap();
    assert_eq!(
        run(framed.read_by_hint(&Hint(None))).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(framed.peek().is_empty());
    assert_eq!(framed.get_inner().0.reads, 128);
    let mut framed = Framed::<Peer>::new(Peer::default());
    framed.enable_strict_framing().unwrap();
    let frame = run(framed.read_by_hint(&Hint(Some((true, 1024 * 1024))))).unwrap();
    assert_eq!(frame.len(), 1024 * 1024);
    assert!(framed.peek().is_empty());
}

#[test]
fn strict_enable_rejects_nonempty_leftovers() {
    let mut framed = Framed::<Peer>::new_with_leftover(Peer::default(), BytesMut::from(&b"x"[..]));
    assert_eq!(
        framed.enable_strict_framing().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(framed.peek().is_empty());
}
