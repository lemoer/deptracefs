
use std::{collections::{HashMap, HashSet}};

pub type ResourceUserRef = u64;

pub struct ResourceUserAllocater {
    next_id: ResourceUserRef,
}

impl ResourceUserAllocater {
    pub fn new() -> Self {
        Self { next_id: 0 }
    }

    pub fn allocate(&mut self) -> ResourceUserRef {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revision {
    External,
    Generation(u64)
}

pub enum ResourceState {
    OwnedResourceState {
        generation: u64,
        owner: ResourceUserRef,
        sealed: bool, // any foreign access seals the resource, which means a new generation
                      // will be required for further modifications
        revisions_known_to_users: HashMap<ResourceUserRef, Revision>,
    },
    ImportedResourceState {
        users: HashSet<ResourceUserRef>
    },
}

impl ResourceState {
    pub fn revision(&self) -> Revision{
        match self {
            Self::ImportedResourceState { .. } => Revision::External,
            Self::OwnedResourceState { generation, .. } => Revision::Generation(*generation),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastUse {
    Never,
    InOlderRevision,
    InRecentRevision,
}

pub enum JustClaimedReason {
    TransferFrom { user: ResourceUserRef, last_use_before_transfer: LastUse },
    Reclaim,
    InitialClaim,
}

pub enum ClaimCase {
    AlreadyClaimed,
    JustClaimed { new_generation: u64, reason: JustClaimedReason },
}

pub enum AccessSource {
    ExternalAccess,
    ForeignOwnerAccess { owner: ResourceUserRef },
}

pub enum AccessCase {
    AccessOther { source: AccessSource, last_use: LastUse },
    AccessClaimed, // We access some resource, which is currently claimed by the user
}

fn convert_hashset_to_hashmap<K: Clone + Eq + std::hash::Hash, V: Clone>(users: &HashSet<K>, v: V) -> HashMap<K, V> {
    users
        .into_iter()
        .map(|u| (u.clone(), v.clone()))
        .collect()
}

impl ResourceState {
    pub fn new_owned(owner: ResourceUserRef) -> Self {
        Self::OwnedResourceState {
            generation: 0,
            owner,
            sealed: false,
            revisions_known_to_users: HashMap::new(),
        }
    }

    pub fn new_external() -> Self {
        Self::ImportedResourceState {
            users: HashSet::new(),
        }
    }

    fn next_generation(&self) -> u64 {
        match self {
            Self::ImportedResourceState { .. } => 0,
            Self::OwnedResourceState { generation, .. } => generation + 1,
        }
    }

    fn get_last_use(&self, user: &ResourceUserRef) -> LastUse {
        match self {
            Self::ImportedResourceState { users } => {
                if users.contains(&user) {
                    LastUse::InRecentRevision
                } else {
                    LastUse::Never
                }
            }
            Self::OwnedResourceState {
                revisions_known_to_users,
                generation: current_generation,
                ..
            } => {
                match revisions_known_to_users.get(user) {
                    Some(Revision::External) => LastUse::InOlderRevision,
                    Some(Revision::Generation(generation)) if generation == current_generation => LastUse::InRecentRevision,
                    Some(Revision::Generation(_)) => LastUse::InOlderRevision,
                    None => LastUse::Never,
                }
            }
        }
    }

    pub fn claim(&mut self, new_owner: ResourceUserRef) -> ClaimCase {
        let maybe_generation_change_reason = match *self {
            Self::ImportedResourceState { .. } => Some(JustClaimedReason::InitialClaim),
            Self::OwnedResourceState {
                sealed,
                owner: old_owner,
                ..
            } => {
                match (old_owner == new_owner, sealed) {
                    (false, _) => Some(JustClaimedReason::TransferFrom { user: old_owner, last_use_before_transfer: self.get_last_use(&new_owner) }),
                    (true, true) => Some(JustClaimedReason::Reclaim),
                    (true, false) => None,
                }
            }
        };

        let Some(reason) = maybe_generation_change_reason else {
            return ClaimCase::AlreadyClaimed;
        };

        let new_generation = self.next_generation();

        match self {
            Self::ImportedResourceState { 
                users
            } => {
                let mut revisions_known_to_users = convert_hashset_to_hashmap(users, Revision::External);
                revisions_known_to_users.insert(new_owner, Revision::Generation(new_generation));

                *self = Self::OwnedResourceState {
                    generation: new_generation,
                    owner: new_owner,
                    sealed: false,
                    revisions_known_to_users,
                };
            }
            Self::OwnedResourceState {
                owner,
                sealed,
                generation,
                revisions_known_to_users,
                ..
            } => {
                *sealed = false;
                *owner = new_owner;
                *generation = new_generation;
                revisions_known_to_users.insert(new_owner, Revision::Generation(new_generation));
            }
        }
        ClaimCase::JustClaimed { new_generation, reason }
    }

    pub fn access(&mut self, user: ResourceUserRef) -> AccessCase {
        let last_use = self.get_last_use(&user);

        match self {
            Self::ImportedResourceState {
                users
            } => {
                users.insert(user);

                return AccessCase::AccessOther {
                    source: AccessSource::ExternalAccess,
                    last_use,
                }
            }
            Self::OwnedResourceState {
                owner, 
                generation,
                sealed,
                revisions_known_to_users
            } => {
                if *owner == user {
                    return AccessCase::AccessClaimed;
                }

                *sealed = true;

                revisions_known_to_users.insert(user, Revision::Generation(*generation));

                return AccessCase::AccessOther {
                    source: AccessSource::ForeignOwnerAccess {
                        owner: *owner,
                    },
                    last_use,
                }
            },
        }
    }
}