//! The server that handed out this page: one stream of events down, and one
//! write at a time up.
//!
//! Every way a stream ends is one loss: the reader is cancelled, what waited
//! is dropped, and the window is told once. It opens another.
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

use js_sys::{
    Reflect, Uint8Array,
    futures::{JsFuture, spawn_local},
};
use lh_client::protocol::LINE_LIMIT;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{AbortController, ReadableStreamDefaultReader, RequestInit, Response};

use super::{DOWN_MOST, Down, UP_MOST, Upload, Wake, sse::Decoder};
use crate::platform::{fetch, random, sleep, wall};

/// The most bytes of one write: what the server takes.
const WRITE_MOST: usize = 8 * 1024 * 1024;

/// The longest the stream may say nothing, what keeps it alive included.
const SILENT_MOST: u64 = 45_000;

/// How often the silence is looked at.
const LOOK: i32 = 15_000;

/// The page's own server, and no other.
#[derive(Clone, Debug, Default)]
pub struct Launch;

struct Inner {
    route: String,
    wake: Wake,
    down: VecDeque<Down>,
    up: VecDeque<String>,
    /// The stream is there, so the server knows the route writes name.
    live: bool,
    writing: bool,
    ended: bool,
    /// When the server last said anything, by the wall clock: a timer does not
    /// count the time a machine slept.
    heard: u64,
    abort: Option<AbortController>,
}

type Shared = Rc<RefCell<Inner>>;

/// One connection. Dropping it closes the stream.
pub struct Link(Shared);

impl Drop for Link {
    fn drop(&mut self) {
        end(&self.0);
    }
}

impl Link {
    pub fn open(_: &Launch, wake: Wake) -> Result<Self, String> {
        let inner = Rc::new(RefCell::new(Inner {
            route: random(24),
            wake,
            down: VecDeque::new(),
            up: VecDeque::new(),
            live: false,
            writing: false,
            ended: false,
            heard: wall().millis(),
            abort: AbortController::new().ok(),
        }));

        let reading = inner.clone();
        spawn_local(async move {
            let why = match read(&reading).await {
                Ok(()) => "the server closed the stream".to_owned(),
                Err(why) => why,
            };
            lose(&reading, why);
        });

        // Weak: a link that was dropped is not kept for its watch.
        let watched = Rc::downgrade(&inner);
        spawn_local(async move {
            loop {
                sleep(LOOK).await;
                match watched.upgrade() {
                    Some(inner) if !inner.borrow().ended => silence(&inner),
                    _ => return,
                }
            }
        });

        Ok(Self(inner))
    }

    /// Sends one line. `false` is a link that takes no more.
    pub fn send(&self, line: String) -> bool {
        {
            let mut inner = self.0.borrow_mut();
            if inner.ended || inner.up.len() >= UP_MOST {
                return false;
            }
            inner.up.push_back(line);
        }
        drain(&self.0);
        true
    }

    /// Sends one file as the browser holds it. What comes of it comes down.
    pub fn upload(&self, upload: Upload) -> Result<(), String> {
        let inner = self.0.clone();
        let route = inner.borrow().route.clone();

        spawn_local(async move {
            let tag = upload.tag;
            if let Err(why) = post(&route, upload).await {
                let mut inner = inner.borrow_mut();
                if !inner.ended {
                    inner.down.push_back(Down::Unsent { tag, why });
                    (inner.wake)();
                }
            }
        });
        Ok(())
    }

    /// The page is shown again: a stream that went silent while no timer ran
    /// is lost now, rather than at the next look.
    pub fn check(&self) {
        silence(&self.0);
    }

    /// The next thing that came, if one did.
    pub fn next(&self) -> Option<Down> {
        self.0.borrow_mut().down.pop_front()
    }

    /// Sends what waits in a write that outlives the page.
    pub fn finish(self) {
        let mut inner = self.0.borrow_mut();
        if !inner.live || inner.up.is_empty() {
            return;
        }
        let body = batch(&mut inner.up);
        let init = RequestInit::new();
        init.set_method("POST");
        init.set_body(&JsValue::from_str(&body));
        let _ = Reflect::set(&init, &"keepalive".into(), &JsValue::TRUE);
        // Nobody is left to hear how it went.
        drop(fetch(&format!("up/{}", inner.route), &init));
    }
}

fn silence(inner: &Shared) {
    let silent = wall().millis().saturating_sub(inner.borrow().heard);

    if silent > SILENT_MOST {
        lose(inner, "the server went silent".into());
    }
}

fn end(inner: &Shared) {
    let mut inner = inner.borrow_mut();
    inner.ended = true;
    inner.live = false;
    inner.up.clear();
    if let Some(abort) = inner.abort.take() {
        abort.abort();
    }
}

fn lose(inner: &Shared, why: String) {
    if inner.borrow().ended {
        return;
    }
    end(inner);

    let mut inner = inner.borrow_mut();
    inner.down.push_back(Down::Gone(why));
    (inner.wake)();
}

async fn read(inner: &Shared) -> Result<(), String> {
    let init = RequestInit::new();
    let path = {
        let inner = inner.borrow();
        init.set_signal(inner.abort.as_ref().map(AbortController::signal).as_ref());
        format!("down/{}", inner.route)
    };
    let response = answered(fetch(&path, &init).await)?;
    let reader: ReadableStreamDefaultReader = response
        .body()
        .ok_or("the server's stream is empty")?
        .get_reader()
        .unchecked_into();

    inner.borrow_mut().live = true;
    drain(inner);

    let mut decoder = Decoder::new(LINE_LIMIT);
    loop {
        let step = JsFuture::from(reader.read())
            .await
            .map_err(|_| "the connection was lost")?;
        let step: &JsValue = step.as_ref();
        if inner.borrow().ended {
            return Ok(());
        }

        let get = |name: &str| Reflect::get(step, &name.into()).unwrap_or_default();
        if get("done").is_truthy() {
            return Ok(());
        }
        let bytes = Uint8Array::new(&get("value")).to_vec();

        {
            let mut inner = inner.borrow_mut();
            inner.heard = wall().millis();
            let before = inner.down.len();
            decoder.push(&bytes, |line| inner.down.push_back(Down::Line(line)))?;
            if inner.down.len() > before {
                (inner.wake)();
            }
        }
        while inner.borrow().down.len() > DOWN_MOST {
            sleep(4).await;
        }
    }
}

/// Starts the next write, unless one is out: lines arrive in the order they
/// were said.
fn drain(inner: &Shared) {
    {
        let mut inner = inner.borrow_mut();
        if !inner.live || inner.writing || inner.up.is_empty() {
            return;
        }
        inner.writing = true;
    }

    let inner = inner.clone();
    spawn_local(async move {
        loop {
            let (route, body) = {
                let mut inner = inner.borrow_mut();
                if inner.ended || inner.up.is_empty() {
                    inner.writing = false;
                    return;
                }
                (inner.route.clone(), batch(&mut inner.up))
            };
            let init = RequestInit::new();
            init.set_method("POST");
            init.set_body(&JsValue::from_str(&body));

            if let Err(why) = answered(fetch(&format!("up/{route}"), &init).await) {
                inner.borrow_mut().writing = false;
                // A line that did not arrive leaves the owner's view behind.
                lose(&inner, why);
                return;
            }
        }
    });
}

/// As many waiting lines as one write takes, and at least one.
fn batch(up: &mut VecDeque<String>) -> String {
    let mut body = String::new();

    while let Some(line) = up.front() {
        if !body.is_empty() && body.len() + line.len() + 1 > WRITE_MOST {
            break;
        }
        body.push_str(line);
        body.push('\n');
        up.pop_front();
    }
    body
}

async fn post(route: &str, upload: Upload) -> Result<(), String> {
    let body = match upload.file.js_file() {
        Some(file) => file,
        None => {
            let bytes = upload.file.read().await;
            let bytes = bytes.map_err(|error| error.to_string())?;
            Uint8Array::from(&bytes[..]).into()
        }
    };
    let name = js_sys::encode_uri_component(upload.file.name());
    let headers = web_sys::Headers::new().map_err(|_| "the browser refused")?;

    for (key, value) in [
        ("x-lh-session", upload.session),
        ("x-lh-name", name.into()),
        ("x-lh-tag", upload.tag.to_string()),
    ] {
        headers
            .set(key, &value)
            .map_err(|_| "the browser refused")?;
    }

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_headers(&headers);
    init.set_body(&body);
    answered(fetch(&format!("upload/{route}"), &init).await).map(drop)
}

fn answered(response: Result<Response, String>) -> Result<Response, String> {
    let response = response?;

    match response.status() {
        200..=299 => Ok(response),
        401 | 403 => Err("the server does not know this browser: pair it again".into()),
        410 => Err("the server let the stream go".into()),
        413 => Err("it is too large".into()),
        503 => Err("the server is busy".into()),
        status => Err(format!("the server answered {status}")),
    }
}
