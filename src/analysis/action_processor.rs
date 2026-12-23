
use std::collections::HashMap;
use crate::analysis::file_id::FileIDGenerator;
use crate::analysis::file_id::FileRef;
use std::sync::Arc;
use std::sync::Mutex;

use crate::GlobalContext;
use crate::LowerLookup;
use crate::View;
use crate::action::Action;
use crate::action::LookupOkResult;
use crate::basic_types::Location;
use crate::analysis::directory_tree::DirectoryTree;
use crate::file_types::passthrough_file::ActionProcessor;
use crate::fs::LowerInodeId;
use crate::resource_tracker::AccessCase;
use crate::resource_tracker::AccessSource;
use crate::resource_tracker::ClaimCase;
use crate::resource_tracker::JustClaimedReason;
use crate::resource_tracker::LastUse;
use crate::resource_tracker::ResourceState;

fn consume_action(view: &View, action: Action) {
    println!("View {} -> Action: {}", view.id, action);
}

struct FileAnalysisState {
    // A file can be in mutliple locations due to hardlinks
    file_ref: FileRef,
}

pub struct MyActionProcessor {
    ino_tracker: HashMap<LowerInodeId, ResourceState>,
    lookup_tracker: HashMap<LowerLookup, ResourceState>,

    directory_tree: DirectoryTree,
    file_id_generator: FileIDGenerator,
    file_analysis_states: HashMap<LowerInodeId, FileAnalysisState>,
}

impl MyActionProcessor {
    pub fn new(global_context: Arc<GlobalContext>) -> Self {
        Self {
            ino_tracker: HashMap::new(),
            lookup_tracker: HashMap::new(),

            directory_tree: DirectoryTree::new(
                global_context.root_file.lower_id.clone()),
            file_id_generator: FileIDGenerator::new(),
            file_analysis_states: HashMap::new(),
        }
    }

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

    fn log_claim(&self, view: &View, claim_case: ClaimCase, action: Action, prefix: &str) {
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
                consume_action(view, action);
            }
        }
    }

    fn log_access(&self, view: &View, access_case: AccessCase, action: Action, prefix: &str) {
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
                consume_action(view, action);
            }
            AccessCase::AccessClaimed => {
                /* skip */
            }
        }
    }
}

struct DirectoryTreeChange {
    location: Location<LowerInodeId>,
    lower_id: LowerInodeId,
}

fn dir_tree_change(action: &Action) -> Option<DirectoryTreeChange> {
    match action {
        Action::Lookup {
            location,
            result: Ok(LookupOkResult {
                lower_id,
                file_type: fuser::FileType::Directory
            })
        } | Action::MakeDirectory {
            location,
            result: Ok(lower_id)
        } => {
            // Handle directory change
            let change = DirectoryTreeChange {
                lower_id: lower_id.clone(),
                location: location.clone(),
            };
            Some(change)
        }
        Action::Lookup { // File lookups or failed directory lookups
            ..
        } => None,
        Action::MakeDirectory {
            result: Err(_),
            ..
        } => None,
        Action::Create { .. } => None,
        Action::Move { .. } => todo!(),
        Action::Rename { .. } => todo!(),
        Action::SetAttributes { .. } => None,
        Action::Unlink { .. } => None,
        Action::Read { .. } => None,
        Action::DirListing { .. } => None,
        Action::Write { .. } => None,
    }
}

struct FileLocationInfo {
    location: Location<LowerInodeId>,
    file_lower_id: LowerInodeId,
}

// "file" means directories and regular files here
fn file_location_info(action: &Action) -> Option<FileLocationInfo> {
    match action {
        Action::Create {
            location,
            result: Ok(file_lower_id)
        } | Action::Lookup {
            location,
            result: Ok(LookupOkResult { lower_id: file_lower_id, .. })
        } | Action::MakeDirectory {
            location,
            result: Ok(file_lower_id)
        } => {
            Some(FileLocationInfo {
                location: location.clone(),
                file_lower_id: file_lower_id.clone(),
            })
        },
        Action::Lookup { .. } => None, // Fall through for failed lookups
        Action::Create { .. } => None, // Fall through for failed creates
        Action::MakeDirectory { .. } => None, // Fall through for failed dir cr.
        Action::Move { .. } => None,
        Action::Rename { .. } => None,
        Action::SetAttributes { .. } => None,
        Action::Unlink { .. } => None,
        Action::Read { .. } => None,
        Action::DirListing { .. } => None,
        Action::Write { .. } => None,
    }
}

impl ActionProcessor for Arc<Mutex<MyActionProcessor>> {
    fn process(&self, view: &View, action: Action) {
        let mut self_guard = self.lock().unwrap();

        if let Some(change) = dir_tree_change(&action) {
            self_guard.directory_tree.learn_directory(
                change.lower_id,
                change.location,
            );
        }

        if let Some(loc_info) = file_location_info(&action) {
            let file_lower_id = loc_info.file_lower_id;

            // Reborrow independently, so the compiler can prove valid use
            // of the code below.
            let self_mut = &mut *self_guard;
            let (
                directory_tree,
                file_id_generator,
                file_analysis_states,
            ) = (
                &self_mut.directory_tree,
                &mut self_mut.file_id_generator,
                &mut self_mut.file_analysis_states,
            );

            file_analysis_states
                .entry(file_lower_id)
                .or_insert_with(|| {
                    let maybe_first_known_path
                        = directory_tree.get_path(
                            loc_info.location.parent,
                            loc_info.location.name
                        );

                    let first_known_path =
                        maybe_first_known_path
                            .expect("Parent unlinked before file id could be generated.");

                    let file_ref
                        = file_id_generator.generate_file_id(first_known_path);

                    FileAnalysisState { file_ref }
                });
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

                let path = self_guard.directory_tree.get_path(location.parent.clone(), location.name.as_str());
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
