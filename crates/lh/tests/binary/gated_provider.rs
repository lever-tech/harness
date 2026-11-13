//! Gated offline responses for scripted CLI ownership tests.
use crate::scripted::chat;
use lh_testkit::{HANG, Peer, events};
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    io::Write,
    net::TcpStream,
    sync::mpsc::{self, Receiver},
};

/// Each socket gate is reached only after the complete request was read.
/// The peer keeps accepting while the test holds replies, so independent
/// sessions can reach the provider concurrently. Drop closes every held socket
/// to release accepted work on panic, rather than orphaning a blocked runtime.
pub(crate) struct Provider {
    peer: Option<Peer>,
    reached: Receiver<(usize, TcpStream)>,
    held: RefCell<BTreeMap<usize, TcpStream>>,
    current: Cell<Option<usize>>,
    replies: Vec<Vec<u8>>,
}
impl Provider {
    pub(crate) fn start(replies: Vec<Vec<u8>>) -> Self {
        let (arrived, reached) = mpsc::channel();
        let count = replies.len();
        // Keep one extra slot to capture an unwanted duplicate request too.
        let peer = Peer::serve(count + 1, move |index, stream| {
            if index < count {
                let _ = arrived.send((index, stream.try_clone().unwrap()));
            } else {
                let _ = stream.write_all(&chat(None, "unexpected duplicate request"));
            }
        });
        Self {
            peer: Some(peer),
            reached,
            held: RefCell::new(BTreeMap::new()),
            current: Cell::new(None),
            replies,
        }
    }
    pub(crate) fn url(&self) -> String {
        format!("{}/model", self.peer.as_ref().unwrap().url)
    }
    /// A complete provider request is the barrier, never elapsed time.
    pub(crate) fn arrived(&self, expected: usize) {
        let (index, stream) = self.reached.recv_timeout(HANG).expect("provider request");
        assert_eq!(index, expected, "out-of-order request at {}", self.url());
        assert!(self.held.borrow_mut().insert(index, stream).is_none());
        self.current.set(Some(index));
    }
    pub(crate) fn reply(&self) {
        self.reply_to(self.current.get().unwrap());
    }
    fn reply_to(&self, index: usize) {
        let mut stream = self.held.borrow_mut().remove(&index).unwrap();
        stream.write_all(&self.replies[index]).unwrap();
    }
    /// Start a deliberately incomplete SSE response. Observing this text is a
    /// positive liveness barrier; explicit cancellation must close the socket.
    pub(crate) fn stream_text(&self, index: usize, text: &str) {
        let piece = events(&[json!({"choices":[{"index":0,
            "delta":{"content":text},"finish_reason":null}]})]);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Content-Length: 100000\r\nConnection: close\r\n\r\n{piece}"
        );
        let mut held = self.held.borrow_mut();
        held.get_mut(&index)
            .unwrap()
            .write_all(response.as_bytes())
            .unwrap();
    }
    pub(crate) fn expect_closed(&self) {
        let current = self.current.get().unwrap();
        let mut stream = self.held.borrow_mut().remove(&current).unwrap();
        lh_testkit::until_closed(&mut stream, || {});
    }
    pub(crate) fn finish(mut self) -> Vec<lh_testkit::Captured> {
        self.held.get_mut().clear();
        self.peer.take().unwrap().stop()
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.held.get_mut().clear();
        self.peer.take();
    }
}
