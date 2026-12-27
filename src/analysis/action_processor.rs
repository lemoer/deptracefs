
use std::collections::HashMap;

use crate::action::Action::CreateSymbolicLink;
use crate::analysis::file_id::FileIDGenerator;
use crate::analysis::file_id::FileRef;
use std::sync::Arc;
use std::sync::Mutex;

use crate::action::Action;
use crate::action::ActionProcessor;
use crate::action::LookupOkResult;
use crate::action::UserId;
use crate::analysis::directory_tree::DirectoryTree;
use crate::analysis::resource_tracker::AccessCase;
use crate::analysis::resource_tracker::AccessSource;
use crate::analysis::resource_tracker::ClaimCase;
use crate::analysis::resource_tracker::JustClaimedReason;
use crate::analysis::resource_tracker::LastUse;
use crate::analysis::resource_tracker::ResourceState;
use crate::analysis::resource_tracker::ResourceUserAllocater;
use crate::analysis::resource_tracker::ResourceUserRef;
use crate::basic_types::Location;
use crate::basic_types::LowerInodeId;

#[derive(Eq, Hash, PartialEq, Clone)]
struct LowerLookup {
    parent: LowerInodeId,
    name: String
}


fn consume_action(user: &UserId, action: Action) {
    println!("User {} -> Action: {}", user, action);
}

struct UserState {
    resource_user: ResourceUserRef,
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
    user_states: HashMap<UserId, UserState>,
    resource_user_allocater: ResourceUserAllocater,
}

impl MyActionProcessor {
    pub fn new(root_lower_id: LowerInodeId) -> Self {
        Self {
            ino_tracker: HashMap::new(),
            lookup_tracker: HashMap::new(),

            directory_tree: DirectoryTree::new(root_lower_id),
            file_id_generator: FileIDGenerator::new(),
            file_analysis_states: HashMap::new(),
            user_states: HashMap::new(),
            resource_user_allocater: ResourceUserAllocater::new(),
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

    fn log_claim(&self, user: &UserId, claim_case: ClaimCase, action: Action, prefix: &str) {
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
                consume_action(user, action);
            }
        }
    }

    fn log_access(&self, user: &UserId, access_case: AccessCase, action: Action, prefix: &str) {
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
                consume_action(user, action);
            }
            AccessCase::AccessClaimed => {
                /* skip */
            }
        }
    }

    fn ensure_user_state(&mut self, user: UserId) -> &mut UserState {
        self.user_states
            .entry(user)
            .or_insert_with(|| UserState {
                resource_user: self.resource_user_allocater.allocate(),
            })
    }
}

fn dir_tree_change(dir_tree: &DirectoryTree, action: &Action) {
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
            dir_tree.learn_directory(
                lower_id.clone(),
                location.clone(),
            );
        }
        Action::Rename {
            old_location,
            new_location,
            result: Ok(())
        } => {
            dir_tree.move_file(old_location.clone(), new_location.clone());
        },
        Action::RemoveDirectory { location, result: Ok(()) } => {
            dir_tree.remove_directory(location.clone());
        },
        Action::Lookup { // File lookups or failed directory lookups
            ..
        } => (),
        Action::MakeDirectory {
            result: Err(_),
            ..
        } => (),
        Action::Rename { result: Err(_), .. } => (), // Failed rename
        Action::RemoveDirectory { result: Err(_), .. } => (), // Failed remove directory
        Action::Create { .. } => (),
        Action::SetAttributes { .. } => (),
        Action::Unlink { .. } => (),
        Action::Read { .. } => (),
        Action::DirListing { .. } => (),
        Action::Write { .. } => (),
        Action::Hardlink { .. } => (),
        Action::ReadSymbolicLink { .. } => (),
        Action::CreateSymbolicLink { .. } => (),
        Action::MakeNode { .. } => (), // mknod() does not allow directory creation according to man 2 mknod
        Action::SyncFile { .. } => (), // SyncFile does not change the directory tree
    };
}

struct FileLocationInfo {
    location: Location<LowerInodeId>,
    file_lower_id: LowerInodeId,
}

// "file" means directories and regular files here
fn new_file_discovery(action: &Action) -> Option<FileLocationInfo> {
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
        } | Action::MakeNode {
            location,
            result: Ok(file_lower_id),
            kind: _, // TODO: potentially handle different file types separately?
        } | CreateSymbolicLink {
            location,
            target: _,
            result: Ok(file_lower_id),
        } => {
            Some(FileLocationInfo {
                location: location.clone(),
                file_lower_id: file_lower_id.clone(),
            })
        },
        Action::Lookup { .. } => None, // Fall through for failed lookups
        Action::Create { .. } => None, // Fall through for failed creates
        Action::MakeDirectory { .. } => None, // Fall through for failed dir cr.
        Action::MakeNode { result: Err(_), .. } => None, // Fall through for failed node creation
        Action::CreateSymbolicLink { result: Err(_), .. } => None, // Fall through for failed symlink creation
        Action::Hardlink { .. } => None, // File is already existing, so it has a FileRef already
        Action::Rename { .. } => None,   // File is already existing, so it has a FileRef already
        Action::SetAttributes { .. } => None,
        Action::Unlink { .. } => None,
        Action::Read { .. } => None,
        Action::DirListing { .. } => None,
        Action::Write { .. } => None,
        Action::RemoveDirectory { .. } => None,
        Action::ReadSymbolicLink { .. } => None,
        Action::SyncFile { .. } => None, // SyncFile does not create a new file
    }
}

impl ActionProcessor for Arc<Mutex<MyActionProcessor>> {
    fn process(&self, user: UserId, action: Action) {
        let mut self_guard = self.lock().unwrap();

        dir_tree_change(&self_guard.directory_tree, &action);

        if let Some(loc_info) = new_file_discovery(&action) {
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

        let user_state = self_guard.ensure_user_state(
            user.clone()
        );
        let resource_user = user_state.resource_user;

        // Handle access and claim tracking
        match action {
            Action::Read { ref file }
            | Action::DirListing { dir: ref file } => {
                let lower_id = file.clone();
                let access_case = self_guard.with_ino_state(lower_id, |state| {
                    state.access(resource_user)
                });

                self_guard.log_access(&user, access_case, action, "INO: ");
            }
            Action::Write { ref file }
            | Action::SetAttributes { ref file } => {
                let lower_id = file.clone();
                let claim_case = self_guard.with_ino_state(lower_id, |state| {
                    state.claim(resource_user)
                });

                self_guard.log_claim(&user, claim_case, action, "INO: ");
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
                    state.access(resource_user)
                });

                let path = self_guard.directory_tree.get_path(location.parent.clone(), location.name.as_str());
                println!("Path: {:?}", path);

                self_guard.log_access(&user, access_case, action, "LKP: ");
            }
            Action::Create { 
                ref location,
                result: Ok(ref file)
            } => {
                let parent_lower_id = location.parent.clone();
                let lookup_claim_case = self_guard.with_lookup_state(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(resource_user)
                });

                self_guard.log_claim(&user, lookup_claim_case, action.clone(), "LKP: ");

                let lower_id = file.clone();
                let ino_claim_case = self_guard.with_ino_state(lower_id, |state| {
                    state.claim(resource_user)
                });

                self_guard.log_claim(&user, ino_claim_case, action, "INO: ");
            }
            Action::Unlink {
                ref location,
                result: Ok(())
            } => {
                let parent_lower_id = location.parent.clone();
                let claim_result = self_guard.with_lookup_state(parent_lower_id, location.name.as_str(), |state| {
                    state.claim(resource_user)
                });

                self_guard.log_claim(&user, claim_result, action, "LKP: ");
            }
            _ => {
                return;
            }
        };
    }
}
