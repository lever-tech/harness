//! What a desktop and a browser each answer in their own way: the clock, the
//! zone, chance, and where a person came from.
use lh_web::state::RingOut;
use rune_notify::Notification;

#[cfg(target_arch = "wasm32")]
pub use browser::*;
#[cfg(not(target_arch = "wasm32"))]
pub use native::*;

/// A ring as the system shows it. One per session: what a session says now
/// replaces what it said before.
fn shown(ring: &RingOut) -> Notification {
    let id = ring.session.clone().unwrap_or_else(|| "lh".into());
    let shown = Notification::new(id, ring.title.clone()).body(ring.body.clone());

    match &ring.session {
        Some(session) => shown.info("session", session.clone()),
        None => shown,
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::{
        hash::{BuildHasher, RandomState},
        process::{Command, Stdio},
        time::{SystemTime, UNIX_EPOCH},
    };

    use lh_client::stats::StatsReport;
    use lh_core::time::Wall;

    use crate::{config::Theme, link::Launch, usage};
    use lh_web::{action::Rings, state::RingOut};

    /// Whether a choice made in the window is kept, rather than its file's.
    pub const KEEPS: bool = false;

    pub fn keep(_: Theme, _: Rings) {}

    /// The prompt of a session that is not made lasts as long as the window.
    pub fn keep_new(_: &str) {}

    pub fn kept_new() -> String {
        String::new()
    }

    /// Has `lh stats` of this machine read its logs, off the window's thread.
    pub fn usage(
        launch: &Launch,
        range: &'static str,
        group: &'static str,
        done: impl FnOnce(Result<StatsReport, String>) + Send + 'static,
    ) {
        let Launch::Here(lh) = launch.clone() else {
            return done(Err(
                "the logs are on another machine: run `lh stats` there".into()
            ));
        };

        std::thread::spawn(move || {
            let ran = Command::new(&lh)
                .args(["stats", "--json", "--since", range, "--group-by", group])
                .stdin(Stdio::null())
                .output();

            done(match ran {
                Err(error) => Err(format!("{} did not start: {error}", lh.display())),
                Ok(ran) if ran.status.success() => {
                    usage::parse(&String::from_utf8_lossy(&ran.stdout))
                }
                Ok(ran) => Err(String::from_utf8_lossy(&ran.stderr).trim().to_owned()),
            });
        });
    }

    /// A desktop asks nobody.
    pub fn may_ring() {}

    pub fn post(ring: &RingOut) {
        rune_notify::post(&super::shown(ring));
    }

    pub fn on_ring(_: impl Fn(String) + Send + 'static) {}

    /// A name for this run, which its prompts go under: sixteen hex digits.
    pub fn client() -> String {
        let random = RandomState::new().hash_one(std::process::id());
        format!("{:016x}", random.max(1))
    }

    pub fn wall() -> Wall {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Wall::from_millis(since.as_millis() as u64)
    }

    /// How far this machine's clock is east of UTC, in seconds.
    pub fn offset() -> i32 {
        let now = (wall().millis() / 1000) as libc::time_t;
        // SAFETY: a `tm` is numbers and a pointer, for which zero is a value.
        let mut local: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: both point at values of this frame's, which outlive the call.
        let told = unsafe { libc::localtime_r(&now, &mut local) };

        if told.is_null() {
            0
        } else {
            local.tm_gmtoff as i32
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod browser {
    use js_sys::{
        Date, Function, Object, Promise, Reflect,
        futures::{JsFuture, spawn_local},
    };
    use lh_client::stats::StatsReport;
    use lh_core::time::Wall;
    use lh_web::{
        action::Rings,
        state::{HeldOut, RingOut},
    };
    use wasm_bindgen::{JsCast, JsValue, closure::Closure};
    use web_sys::{
        Headers, HtmlAnchorElement, ReferrerPolicy, RequestCache, RequestCredentials, RequestInit,
        RequestRedirect, Response, Storage,
    };

    use crate::{
        config::{Kept, Theme},
        link::Launch,
        usage,
    };

    const PREFERENCES: &str = "api/preferences";

    /// The prompt of a session that is not made: no owner holds it, so it is
    /// this browser's.
    const NEW_DRAFT: &str = "lh.new-draft.v2";

    /// What was last rung by any tab, and for how long that is the same ring.
    const RUNG: &str = "lh.ring.v2";
    const SAME_MS: u64 = 10_000;

    /// Whether a choice made in the window is kept, rather than its file's.
    pub const KEEPS: bool = true;

    pub async fn preferences() -> Result<Kept, String> {
        Kept::read(&read(PREFERENCES).await?)
    }

    /// What the server has at `path`, as text, or what it says instead.
    async fn read(path: &str) -> Result<String, String> {
        let response = fetch(path, &RequestInit::new()).await?;
        let text = response.text().map_err(|_| "it has no words")?;
        let text = JsFuture::from(text).await.map_err(|_| "it was cut")?;
        let text = JsValue::from(text).as_string().unwrap_or_default();

        match response.status() {
            200..=299 => Ok(text),
            _ if !text.is_empty() => Err(text),
            status => Err(format!("the server answered {status}")),
        }
    }

    pub fn usage(
        _: &Launch,
        range: &'static str,
        group: &'static str,
        done: impl FnOnce(Result<StatsReport, String>) + 'static,
    ) {
        spawn_local(async move {
            let said = read(&format!("api/stats?since={range}&group_by={group}")).await;
            done(said.and_then(|text| usage::parse(&text)));
        });
    }

    /// Where a file of `session` is on the server, from the page.
    pub fn address(session: &str, file: &HeldOut) -> String {
        let session = String::from(js_sys::encode_uri(session));
        format!("object/{session}/{}", file.sha256)
    }

    /// Has the browser save a file under its own name.
    pub fn save(session: &str, file: &HeldOut) {
        let anchor = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|page| page.create_element("a").ok())
            .and_then(|made| made.dyn_into::<HtmlAnchorElement>().ok());

        if let Some(anchor) = anchor {
            anchor.set_href(&address(session, file));
            anchor.set_download(&file.name);
            anchor.click();
        }
    }

    /// Keeps both on the server, for every device of the person's. One that
    /// was not kept still holds in this page.
    pub fn keep(theme: Theme, notify: Rings) {
        let init = RequestInit::new();
        init.set_method("PUT");
        if let Ok(headers) = Headers::new() {
            let _ = headers.set("content-type", "application/json");
            init.set_headers(&headers);
        }
        let set = serde_json::json!({ "set": { "theme": theme, "notify": notify } });
        init.set_body(&JsValue::from_str(&set.to_string()));
        drop(fetch(PREFERENCES, &init));
    }

    fn storage() -> Option<Storage> {
        web_sys::window()?.local_storage().ok()?
    }

    pub fn keep_new(text: &str) {
        if let Some(storage) = storage() {
            let _ = match text {
                "" => storage.remove_item(NEW_DRAFT),
                text => storage.set_item(NEW_DRAFT, text),
            };
        }
    }

    pub fn kept_new() -> String {
        storage()
            .and_then(|storage| storage.get_item(NEW_DRAFT).ok()?)
            .unwrap_or_default()
    }

    /// Asks once whether this page may ring: a browser answers only what
    /// follows a press or a key.
    pub fn may_ring() {
        if rune_notify::available() {
            rune_notify::request_permission(|_| {});
        }
    }

    /// Whether no other tab of this browser rang the same a moment ago.
    fn first(what: &str) -> bool {
        let Some(storage) = storage() else {
            return true;
        };
        let now = wall().millis();
        let last = storage.get_item(RUNG).ok().flatten().unwrap_or_default();
        let same = last.split_once(' ').is_some_and(|(at, said)| {
            said == what && at.parse().is_ok_and(|at: u64| now.abs_diff(at) < SAME_MS)
        });

        let _ = storage.set_item(RUNG, &format!("{now} {what}"));
        !same
    }

    pub fn post(ring: &RingOut) {
        let session = ring.session.clone().unwrap_or_default();

        if !first(&format!("{session} {}", ring.body)) || rune_notify::post(&super::shown(ring)) {
            return;
        }
        // A phone's page may not make one itself: its worker does.
        let (title, body) = (ring.title.clone(), ring.body.clone());
        spawn_local(async move {
            let _ = by_worker(&title, &body, &session).await;
        });
    }

    fn worker() -> Option<JsValue> {
        let navigator = Reflect::get(&js_sys::global(), &"navigator".into()).ok()?;
        let worker = Reflect::get(&navigator, &"serviceWorker".into()).ok()?;
        worker.is_object().then_some(worker)
    }

    fn call(on: &JsValue, name: &str, with: &[JsValue]) -> Result<JsValue, JsValue> {
        let named: Function = Reflect::get(on, &name.into())?.dyn_into()?;
        named.apply(on, &with.iter().collect())
    }

    async fn by_worker(title: &str, body: &str, session: &str) -> Result<(), JsValue> {
        let worker = worker().ok_or(JsValue::NULL)?;
        let ready: Promise = Reflect::get(&worker, &"ready".into())?.dyn_into()?;
        let ready = JsValue::from(JsFuture::from(ready).await?);
        let options = Object::new();

        for (key, value) in [
            ("body", body),
            ("tag", session),
            ("data", session),
            ("icon", "icons/icon-192.png"),
        ] {
            Reflect::set(&options, &key.into(), &value.into())?;
        }
        Reflect::set(&options, &"renotify".into(), &JsValue::TRUE)?;
        call(&ready, "showNotification", &[title.into(), options.into()]).map(drop)
    }

    /// Hears a press on what the worker showed, with the session it was of.
    pub fn on_ring(tell: impl Fn(String) + Send + 'static) {
        let Some(worker) = worker() else {
            return;
        };
        let _ = call(&worker, "register", &["sw.js".into()]);
        let hear = Closure::<dyn Fn(JsValue)>::new(move |event: JsValue| {
            let said = Reflect::get(&event, &"data".into());
            tell(
                said.ok()
                    .and_then(|said| said.as_string())
                    .unwrap_or_default(),
            );
        });
        let _ = call(
            &worker,
            "addEventListener",
            &["message".into(), hear.as_ref().clone()],
        );
        // It hears for as long as the page is there.
        hear.forget();
    }

    /// `digits` hex digits nobody else has.
    pub fn random(digits: usize) -> String {
        let mut bytes = vec![0; digits.div_ceil(2)];
        let filled = web_sys::window()
            .and_then(|window| window.crypto().ok())
            .is_some_and(|crypto| crypto.get_random_values_with_u8_array(&mut bytes).is_ok());

        if !filled {
            bytes.fill_with(|| (js_sys::Math::random() * 256.0) as u8);
        }
        let mut hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        hex.truncate(digits);
        hex
    }

    /// A name for this page, which its prompts go under: sixteen hex digits,
    /// not all of them zero.
    pub fn client() -> String {
        format!("1{}", random(15))
    }

    pub fn wall() -> Wall {
        Wall::from_millis(Date::now() as u64)
    }

    /// How far this device's clock is east of UTC, in seconds.
    pub fn offset() -> i32 {
        (Date::new_0().get_timezone_offset() * -60.0) as i32
    }

    pub async fn sleep(ms: i32) {
        let promise = Promise::new(&mut |done, _| {
            if let Some(window) = web_sys::window() {
                let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&done, ms);
            }
        });
        let _ = JsFuture::from(promise).await;
    }

    /// Asks this page's own server, with what it was let in with and nothing
    /// of where it came from. The request goes out whether or not the answer
    /// is waited for.
    pub fn fetch(
        path: &str,
        init: &RequestInit,
    ) -> impl Future<Output = Result<Response, String>> + use<> {
        init.set_cache(RequestCache::NoStore);
        init.set_credentials(RequestCredentials::SameOrigin);
        init.set_redirect(RequestRedirect::Error);
        init.set_referrer_policy(ReferrerPolicy::NoReferrer);
        let asked = web_sys::window().map(|window| window.fetch_with_str_and_init(path, init));

        async move {
            let answer = match asked {
                Some(asked) => JsFuture::from(asked).await.map(JsValue::from),
                None => Err(JsValue::NULL),
            };
            answer
                .ok()
                .and_then(|response| response.dyn_into().ok())
                .ok_or_else(|| "the server cannot be reached".to_owned())
        }
    }
}
