
use std::collections::HashSet;

type ResourceUserRef = u64;

struct ResourceUserAllocater {
    next_id: ResourceUserRef,
}

impl ResourceUserAllocater {
    fn new() -> Self {
        Self { next_id: 0 }
    }

    fn allocate(&mut self) -> ResourceUserRef {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

enum ResourceState {
    OwnedResourceState {
        generation: u64,
        owner: ResourceUserRef,
        sealed: bool, // any foreign access seals the resource, which means a new generation
                      // will be required for further modifications
        foreign_accessors: HashSet<ResourceUserRef>,
    },
    ImportedResourceState {
        accessors: HashSet<ResourceUserRef>
    },
}

enum JustClaimedReason {
    TransferFrom(ResourceUserRef),
    Reclaim,
    InitialClaim,
}

enum ClaimCase {
    AlreadyClaimed,
    JustClaimed { new_generation: u64, reason: JustClaimedReason },
}

enum AccessSource {
    ExternalAccess,
    ForeignOwnerAccess { owner: ResourceUserRef, generation: u64 },
}

enum AccessCase {
    AccessOther { source: AccessSource, was_accessed_before: bool },
    AccessClaimed, // We access some resource, which is already claimed by the user
}

impl ResourceState {
    fn create(owner: ResourceUserRef) -> Self {
        Self::OwnedResourceState {
            generation: 0,
            owner,
            sealed: false,
            foreign_accessors: HashSet::new(),
        }
    }

    fn imported() -> Self {
        Self::ImportedResourceState {
            accessors: HashSet::new(),
        }
    }

    fn next_generation(&self) -> u64 {
        match self {
            Self::ImportedResourceState { .. } => 0,
            Self::OwnedResourceState { generation, .. } => generation + 1,
        }
    }

    fn claim(&mut self, new_owner: ResourceUserRef) -> ClaimCase {
        let maybe_generation_change_reason = match *self {
            Self::ImportedResourceState { .. } => Some(JustClaimedReason::InitialClaim),
            Self::OwnedResourceState {
                sealed,
                owner: old_owner, 
                generation: old_generation, .. 
            } => {
                match (old_owner == new_owner, sealed) {
                    (false, _) => Some(JustClaimedReason::TransferFrom(old_owner)),
                    (true, true) => Some(JustClaimedReason::Reclaim),
                    (true, false) => None,
                }
            }
        };

        let Some(reason) = maybe_generation_change_reason else {
            return ClaimCase::AlreadyClaimed;
        };

        let new_generation = self.next_generation();

        let new_state = Self::OwnedResourceState {
            generation: new_generation,
            owner: new_owner,
            sealed: false,
            foreign_accessors: HashSet::new(),
        };

        *self = new_state;

        ClaimCase::JustClaimed { new_generation, reason }
    }

    fn access(&mut self, user: ResourceUserRef) -> AccessCase {
        match self {
            Self::ImportedResourceState {
                accessors
            } => {
                let was_accessed_before = accessors.insert(user);

                return AccessCase::AccessOther {
                    source: AccessSource::ExternalAccess,
                    was_accessed_before
                }
            }
            Self::OwnedResourceState {
                owner, 
                generation,
                sealed,
                foreign_accessors,
            } => {
                if *owner == user {
                    return AccessCase::AccessClaimed;
                }

                *sealed = true;

                let was_accessed_before = foreign_accessors.insert(user);

                return AccessCase::AccessOther {
                    source: AccessSource::ForeignOwnerAccess {
                        owner: *owner,
                        generation: *generation
                    },
                    was_accessed_before
                }
            },
        }
    }
}