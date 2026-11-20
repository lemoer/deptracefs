
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use crate::GlobalContext;
use crate::LowerLookup;
use crate::View;
use crate::action::Action;
use crate::action::LookupOkResult;
use crate::file_types::passthrough_file::Logger;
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

    global_ctx: GlobalContext,
}

impl MyLogger {
    pub fn new(global_context: GlobalContext) -> Self {
        Self {
            ino_tracker: HashMap::new(),
            lookup_tracker: HashMap::new(),
            global_ctx: global_context,
        }
    }
}

impl Logger for Arc<Mutex<MyLogger>> {
    fn log_action(&self, view: &View, action: Action<LowerInodeId>) {
        let mut self_guard = self.lock().unwrap();

        // Handle directory tree changes
        match action {
            Action::Lookup {
                ref location,
                result: Ok(LookupOkResult { ref lower_id, file_type: fuser::FileType::Directory })
            } => {
                self_guard.global_ctx.directory_tree.learn_directory(lower_id.clone(), location.clone());
            }
            _ => {}
        }

        // Handle access and claim tracking
        match action {
            Action::Read { ref file }
            | Action::DirListing { dir: ref file } => {
                let lower_id = file.clone();
                let access_case = self_guard.with_ino_state(lower_id, |state| {
                    state.access(view.resource_user)
                });

                self_guard.log_access(view, access_case, action, "INO: ");
            }
            Action::Write { ref file }
            | Action::SetAttributes { ref file } => {
                let lower_id = file.clone();
                let claim_case = self_guard.with_ino_state(lower_id, |state| {
                    state.claim(view.resource_user)
                });

                self_guard.log_claim(view, claim_case, action, "INO: ");
            }
            Action::Lookup {
                ref location,
                result: _
            } | Action::Unlink {
                ref location,
                result: Err(_)
            } => {
                let parent_lower_id = location.parent.clone();
                let access_case = self_guard.with_lookup_state(parent_lower_id, location.name.as_str(), |state| {
                    state.access(view.resource_user)
                });

                let path = self_guard.global_ctx.directory_tree.get_path(location.parent.clone(), location.name.as_str());
                println!("Path: {:?}", path);

                self_guard.log_access(view, access_case, action, "LKP: ");
            }
            Action::Create { 
                ref location,
                result: Ok(ref file)
            } => {
                let parent_lower_id = location.parent.clone();
                let lookup_claim_case = self_guard.with_lookup_state(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(view.resource_user)
                });

                self_guard.log_claim(view, lookup_claim_case, action.clone(), "LKP: ");

                let lower_id = file.clone();
                let ino_claim_case = self_guard.with_ino_state(lower_id, |state| {
                    state.claim(view.resource_user)
                });

                self_guard.log_claim(view, ino_claim_case, action, "INO: ");
            }
            Action::Unlink {
                ref location,
                result: Ok(())
            } => {
                let parent_lower_id = location.parent.clone();
                let claim_result = self_guard.with_lookup_state(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(view.resource_user)
                });

                self_guard.log_claim(view, claim_result, action, "LKP: ");
            }
            _ => {
                return;
            }
        };
    }
}

trait TMP {
    fn with_ino_state<F, R>(&mut self, lower_id: LowerInodeId, f: F) -> R
        where F: FnOnce(&mut ResourceState) -> R;

    fn with_lookup_state<F, R>(&mut self, parent_lower_id: LowerInodeId, name: &str, f: F) -> R
        where F: FnOnce(&mut ResourceState) -> R;

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action<LowerInodeId>, prefix: &str);

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action<LowerInodeId>, prefix: &str);
}

impl TMP for MyLogger {
    fn with_ino_state<F, R>(&mut self, lower_id: LowerInodeId, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let resource_state = self
            .ino_tracker
            .entry(lower_id)
            .or_insert_with(|| ResourceState::new_external()); // if this file existed before, we must not have seen it before.

        f(resource_state)
    }

    fn with_lookup_state<F, R>(&mut self, parent_lower_id: LowerInodeId, name: &str, f: F) -> R
    where F: FnOnce(&mut ResourceState) -> R {
        let lower_lookup = LowerLookup {
            parent: parent_lower_id,
            name: name.to_string(),
        };

        let resource_state = self
            .lookup_tracker
            .entry(lower_lookup)
            .or_insert_with(|| ResourceState::new_external());

        f(resource_state)
    }

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action<LowerInodeId>, prefix: &str) {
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

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action<LowerInodeId>, prefix: &str) {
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
