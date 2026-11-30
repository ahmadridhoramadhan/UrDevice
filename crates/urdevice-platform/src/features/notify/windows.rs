//! Reading notifications on Windows: `UserNotificationListener`.
//!
//! A plain program (no package identity) can list the toasts that are in the Action Center and
//! ask for access, which Windows 11 grants without a question (spike T10.5). The change event
//! needs a package identity, so the service's two-second poll is what notices new ones. Only
//! notifications posted after the first read are passed on: what piled up before is not (R18.2).
//! Notification text stays in memory and goes away with the notification.

use std::collections::HashSet;
use std::sync::Mutex;

use urdevice_core::services::notify::{NotifyHost, NotifyState};
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

use super::{Entry, state_of};

/// 100 ns ticks per millisecond.
const TICKS_PER_MS: i64 = 10_000;

/// Seconds from 1601-01-01 (Windows `DateTime`) to 1970-01-01.
const EPOCH_DIFF_SECS: i64 = 11_644_473_600;

pub(super) struct Listener {
    /// Ids that were already shown when the first read happened.
    before: Mutex<Option<HashSet<u32>>>,
}

impl Listener {
    pub(super) fn new() -> Self {
        Self {
            before: Mutex::new(None),
        }
    }
}

fn unavailable(why: &str) -> NotifyState {
    NotifyState {
        items: Vec::new(),
        apps: Vec::new(),
        unavailable: why.into(),
    }
}

impl NotifyHost for Listener {
    fn state(&self) -> NotifyState {
        // SAFETY: initialising COM for this thread has no preconditions; a thread that is
        // already set up answers with an error that is fine to ignore.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let Ok(listener) = UserNotificationListener::Current() else {
            return unavailable("unsupported");
        };
        let allowed = listener
            .RequestAccessAsync()
            .and_then(|op| op.join())
            .is_ok_and(|s| s == UserNotificationListenerAccessStatus::Allowed);
        if !allowed {
            return unavailable("listener_permission");
        }
        let Ok(list) = listener
            .GetNotificationsAsync(NotificationKinds::Toast)
            .and_then(|op| op.join())
        else {
            return unavailable("unsupported");
        };
        let mut all = Vec::new();
        for n in list {
            let Ok(id) = n.Id() else { continue };
            let posted_ms = n
                .CreationTime()
                .map(|t| t.UniversalTime / TICKS_PER_MS - EPOCH_DIFF_SECS * 1000)
                .map_or(0, |ms| u64::try_from(ms).unwrap_or(0));
            let app = n
                .AppInfo()
                .and_then(|a| a.DisplayInfo())
                .and_then(|d| d.DisplayName())
                .map(|s| s.to_string())
                .unwrap_or_default();
            let mut lines = Vec::new();
            if let Ok(binding) = KnownNotificationBindings::ToastGeneric()
                .and_then(|name| n.Notification()?.Visual()?.GetBinding(&name))
                && let Ok(texts) = binding.GetTextElements()
            {
                for t in texts {
                    if let Ok(s) = t.Text() {
                        lines.push(s.to_string());
                    }
                }
            }
            let mut lines = lines.into_iter();
            let title = lines.next().unwrap_or_default();
            let text = lines.collect::<Vec<_>>().join("\n");
            all.push((
                id,
                Entry {
                    key: id.to_string(),
                    app,
                    title,
                    text,
                    posted_ms,
                },
            ));
        }
        // The first read only notes what is there; later reads pass on what is new.
        let mut before = self.before.lock().unwrap_or_else(|p| p.into_inner());
        let old = before.get_or_insert_with(|| all.iter().map(|(id, _)| *id).collect());
        let entries = all
            .into_iter()
            .filter(|(id, _)| !old.contains(id))
            .map(|(_, e)| e)
            .collect();
        state_of(entries)
    }
}
