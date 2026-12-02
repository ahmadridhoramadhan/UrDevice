//! Reading notifications on Linux: a monitor on the session bus.
//!
//! Apps show a notification by calling `Notify` on `org.freedesktop.Notifications`; the desktop
//! closes one with `CloseNotification` or the `NotificationClosed` signal. The session bus lets a
//! program watch these messages with `BecomeMonitor`, without asking the user (spike T10.5). The
//! monitor starts with the first read, so only what is posted after that is seen: what piled up
//! before is not (R18.2). Notification text stays in memory and goes away with the notification.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use urdevice_core::services::notify::{NotifyHost, NotifyState};
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;
use zbus::zvariant::OwnedValue;

use super::{Entry, state_of};

/// The most notifications kept; older ones are dropped.
const KEEP: usize = 100;

/// A `Notify` call that has no answer yet: the answer carries the id.
struct Pending {
    replaces: u32,
    app: String,
    title: String,
    text: String,
    posted_ms: u64,
}

#[derive(Default)]
struct Feed {
    /// Shown now, oldest first, with the server's id.
    shown: Vec<(u32, Entry)>,
    /// Calls that wait for their answer, by the serial of the call.
    pending: HashMap<u32, Pending>,
}

type Args = (
    String,
    u32,
    String,
    String,
    String,
    Vec<String>,
    HashMap<String, OwnedValue>,
    i32,
);

pub(super) struct Monitor {
    feed: Arc<Mutex<Feed>>,
    started: OnceLock<()>,
}

fn lock(m: &Mutex<Feed>) -> MutexGuard<'_, Feed> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Monitor {
    pub(super) fn new() -> Self {
        Self {
            feed: Arc::new(Mutex::new(Feed::default())),
            started: OnceLock::new(),
        }
    }

    fn start(&self) {
        self.started.get_or_init(|| {
            let feed = self.feed.clone();
            let _ = std::thread::Builder::new()
                .name("urdevice-notify-monitor".into())
                .spawn(move || {
                    if let Err(why) = watch(&feed) {
                        tracing::info!(reason = %why, "notification monitor ended");
                    }
                });
        });
    }
}

impl NotifyHost for Monitor {
    fn state(&self) -> NotifyState {
        self.start();
        let entries = lock(&self.feed)
            .shown
            .iter()
            .map(|(_, e)| e.clone())
            .collect();
        state_of(entries)
    }
}

/// Become a monitor of the notification calls and keep `feed` up to date. Returns when the bus
/// goes away.
fn watch(feed: &Mutex<Feed>) -> zbus::Result<()> {
    let conn = Connection::session()?;
    let rules = [
        "type='method_call',interface='org.freedesktop.Notifications',member='Notify'",
        "type='method_call',interface='org.freedesktop.Notifications',member='CloseNotification'",
        "type='method_return'",
        "type='signal',interface='org.freedesktop.Notifications',member='NotificationClosed'",
    ];
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus.Monitoring"),
        "BecomeMonitor",
        &(rules.to_vec(), 0u32),
    )?;
    for msg in MessageIterator::from(conn) {
        let msg = msg?;
        let header = msg.header();
        match msg.message_type() {
            Type::MethodCall => match header.member().map(|m| m.as_str()) {
                Some("Notify") => {
                    if let Ok(a) = msg.body().deserialize::<Args>() {
                        let serial = header.primary().serial_num().get();
                        let mut f = lock(feed);
                        // Answers that never come (a call that failed) must not pile up.
                        if f.pending.len() > KEEP {
                            f.pending.clear();
                        }
                        f.pending.insert(
                            serial,
                            Pending {
                                replaces: a.1,
                                app: a.0,
                                title: a.3,
                                text: a.4,
                                posted_ms: now_ms(),
                            },
                        );
                    }
                }
                Some("CloseNotification") => {
                    if let Ok(id) = msg.body().deserialize::<u32>() {
                        lock(feed).shown.retain(|(i, _)| *i != id);
                    }
                }
                _ => {}
            },
            Type::MethodReturn => {
                let Some(serial) = header.reply_serial() else {
                    continue;
                };
                let mut f = lock(feed);
                let Some(p) = f.pending.remove(&serial.get()) else {
                    continue;
                };
                let Ok(id) = msg.body().deserialize::<u32>() else {
                    continue;
                };
                // A call that replaces one keeps its place in the list's id, not its age.
                f.shown.retain(|(i, _)| *i != id && *i != p.replaces);
                f.shown.push((
                    id,
                    Entry {
                        key: id.to_string(),
                        app: p.app,
                        title: p.title,
                        text: p.text,
                        posted_ms: p.posted_ms,
                    },
                ));
                let extra = f.shown.len().saturating_sub(KEEP);
                f.shown.drain(..extra);
            }
            Type::Signal => {
                if let Ok((id, _reason)) = msg.body().deserialize::<(u32, u32)>() {
                    lock(feed).shown.retain(|(i, _)| *i != id);
                }
            }
            Type::Error => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a session bus with a notification server and `notify-send`:
    /// `cargo test -p urdevice-platform -- --ignored the_monitor_sees`.
    #[test]
    #[ignore = "needs a desktop session"]
    fn the_monitor_sees_a_notification_after_it_started() {
        let m = Monitor::new();
        assert!(m.state().items.is_empty() || !m.state().items.is_empty());
        std::thread::sleep(std::time::Duration::from_millis(800));
        let ok = std::process::Command::new("notify-send")
            .args(["-a", "UrDeviceTest", "Hello title", "Hello body"])
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "notify-send failed");
        std::thread::sleep(std::time::Duration::from_millis(800));
        let s = m.state();
        let hit = s
            .items
            .iter()
            .find(|i| i.app_name == "UrDeviceTest")
            .expect("the notification was not seen");
        assert_eq!(hit.title, "Hello title");
        assert_eq!(hit.text, "Hello body");
    }
}
