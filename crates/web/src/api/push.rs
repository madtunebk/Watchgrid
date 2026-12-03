//! Live updates from the server (`/api/v1/ws`, feature `live-api`).
//!
//! The server only says which data changed ("cameras", "system", …); the
//! UI refetches those queries. The socket's state drives the connection
//! indicator, and it reconnects with backoff until the session ends
//! ([`Push::stop`]).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{MessageEvent, WebSocket};

use super::connection::ConnectionState;
use super::query::{Topic, invalidate};
use super::throttle::{Action, Gate};

const MAX_DELAY: Duration = Duration::from_secs(15);

fn topic(name: &str) -> Option<Topic> {
    match name {
        "cameras" => Some(Topic::Cameras),
        "system" => Some(Topic::System),
        "storage" => Some(Topic::Storage),
        "events" => Some(Topic::Events),
        "recordings" => Some(Topic::Recordings),
        "settings" => Some(Topic::Settings),
        "notifications" => Some(Topic::Notifications),
        "server" => Some(Topic::Server),
        _ => None,
    }
}

#[derive(Default)]
struct ThrottleState {
    gates: HashMap<usize, Gate>,
    timers: HashMap<usize, Timeout>,
}

thread_local! {
    static THROTTLE: RefCell<ThrottleState> = RefCell::default();
}

fn now_ms() -> f64 {
    js_sys::Date::now()
}

/// Refresh `t`, folding bursts (see `throttle`).
fn refresh(t: Topic) {
    let key = t as usize;
    let action = THROTTLE.with(|s| s.borrow_mut().gates.entry(key).or_default().notice(now_ms()));
    match action {
        Action::Now => invalidate(t),
        Action::Later(ms) => {
            let timer = Timeout::new(ms.max(0.0) as u32, move || {
                THROTTLE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.timers.remove(&key);
                    st.gates.entry(key).or_default().fired(now_ms());
                });
                invalidate(t);
            });
            THROTTLE.with(|s| {
                s.borrow_mut().timers.insert(key, timer);
            });
        }
        Action::Folded => {}
    }
}

fn clear_pending_refreshes() {
    THROTTLE.with(|s| {
        let mut st = s.borrow_mut();
        st.timers.clear();
        st.gates.clear();
    });
}

#[derive(serde::Deserialize)]
struct Notice {
    topics: Vec<String>,
}

struct ActiveSocket {
    ws: WebSocket,
    _on_open: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut()>,
}

impl ActiveSocket {
    fn close_and_detach(self) {
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onclose(None);
        self.ws.set_onerror(None);
        let _ = self.ws.close();
    }
}

/// The running connection of one signed-in session.
#[derive(Clone, Default)]
pub struct Push {
    stopped: Rc<Cell<bool>>,
    attempt: Rc<Cell<u32>>,
    active: Rc<RefCell<Option<ActiveSocket>>>,
    retry: Rc<RefCell<Option<Timeout>>>,
}

impl Push {
    /// Close the socket, detach handlers, cancel pending timers, and stop
    /// reconnecting (sign-out).
    pub fn stop(&self) {
        self.stopped.set(true);
        self.retry.borrow_mut().take();
        if let Some(active) = self.active.borrow_mut().take() {
            active.close_and_detach();
        }
        clear_pending_refreshes();
    }
}

pub fn start(set_state: WriteSignal<ConnectionState>) -> Push {
    let push = Push::default();
    connect(set_state, push.clone());
    push
}

fn connect(set_state: WriteSignal<ConnectionState>, push: Push) {
    if push.stopped.get() {
        return;
    }
    // Detach any prior socket before opening a new one.
    if let Some(prev) = push.active.borrow_mut().take() {
        prev.close_and_detach();
    }
    let Some(window) = web_sys::window() else { return };
    let loc = window.location();
    let scheme = if loc.protocol().as_deref() == Ok("https:") { "wss" } else { "ws" };
    let url = format!("{scheme}://{}/api/v1/ws", loc.host().unwrap_or_default());
    let attempt = push.attempt.get();
    if attempt > 0 {
        set_state.set(ConnectionState::Connecting);
    }
    let Ok(ws) = WebSocket::new(&url) else {
        retry(set_state, push);
        return;
    };

    let on_open = {
        let push = push.clone();
        Closure::<dyn FnMut()>::new(move || {
            if push.stopped.get() {
                return;
            }
            let was_reconnecting = push.attempt.replace(0) > 0;
            set_state.set(ConnectionState::Connected);
            // Anything may have changed while we were away.
            if was_reconnecting {
                for t in Topic::ALL {
                    invalidate(t);
                }
            }
        })
    };
    let on_message = {
        let push = push.clone();
        Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            if push.stopped.get() {
                return;
            }
            let Some(text) = e.data().as_string() else { return };
            if let Ok(notice) = serde_json::from_str::<Notice>(&text) {
                for t in notice.topics.iter().filter_map(|n| topic(n)) {
                    refresh(t);
                }
            }
        })
    };
    let on_close = {
        let push = push.clone();
        Closure::<dyn FnMut()>::new(move || {
            if push.stopped.get() {
                return;
            }
            set_state.set(ConnectionState::Disconnected);
            push.attempt.set(push.attempt.get().saturating_add(1));
            retry(set_state, push.clone());
        })
    };
    ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    *push.active.borrow_mut() = Some(ActiveSocket { ws, _on_open: on_open, _on_message: on_message, _on_close: on_close });
}

fn retry(set_state: WriteSignal<ConnectionState>, push: Push) {
    if push.stopped.get() {
        return;
    }
    let attempt = push.attempt.get();
    let delay = Duration::from_millis(500 * 2u64.saturating_pow(attempt.min(5))).min(MAX_DELAY);
    let push_cb = push.clone();
    let timer = Timeout::new(delay.as_millis() as u32, move || {
        push_cb.retry.borrow_mut().take();
        connect(set_state, push_cb);
    });
    *push.retry.borrow_mut() = Some(timer);
}
