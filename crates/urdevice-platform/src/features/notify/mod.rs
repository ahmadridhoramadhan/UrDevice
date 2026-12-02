//! Notification mirroring (#26): desktop OS adapters, the host side of `notify.v1`.
//!
//! A Linux or Windows computer lets another device read its notifications (R18.1). Linux
//! watches the session bus for the calls apps make to the notification server ([`linux`]);
//! Windows reads them with `UserNotificationListener` ([`windows`]). macOS cannot read the
//! notifications of other apps, so it has no host. Nothing here is logged or stored: the
//! content stays in memory until the notification goes away (R18.6).

use std::sync::Arc;

use urdevice_core::services::notify::{NotifyHost, NotifyState};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;

/// One notification as an adapter read it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
pub(crate) struct Entry {
    /// Stable while the notification is shown.
    pub key: String,
    /// The app's name; also its id on the receiver.
    pub app: String,
    pub title: String,
    pub text: String,
    /// When it was posted, in milliseconds since the Unix epoch.
    pub posted_ms: u64,
}

/// The notifications to send, newest first, from `entries` in any order.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
pub(crate) fn state_of(mut entries: Vec<Entry>) -> NotifyState {
    entries.sort_by_key(|e| std::cmp::Reverse(e.posted_ms));
    entries.truncate(urdevice_core::services::notify::MAX_ITEMS);
    let mut apps: Vec<urdevice_core::services::notify::NotifyApp> = Vec::new();
    let mut items = Vec::new();
    for e in entries {
        if e.app.is_empty() {
            continue;
        }
        if !apps.iter().any(|a| a.id == e.app) {
            apps.push(urdevice_core::services::notify::NotifyApp {
                id: e.app.clone(),
                name: e.app.clone(),
            });
        }
        let mut item = urdevice_core::services::notify::NotifyItem {
            key: e.key,
            app_id: e.app.clone(),
            app_name: e.app,
            title: e.title,
            text: e.text,
            posted_ms: e.posted_ms,
            hidden: false,
        };
        item.sanitize();
        items.push(item);
    }
    NotifyState {
        items,
        apps,
        unavailable: String::new(),
    }
}

/// The notification reader of this OS, or `None` where there is none (macOS).
pub fn host() -> Option<Arc<dyn NotifyHost>> {
    #[cfg(target_os = "linux")]
    {
        Some(Arc::new(linux::Monitor::new()))
    }
    #[cfg(target_os = "windows")]
    {
        Some(Arc::new(windows::Listener::new()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(key: &str, app: &str, at: u64) -> Entry {
        Entry {
            key: key.into(),
            app: app.into(),
            title: "t".into(),
            text: "x".into(),
            posted_ms: at,
        }
    }

    #[test]
    fn the_newest_comes_first_and_each_app_is_listed_once() {
        let s = state_of(vec![
            e("1", "Mail", 10),
            e("2", "Chat", 30),
            e("3", "Mail", 20),
        ]);
        let keys: Vec<_> = s.items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["2", "3", "1"]);
        let apps: Vec<_> = s.apps.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(apps, ["Chat", "Mail"]);
        assert!(s.unavailable.is_empty());
    }

    #[test]
    fn a_notification_without_an_app_is_dropped() {
        assert!(state_of(vec![e("1", "", 1)]).items.is_empty());
    }
}
