
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use crate::GetView;
use crate::LowerLookup;
use crate::SimpleInodeAccessHandle;
use crate::View;
use crate::action::Action;
use crate::fs::Logger;
use crate::fs::LowerInodeId;
use crate::resource_tracker::AccessCase;
use crate::resource_tracker::AccessSource;
use crate::resource_tracker::ClaimCase;
use crate::resource_tracker::JustClaimedReason;
use crate::resource_tracker::LastUse;
use crate::resource_tracker::ResourceState;

pub struct MyLogger {
    ino_tracker: HashMap<LowerInodeId, ResourceState>,
    lookup_tracker: HashMap<LowerLookup, ResourceState>,
}

impl MyLogger {
    pub fn new() -> Self {
        Self {
            ino_tracker: HashMap::new(),
            lookup_tracker: HashMap::new(),
        }
    }
}

impl Logger for Arc<Mutex<MyLogger>> {
    type InodeAccessHandleType = SimpleInodeAccessHandle;
    fn log_action(&self, action: Action<Self::InodeAccessHandleType>) {
        let view_arc = action.get_view();
        let view = view_arc.as_ref();

        match action {
            Action::Read { ref file }
            | Action::DirListing { dir: ref file } => {
                let lower_id = file.lower_id.clone();
                let access_case = self.with_ino_state_locked(lower_id, |state| {
                    state.access(view.resource_user)
                });

                self.log_access(view, access_case, action, "INO: ");
            }
            Action::Write { ref file }
            | Action::SetAttributes { ref file } => {
                let lower_id = file.lower_id.clone();
                let claim_case = self.with_ino_state_locked(lower_id, |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, claim_case, action, "INO: ");
            }
            Action::Lookup {
                ref location,
                result: _
            } | Action::Unlink {
                ref location,
                result: Err(_)
            } => {
                let parent_lower_id = location.parent.lower_id.clone();
                let access_case = self.with_lookup_state_locked(parent_lower_id, location.name.as_str(), |state| {
                    state.access(view.resource_user)
                });

                self.log_access(view, access_case, action, "LKP: ");
            }
            Action::Create { 
                ref location,
                result: Ok(ref file)
            } => {
                let parent_lower_id = location.parent.lower_id.clone();
                let lookup_claim_case = self.with_lookup_state_locked(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, lookup_claim_case, action.clone(), "LKP: ");

                let lower_id = file.lower_id.clone();
                let ino_claim_case = self.with_ino_state_locked(lower_id, |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, ino_claim_case, action, "INO: ");
            }
            Action::Unlink {
                ref location,
                result: Ok(())
            } => {
                let parent_lower_id = location.parent.lower_id.clone();
                let claim_result = self.with_lookup_state_locked(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(view.resource_user)
                });

                self.log_claim(view, claim_result, action, "LKP: ");
            }
            _ => {
                return;
            }
        };
    }
}

trait TMP {
    fn with_ino_state_locked<F, R>(&self, lower_id: LowerInodeId, f: F) -> R
        where F: FnOnce(&mut ResourceState) -> R;

    fn with_lookup_state_locked<F, R>(&self, parent_lower_id: LowerInodeId, name: &str, f: F) -> R
        where F: FnOnce(&mut ResourceState) -> R;

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action<SimpleInodeAccessHandle>, prefix: &str);

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action<SimpleInodeAccessHandle>, prefix: &str);
}

impl TMP for Arc<Mutex<MyLogger>> {
    fn with_ino_state_locked<F, R>(&self, lower_id: LowerInodeId, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let mut guard = self.lock().unwrap();

        let resource_state = guard
            .ino_tracker
            .entry(lower_id)
            .or_insert_with(|| ResourceState::new_external()); // if this file existed before, we must not have seen it before.

        f(resource_state)
    }

    fn with_lookup_state_locked<F, R>(&self, parent_lower_id: LowerInodeId, name: &str, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let lower_lookup = LowerLookup {
            parent: parent_lower_id,
            name: name.to_string(),
        };

        let mut guard = self.lock().unwrap();

        let resource_state = guard
            .lookup_tracker
            .entry(lower_lookup)
            .or_insert_with(|| ResourceState::new_external());

        f(resource_state)
    }

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action<SimpleInodeAccessHandle>, prefix: &str) {
        match claim_case {
            ClaimCase::AlreadyClaimed => { /* skip */ }
            ClaimCase::JustClaimed { reason, .. } => {
                print!("{}", prefix);
                match reason {
                    JustClaimedReason::TransferFrom { user, last_use_before_transfer } => {
                        if let LastUse::InOlderRevision = last_use_before_transfer {
                            print!("JUMP: ");
                        }
                        print!("Claimed after transfer from user {:?} with last use {:?}: ", user, last_use_before_transfer);
                    }
                    JustClaimedReason::Reclaim => {
                        print!("Reclaimed after read by other users: ");
                    }
                    JustClaimedReason::InitialClaim => {
                        print!("Initial claim: ");
                    }
                }
                view.consume_action(action);
            }
        }
    }

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action<SimpleInodeAccessHandle>, prefix: &str) {
        match access_case {
            AccessCase::AccessOther { last_use: LastUse::InRecentRevision, .. } => {
                /* skip */
            }
            AccessCase::AccessOther { source, last_use } => {
                print!("{}", prefix);
                if let LastUse::InOlderRevision = last_use {
                    print!("JUMP: ");
                }
                match source {
                    AccessSource::ExternalAccess => {
                        print!("External access: ");
                    }
                    AccessSource::ForeignOwnerAccess { owner } => {
                        print!("Foreign owner access by {:?}: ", owner);
                    }
                }
                view.consume_action(action);
            }
            AccessCase::AccessClaimed => {
                /* skip */
            }
        }
    }
}
