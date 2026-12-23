//! Connection-scoped global registrations (`scope = "all"` / session-scoped contract and service
//! registrations) and their release bookkeeping.

use super::*;

#[derive(Clone)]
pub(super) enum GlobalRegistrationKind {
    Contract {
        service: String,
        method: String,
        validated_arguments: J,
        callback_names: Vec<String>,
        release_on: mare_kernel::contracts::ReleaseOn,
    },
    Service {
        definition: proto::services::RegisterParams,
    },
}

#[derive(Clone)]
pub(super) struct GlobalRegistrationRecord {
    pub kind: GlobalRegistrationKind,
    pub scope: ResolvedRegistrationScope,
    pub active_session_instances: std::collections::BTreeSet<String>,
    pub confirmed: bool,
}

#[derive(Default)]
pub(super) struct GlobalRegistrations {
    pub by_id: std::collections::BTreeMap<String, GlobalRegistrationRecord>,
    pub order: Vec<String>,
}

impl GlobalRegistrations {
    pub fn insert(&mut self, id: String, record: GlobalRegistrationRecord) {
        if !self.by_id.contains_key(&id) {
            self.order.push(id.clone());
        }
        self.by_id.insert(id, record);
    }

    pub fn remove(&mut self, id: &str) -> Option<GlobalRegistrationRecord> {
        self.order.retain(|gid| gid != id);
        self.by_id.remove(id)
    }

    /// Remove registrations that release on client `callbacks` withdrawal (`services.register` and
    /// contract registrations with declared callback names and `release_on == ReleaseOn::Callbacks`)
    /// and return their registration IDs so active session kernels can release them immediately.
    /// Registrations with `release_on == ReleaseOn::Never` stay installed and fail closed when the
    /// callback channel is cleared.
    pub fn take_withdrawn_callback_ids(&mut self) -> Vec<String> {
        let removed: Vec<String> = self
            .by_id
            .iter()
            .filter_map(|(id, rec)| match &rec.kind {
                GlobalRegistrationKind::Service { .. } => Some(id.clone()),
                GlobalRegistrationKind::Contract { callback_names, release_on, .. }
                    if !callback_names.is_empty() && *release_on == mare_kernel::contracts::ReleaseOn::Callbacks =>
                {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for id in &removed {
            self.remove(id);
        }
        removed
    }

    /// Remove and return registration IDs owned by `session_id` that declare `release_on = "ui_detach"`.
    pub fn take_ui_detach_ids(&mut self, session_id: &str) -> Vec<String> {
        let removed: Vec<String> = self
            .by_id
            .iter()
            .filter_map(|(id, rec)| match (&rec.kind, &rec.scope) {
                (GlobalRegistrationKind::Contract { release_on, .. }, ResolvedRegistrationScope::Session(sid))
                    if *release_on == mare_kernel::contracts::ReleaseOn::UiDetach && sid == session_id =>
                {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for id in &removed {
            self.remove(id);
        }
        removed
    }

    /// Remove any remaining `release_on = "ui_detach"` records on connection cleanup.
    pub fn clear_ui_detach_ids(&mut self) {
        let removed: Vec<String> = self
            .by_id
            .iter()
            .filter_map(|(id, rec)| match &rec.kind {
                GlobalRegistrationKind::Contract { release_on, .. }
                    if *release_on == mare_kernel::contracts::ReleaseOn::UiDetach =>
                {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for id in &removed {
            self.remove(id);
        }
    }

    pub fn all_scoped_entries(&self) -> Vec<(String, GlobalRegistrationRecord)> {
        self.order
            .iter()
            .filter_map(|gid| {
                self.by_id
                    .get(gid)
                    .filter(|rec| rec.confirmed && matches!(rec.scope, ResolvedRegistrationScope::All))
                    .map(|rec| (gid.clone(), rec.clone()))
            })
            .collect()
    }

    pub fn on_session_closed(&mut self, session_id: &str) {
        let mut to_remove = Vec::new();
        for (gid, rec) in self.by_id.iter_mut() {
            rec.active_session_instances.remove(session_id);
            if matches!(&rec.scope, ResolvedRegistrationScope::Session(sid) if sid == session_id)
                && rec.active_session_instances.is_empty()
            {
                to_remove.push(gid.clone());
            }
        }
        for gid in to_remove {
            self.remove(&gid);
        }
    }
}
