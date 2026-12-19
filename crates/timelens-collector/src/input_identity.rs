use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use timelens_observer::{InputSample, WindowObservation, WindowTransition, WindowTransitionKind};

type Key = (u64, u32);
#[derive(Clone)]
enum Attribution {
    Known(Arc<str>),
    Ambiguous(Vec<Arc<str>>),
}

struct WindowIdentity {
    identity: Arc<str>,
    process_started_at_100ns: u64,
    /// The window holds the focus, as when its own dialog is in front.
    focused: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct ResolvedInput<'a> {
    pub identity: Option<&'a Arc<str>>,
    pub anonymous_only: bool,
}

/// Only live windows persist. Previous versions survive one input drain.
#[derive(Default)]
pub(crate) struct InputIdentities {
    current: HashMap<Key, WindowIdentity>,
    retired: HashMap<Key, Attribution>,
}

impl InputIdentities {
    pub(crate) fn from_windows(windows: &[WindowObservation]) -> Self {
        Self {
            current: windows
                .iter()
                .map(|window| {
                    (
                        (window.window_id, window.process_id),
                        WindowIdentity {
                            identity: Arc::from(window.application_identity.as_str()),
                            process_started_at_100ns: window.process_started_at_100ns,
                            focused: window.focused,
                        },
                    )
                })
                .collect(),
            retired: HashMap::new(),
        }
    }

    fn retire(&mut self, key: Key, identity: Arc<str>) {
        use std::collections::hash_map::Entry;
        match self.retired.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(Attribution::Known(identity));
            }
            Entry::Occupied(mut entry) => {
                let value = entry.get_mut();
                match value {
                    Attribution::Known(old) if *old != identity => {
                        *value = Attribution::Ambiguous(vec![Arc::clone(old), identity]);
                    }
                    Attribution::Ambiguous(versions) if !versions.contains(&identity) => {
                        versions.push(identity)
                    }
                    _ => {}
                }
            }
        }
    }

    fn upsert(&mut self, window: &WindowObservation) {
        let key = (window.window_id, window.process_id);
        if let Some(old) = self.current.get_mut(&key)
            && old.identity.as_ref() == window.application_identity
            && old.process_started_at_100ns == window.process_started_at_100ns
        {
            old.focused = window.focused;
            return;
        }
        let identity = self
            .current
            .get(&key)
            .filter(|old| old.identity.as_ref() == window.application_identity)
            .map_or_else(
                || Arc::from(window.application_identity.as_str()),
                |old| Arc::clone(&old.identity),
            );
        if let Some(old) = self.current.insert(
            key,
            WindowIdentity {
                identity: Arc::clone(&identity),
                process_started_at_100ns: window.process_started_at_100ns,
                focused: window.focused,
            },
        ) {
            self.retire(key, old.identity);
        }
        if self.retired.contains_key(&key) {
            self.retire(key, identity);
        }
    }

    pub(crate) fn apply_transitions(&mut self, transitions: &[WindowTransition]) {
        for transition in transitions {
            let window = &transition.window;
            let key = (window.window_id, window.process_id);
            match transition.kind {
                WindowTransitionKind::Opened | WindowTransitionKind::Updated => self.upsert(window),
                WindowTransitionKind::Closed => {
                    let matches = self.current.get(&key).is_some_and(|old| {
                        old.identity.as_ref() == window.application_identity
                            && old.process_started_at_100ns == window.process_started_at_100ns
                    });
                    let old = if matches {
                        self.current.remove(&key).unwrap().identity
                    } else {
                        Arc::from(window.application_identity.as_str())
                    };
                    self.retire(key, old);
                    if let Some(current) = self.current.get(&key) {
                        self.retire(key, Arc::clone(&current.identity));
                    }
                }
            }
        }
    }

    pub(crate) fn reconcile(&mut self, windows: &[WindowObservation]) {
        let mut unseen = self.current.keys().copied().collect::<HashSet<_>>();
        for window in windows {
            unseen.remove(&(window.window_id, window.process_id));
            self.upsert(window);
        }
        for key in unseen {
            if let Some(old) = self.current.remove(&key) {
                self.retire(key, old.identity);
            }
        }
    }

    fn known(&self, sample: &InputSample) -> Option<&Arc<str>> {
        let key = (sample.window_id, sample.window_process_id);
        match self.retired.get(&key) {
            Some(Attribution::Known(identity)) => Some(identity),
            Some(Attribution::Ambiguous(_)) => None,
            None => self.current.get(&key).map(|window| &window.identity),
        }
    }

    pub(crate) fn resolve(
        &self,
        sample: &InputSample,
        policy: &timelens_ipc::privacy::Policy,
    ) -> ResolvedInput<'_> {
        if let Some(identity) = self.known(sample) {
            let anonymous_only = policy.input.contains(identity.as_ref());
            ResolvedInput {
                identity: (!anonymous_only && !policy.activity.contains(identity.as_ref()))
                    .then_some(identity),
                anonymous_only,
            }
        } else if let Some(resolved) = self.same_process(sample, policy) {
            resolved
        } else {
            ResolvedInput { identity: None, anonymous_only: self.retired.get(&(sample.window_id, sample.window_process_id))
                .is_some_and(|retired| matches!(retired, Attribution::Ambiguous(versions) if versions.iter().any(|id| policy.input.contains(id.as_ref())))) }
        }
    }

    /// Input in an owned window whose owner chain ends at a window that is not
    /// tracked, such as a dialog whose owner is a hidden window. Only a dialog
    /// falls back to its process: the desktop, the taskbar, task switching and
    /// the Run box share the shell's process with File Explorer windows, so
    /// input in them must not count toward File Explorer. The input is
    /// attributed only to the identity of that process's focused window, and
    /// errs toward privacy: when any of the process's windows is input excluded,
    /// it stays anonymous.
    fn same_process(
        &self,
        sample: &InputSample,
        policy: &timelens_ipc::privacy::Policy,
    ) -> Option<ResolvedInput<'_>> {
        if !sample.owned || sample.window_process_id == 0 {
            return None;
        }
        let pid = sample.window_process_id;
        let current = self
            .current
            .iter()
            .filter(|((_, process_id), _)| *process_id == pid)
            .map(|(_, window)| window);
        let retired = self
            .retired
            .iter()
            .filter(|((_, process_id), _)| *process_id == pid)
            .flat_map(|(_, attribution)| match attribution {
                Attribution::Known(identity) => std::slice::from_ref(identity),
                Attribution::Ambiguous(versions) => versions.as_slice(),
            });
        let anonymous_only = current
            .clone()
            .map(|window| &window.identity)
            .chain(retired)
            .any(|identity| policy.input.contains(identity.as_ref()));
        let mut focused = current
            .filter(|window| window.focused)
            .map(|window| &window.identity);
        let identity = match (focused.next(), anonymous_only) {
            (Some(first), false) if focused.all(|other| other == first) => {
                (!policy.activity.contains(first.as_ref())).then_some(first)
            }
            _ => None,
        };
        (identity.is_some() || anonymous_only).then_some(ResolvedInput {
            identity,
            anonymous_only,
        })
    }

    #[cfg(test)]
    pub(crate) fn identity(&self, sample: &InputSample) -> Option<&str> {
        self.known(sample).map(AsRef::as_ref)
    }

    #[cfg(test)]
    pub(crate) fn anonymous_only(
        &self,
        sample: &InputSample,
        policy: &timelens_ipc::privacy::Policy,
    ) -> bool {
        self.resolve(sample, policy).anonymous_only
    }

    pub(crate) fn settled(&mut self) {
        if !self.retired.is_empty() {
            self.retired = HashMap::new();
        }
        if self.current.capacity() > self.current.len().saturating_mul(4).max(64) {
            self.current.shrink_to(self.current.len().saturating_mul(2));
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(identities: &HashMap<u64, String>) -> Self {
        Self {
            current: identities
                .iter()
                .map(|(&window, identity)| {
                    (
                        (window, 0),
                        WindowIdentity {
                            identity: Arc::from(identity.as_str()),
                            process_started_at_100ns: 0,
                            focused: false,
                        },
                    )
                })
                .collect(),
            retired: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use timelens_observer::{IdentitySource, InputSampleKind, MouseButton};

    fn window(pid: u32, name: &str) -> WindowObservation {
        WindowObservation {
            window_id: 10,
            process_id: pid,
            process_started_at_100ns: u64::from(pid),
            identity_source: IdentitySource::ExecutablePath,
            application_identity: name.into(),
            executable_path: None,
            app_user_model_id: None,
            package_identity: None,
            displayed: true,
            focused: true,
            on_current_virtual_desktop: Some(true),
            virtual_desktop_id: None,
        }
    }
    fn sample(pid: u32) -> InputSample {
        InputSample {
            minute_started_at_utc_ms: 1_700_000_000_000,
            window_id: 10,
            window_process_id: pid,
            owned: false,
            kind: InputSampleKind::Mouse(MouseButton::Left),
            count: 1,
        }
    }

    #[test]
    fn closed_versions_survive_the_drain_and_reused_handles_keep_their_process() {
        let mut ids = InputIdentities::from_windows(&[window(1, "old")]);
        ids.reconcile(&[window(2, "new")]);
        assert_eq!(ids.identity(&sample(1)), Some("old"));
        assert_eq!(ids.identity(&sample(2)), Some("new"));
        ids.settled();
        assert_eq!(ids.identity(&sample(1)), None);
        assert_eq!(ids.identity(&sample(2)), Some("new"));
        for pid in 3..1000 {
            ids.reconcile(&[window(pid, "new")]);
            ids.settled();
            assert_eq!(ids.current.len(), 1);
            assert!(ids.retired.is_empty());
        }
    }

    #[test]
    fn ambiguous_versions_do_not_guess_identity_or_expose_excluded_keys() {
        let mut ids = InputIdentities::from_windows(&[window(1, "old")]);
        ids.reconcile(&[window(1, "new")]);
        let mut policy = timelens_ipc::privacy::Policy::default();
        policy.input.insert("old".into());
        assert_eq!(ids.identity(&sample(1)), None);
        assert!(ids.anonymous_only(&sample(1), &policy));
        ids.settled();
        assert_eq!(ids.identity(&sample(1)), Some("new"));
        assert!(!ids.anonymous_only(&sample(1), &policy));
    }

    #[test]
    fn input_in_an_owned_dialog_belongs_to_its_focused_process_window() {
        let ids = InputIdentities::from_windows(&[window(1, "vault")]);
        // The dialog's owner chain ends at a hidden window that is not tracked.
        let dialog = InputSample {
            window_id: 99,
            owned: true,
            ..sample(1)
        };
        let mut policy = timelens_ipc::privacy::Policy::default();
        let resolved = ids.resolve(&dialog, &policy);
        assert_eq!(resolved.identity.map(AsRef::as_ref), Some("vault"));
        assert!(!resolved.anonymous_only);
        policy.input.insert("vault".into());
        let resolved = ids.resolve(&dialog, &policy);
        assert!(resolved.identity.is_none());
        assert!(resolved.anonymous_only);
        // A window of another process still stays unattributed.
        let other = InputSample {
            window_id: 99,
            owned: true,
            ..sample(2)
        };
        let resolved = ids.resolve(&other, &policy);
        assert!(resolved.identity.is_none() && !resolved.anonymous_only);
    }

    #[test]
    fn the_shell_does_not_count_toward_an_unfocused_file_explorer_window() {
        // A File Explorer window, open but not focused, in the shell's process.
        let explorer = WindowObservation {
            focused: false,
            ..window(4, "explorer")
        };
        let ids = InputIdentities::from_windows(&[explorer]);
        let policy = timelens_ipc::privacy::Policy::default();
        // The desktop, task switching and the taskbar have no owner.
        let desktop = InputSample {
            window_id: 65_552,
            ..sample(4)
        };
        let resolved = ids.resolve(&desktop, &policy);
        assert!(resolved.identity.is_none() && !resolved.anonymous_only);
        // The Run box is owned by a hidden shell window; Explorer is not focused.
        let run = InputSample {
            window_id: 65_560,
            owned: true,
            ..sample(4)
        };
        let resolved = ids.resolve(&run, &policy);
        assert!(resolved.identity.is_none() && !resolved.anonymous_only);
    }

    #[test]
    fn a_process_with_several_focused_identities_is_not_guessed() {
        let mut second = window(1, "other");
        second.window_id = 11;
        let ids = InputIdentities::from_windows(&[window(1, "first"), second]);
        let dialog = InputSample {
            window_id: 99,
            owned: true,
            ..sample(1)
        };
        let mut policy = timelens_ipc::privacy::Policy::default();
        assert!(ids.resolve(&dialog, &policy).identity.is_none());
        policy.input.insert("other".into());
        assert!(ids.resolve(&dialog, &policy).anonymous_only);
    }

    fn transition(kind: WindowTransitionKind, window: WindowObservation) -> WindowTransition {
        WindowTransition {
            kind,
            window,
            observed_at_utc_ms: 1_700_000_000_000,
            monotonic_ms: 1,
        }
    }

    #[test]
    fn focus_and_visibility_updates_keep_the_same_identity_allocation() {
        let original = window(1, "app");
        let mut ids = InputIdentities::from_windows(std::slice::from_ref(&original));
        let identity = Arc::clone(&ids.current[&(10, 1)].identity);
        let mut updated = original;
        updated.focused = false;
        updated.displayed = false;
        ids.apply_transitions(&[transition(WindowTransitionKind::Updated, updated.clone())]);
        ids.reconcile(&[updated]);
        assert!(Arc::ptr_eq(&identity, &ids.current[&(10, 1)].identity));
        assert!(ids.retired.is_empty());
        assert_eq!(Arc::strong_count(&identity), 2);
    }

    #[test]
    fn multiple_versions_and_late_close_keep_all_input_exclusions() {
        let mut ids = InputIdentities::from_windows(&[window(1, "first")]);
        let mut last = window(1, "last");
        last.process_started_at_100ns = 20;
        ids.apply_transitions(&[
            transition(WindowTransitionKind::Updated, window(1, "private")),
            transition(WindowTransitionKind::Opened, last.clone()),
            transition(WindowTransitionKind::Closed, window(1, "first")),
        ]);
        let mut policy = timelens_ipc::privacy::Policy::default();
        policy.input.insert("private".into());
        assert_eq!(ids.identity(&sample(1)), None);
        assert!(ids.resolve(&sample(1), &policy).anonymous_only);
        assert_eq!(ids.current[&(10, 1)].identity.as_ref(), "last");
        ids.settled();
        assert_eq!(ids.identity(&sample(1)), Some("last"));
        assert!(!ids.resolve(&sample(1), &policy).anonymous_only);
    }

    #[test]
    fn a_large_closed_set_releases_retired_entries_and_table_capacity() {
        let windows = (0..1000)
            .map(|pid| {
                let mut value = window(pid, "app");
                value.window_id = u64::from(pid) + 10;
                value
            })
            .collect::<Vec<_>>();
        let mut ids = InputIdentities::from_windows(&windows);
        ids.reconcile(&windows[..1]);
        assert_eq!(ids.retired.len(), 999);
        ids.settled();
        assert!(ids.retired.is_empty());
        assert_eq!(ids.retired.capacity(), 0);
        assert!(ids.current.capacity() <= 64);
    }
}
