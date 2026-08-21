
// Assumptions for the performance oriented design of this resource tracker:
// - R is a resource that can be tracked
// - U is a user of the resource R
//
// Events:
// - U appears (often)
// - U uses resource R (very often)
//      - Most of the time, U has already used R.
//      - Sometimes this is the first time U uses R.
// - U' checks if a resource R has another user since its appearance (very often)


use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, atomic};

use fuser::INodeNo;

use crate::common::ptr_key::PtrKey;

type Generation = atomic::AtomicU64;

pub trait Resource: Eq + std::hash::Hash {}

impl Resource for INodeNo {}

pub struct ResourceUserRegistration<R: Resource> {
    modified_resources: boxcar::Vec<Arc<R>>,
    accessed_resources: boxcar::Vec<Arc<R>>,
}

struct Use<R: Resource> {
    resource_info: Arc<ResourceInformation<R>>,
    user: Arc<ResourceUserRegistration<R>>,
    last_used: Generation,
}

impl<R: Resource> Use<R> {
    fn used_again(&self, generation: u64) {
        self.last_used.store(generation, Relaxed);
    }
}

struct ResourceInformation<R: Resource> {
    modifiers: boxcar::Vec<Arc<Use<R>>>,
    last_modifier: RwLock<Option<Arc<ResourceUserRegistration<R>>>>,
    generation: Generation,
}

impl <R: Resource> ResourceInformation<R> {
    fn new() -> Self {
        Self {
            last_modifier: RwLock::new(None),
            modifiers: boxcar::Vec::new(),
            generation: Generation::new(0),
        }
    }

    fn modification(&self, user: Arc<ResourceUserRegistration<R>>) -> u64 {
        let lock
            = &self.last_modifier;
        
        let last_modification_by = {
            let last_modifier_readguard = lock.read().unwrap();

            last_modifier_readguard.clone()
        };

        match last_modification_by {
            Some(last_modifier) => {
                if Arc::ptr_eq(&last_modifier, &user) {
                    self.generation.load(Relaxed)
                } else {
                    let mut last_modification_by_guard
                        = lock.write().unwrap();
                    *last_modification_by_guard = Some(user);
                    self.generation.fetch_add(1, Relaxed) + 1
                }
            },
            None => {
                *self.last_modifier.write().unwrap() = Some(user);
                self.generation.fetch_add(1, Relaxed) + 1
            }
        }
    }

    fn get_generation(&self) -> u64 {
        self.generation.load(Relaxed)
    }
}

// A structure to hold two ways to access writes
struct UseStore<R: Resource> {
    resource_informations: HashMap<Arc<R>, Arc<ResourceInformation<R>>>,
    modifications_by_resource_and_user: HashMap<(Arc<R>, PtrKey<ResourceUserRegistration<R>>), Arc<Use<R>>>,
    accesses_by_resource_and_user: HashMap<(Arc<R>, PtrKey<ResourceUserRegistration<R>>), Arc<Use<R>>>,
}

pub enum MarkResult {
    FirstMark,
    RepeatedMark,
    RepeatedMarkModificationByOthers
}

impl<R: Resource> UseStore<R> {
    fn was_modified_by_others_since_last_use(
        &self,
        user: &Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> bool {
        let maybe_last_use = self.maybe_last_use(user, resource.clone());

        let Some(last_use) = maybe_last_use else {
            return false;
        };

        let Some(resource_info)
            = self.resource_informations.get(&resource) else {
            return false;
        };

        for (_, modification) in resource_info.modifiers.iter() {
            if Arc::ptr_eq(user, &modification.clone().user) {
                continue;
            }

            if modification.last_used.load(Relaxed) > last_use {
                return true;
            }
        }
        false
    }

    fn maybe_last_use(
        &self,
        user: &Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> Option<u64> {
        let key = (resource.clone(), PtrKey(user.clone()));

        let maybe_modification
            = self.modifications_by_resource_and_user.get(&key);

        if let Some(modification) = maybe_modification {
            return Some(modification.last_used.load(Relaxed));
        }

        let maybe_access
            = self.accesses_by_resource_and_user.get(&key);

        if let Some(access) = maybe_access {
            return Some(access.last_used.load(Relaxed));
        }
        None
    }

    fn try_modification_again(
        &self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> Option<Arc<Use<R>>> {
        let use_key =
            (resource, PtrKey(user.clone()));
        let maybe_use
            = self.modifications_by_resource_and_user.get(&use_key);

        match maybe_use {
            Some(use_) => {
                let resource_info = use_.resource_info.clone();
                let generation = resource_info.modification(user.clone());
                use_.used_again(generation);
                Some(use_.clone())
            },
            None => None,
        }
    }

    fn modification(
        &mut self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> Arc<Use<R>> {
        let use_key =
            (resource.clone(), PtrKey(user.clone()));
        let maybe_use = 
            self.modifications_by_resource_and_user.get(&use_key);

        let use_ = match maybe_use {
            Some(use_) => {
                let generation = use_.resource_info.modification(user);
                use_.used_again(generation);
                use_.clone()
            },
            None => {
                let resource_info =
                    self._ensure_resource_info_exists(resource);

                let generation = resource_info.modification(user.clone());

                let new_use = Arc::new(Use {
                    resource_info: resource_info.clone(),
                    user: user,
                    last_used: Generation::new(generation),
                });
                self.modifications_by_resource_and_user.insert(
                    use_key,
                    new_use.clone(),
                );

                resource_info.modifiers.push(new_use.clone());

                new_use
            }
        };
        use_
    }

    fn try_access_again(
        &self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> Option<Arc<Use<R>>> {
        let use_key =
            (resource, PtrKey(user.clone()));
        let maybe_use = self.accesses_by_resource_and_user.get(&use_key);

        match maybe_use {
            Some(use_) => {
                let resource_info = use_.resource_info.clone();
                let generation = resource_info.get_generation();
                use_.used_again(generation);
                Some(use_.clone())
            },
            None => None,
        }
    }

    fn access(
        &mut self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> Arc<Use<R>> {
        let use_key =
            (resource.clone(), PtrKey(user.clone()));
        let maybe_use = 
            self.accesses_by_resource_and_user.get(&use_key);

        let use_ = match maybe_use {
            Some(use_) => {
                let resource_info = use_.resource_info.clone();
                let generation = resource_info.get_generation();
                use_.used_again(generation);
                use_.clone()
            },
            None => {
                let resource_info =
                    self._ensure_resource_info_exists(resource);

                let generation = resource_info.get_generation();

                let new_use = Arc::new(Use {
                    resource_info: resource_info.clone(),
                    user: user.clone(),
                    last_used: Generation::new(generation),
                });
                self.accesses_by_resource_and_user.insert(
                    use_key,
                    new_use.clone(),
                );
                new_use
            }
        };
        use_

    }

    fn _ensure_resource_info_exists(&mut self, resource: Arc<R>) -> Arc<ResourceInformation<R>> {
        self.resource_informations.entry(resource)
            .or_insert_with(
                || Arc::new(ResourceInformation::new()))
            .clone()
    }
}

// unit tests below
#[cfg(test)]
mod use_store_tests {
    // Note this useful idiom: importing names from outer (for mod tests) scope.
    use super::*;

    #[derive(Eq, Hash, PartialEq)]
    struct DummyResource {
        id: u32,
    }

    impl Resource for DummyResource {}

    #[test]
    fn only_modifications() {
        let resource = Arc::new(DummyResource { id: 1 });
        let user = Arc::new(ResourceUserRegistration::<DummyResource> {
            modified_resources: boxcar::Vec::new(),
            accessed_resources: boxcar::Vec::new(),
        });
        let user2 = Arc::new(ResourceUserRegistration::<DummyResource> {
            modified_resources: boxcar::Vec::new(),
            accessed_resources: boxcar::Vec::new(),
        });

        let mut use_store = UseStore::<DummyResource> {
            resource_informations: HashMap::new(),
            modifications_by_resource_and_user: HashMap::new(),
            accesses_by_resource_and_user: HashMap::new(),
        };

        let use_ = use_store.modification(user.clone(), resource.clone());
        assert!(use_.last_used.load(Relaxed) == 1, "The last used generation should be 1");

        let use2 = use_store.modification(user.clone(), resource.clone());
        assert!(use2.last_used.load(Relaxed) == 1, "The last used generation should still be 1");

        let use3 = use_store.modification(user2.clone(), resource.clone());
        assert!(use3.last_used.load(Relaxed) == 2, "The last used generation should be 2");
    }

    #[test]
    fn try_modification_again() {
        let resource = Arc::new(DummyResource { id: 1 });
        let user1 = Arc::new(ResourceUserRegistration::<DummyResource> {
            modified_resources: boxcar::Vec::new(),
            accessed_resources: boxcar::Vec::new(),
        });

        let mut use_store = UseStore::<DummyResource> {
            resource_informations: HashMap::new(),
            modifications_by_resource_and_user: HashMap::new(),
            accesses_by_resource_and_user: HashMap::new(),
        };

        let no_use = use_store.try_modification_again(user1.clone(), resource.clone());
        assert!(no_use.is_none(), "There should be no use yet");

        let new_use = use_store.modification(user1.clone(), resource.clone());
        assert_eq!(new_use.last_used.load(Relaxed), 1, "The last used generation should be 1");

        let existing_use = use_store.try_modification_again(user1.clone(), resource.clone());
        assert!(existing_use.is_some(), "There should be an existing use now");
        assert_eq!(existing_use.unwrap().last_used.load(Relaxed), 1, "The last used generation should still be 1");

        let user2 = Arc::new(ResourceUserRegistration::<DummyResource> {
            modified_resources: boxcar::Vec::new(),
            accessed_resources: boxcar::Vec::new(),
        });
        let no_use2 = use_store.try_modification_again(user2.clone(), resource.clone());
        assert!(no_use2.is_none(), "There should be no use for user2 yet");

        let new_use2 = use_store.modification(user2.clone(), resource.clone());
        assert_eq!(new_use2.last_used.load(Relaxed), 2, "The last used generation should be 2 for user2");

        let existing_use2 = use_store.try_modification_again(user2.clone(), resource.clone());
        assert!(existing_use2.is_some(), "There should be an existing use for user2 now");
        assert_eq!(existing_use2.unwrap().last_used.load(Relaxed), 2, "The last used generation should still be 2 for user2");

        let existing_use1_again = use_store.try_modification_again(user1.clone(), resource.clone());
        assert!(existing_use1_again.is_some(), "There should be an existing use for user1 again");
        assert_eq!(existing_use1_again.unwrap().last_used.load(Relaxed), 3, "The last used generation should now be 3 for user1 after user2's modification");
    }

    #[test]
    fn test_accesses() {
        let resource = Arc::new(DummyResource { id: 1 });
        let user = Arc::new(ResourceUserRegistration::<DummyResource> {
            modified_resources: boxcar::Vec::new(),
            accessed_resources: boxcar::Vec::new(),
        });

        let mut use_store = UseStore::<DummyResource> {
            resource_informations: HashMap::new(),
            modifications_by_resource_and_user: HashMap::new(),
            accesses_by_resource_and_user: HashMap::new(),
        };

        let use_ = use_store.access(user.clone(), resource.clone());
        assert!(use_.last_used.load(Relaxed) == 0, "The last used generation should be 0 for access");

        let modify = use_store.modification(user.clone(), resource.clone());
        assert!(modify.last_used.load(Relaxed) == 1, "The last used generation should be 1 for modification");

        let access_again = use_store.access(user.clone(), resource.clone());
        assert!(access_again.last_used.load(Relaxed) == 1, "The last used generation should be 1 for access after modification");
    }

    #[test]
    fn multiple_resources() {
        let resource1 = Arc::new(DummyResource { id: 1 });
        let resource2 = Arc::new(DummyResource { id: 2 });
        let user1 = Arc::new(ResourceUserRegistration::<DummyResource> {
            modified_resources: boxcar::Vec::new(),
            accessed_resources: boxcar::Vec::new(),
        });
        let user2 = Arc::new(ResourceUserRegistration::<DummyResource> {
            modified_resources: boxcar::Vec::new(),
            accessed_resources: boxcar::Vec::new(),
        });

        let mut use_store = UseStore::<DummyResource> {
            resource_informations: HashMap::new(),
            modifications_by_resource_and_user: HashMap::new(),
            accesses_by_resource_and_user: HashMap::new(),
        };

        use_store.modification(user1.clone(), resource1.clone());
        use_store.modification(user2.clone(), resource2.clone());

        assert_eq!(use_store.resource_informations.len(), 2, "There should be two resources tracked");
        assert_eq!(use_store.modifications_by_resource_and_user.len(), 2, "There should be two uses tracked");

        let modified_by_others =
            |use_store: &UseStore<DummyResource>, user: &Arc<ResourceUserRegistration<DummyResource>>, resource: &Arc<DummyResource>| {
                use_store.was_modified_by_others_since_last_use(
                    user,
                    resource.clone()
                )
            };

        assert!(!modified_by_others(&use_store, &user1, &resource1),
            "User 1 should not see any other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource1),
            "User 2 should see other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource2),
            "User 2 should not see any other users for resource 2 since generation 2");
        assert!(!modified_by_others(&use_store, &user1, &resource2),
            "User 1 should see other users for resource 2 since generation 1");

        use_store.modification(user2.clone(), resource1.clone());

        assert!(modified_by_others(&use_store, &user1, &resource1),
            "User 1 should see other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource1),
            "User 2 should see other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource2),
            "User 2 should not see any other users for resource 2 since generation 2");
        assert!(!modified_by_others(&use_store, &user1, &resource2),
            "User 1 should see other users for resource 2 since generation 1");

        use_store.modification(user2.clone(), resource1.clone());

        assert!(modified_by_others(&use_store, &user1, &resource1),
            "User 1 should see other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource1),
            "User 2 should see other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource2),
            "User 2 should not see any other users for resource 2 since generation 2");
        assert!(!modified_by_others(&use_store, &user1, &resource2),
            "User 1 should see other users for resource 2 since generation 1");

        use_store.modification(user1.clone(), resource2.clone());

        assert!(modified_by_others(&use_store, &user1, &resource1),
            "User 1 should see other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource1),
            "User 2 should see other users for resource 1 since generation 1");
        assert!(modified_by_others(&use_store, &user2, &resource2),
            "User 2 should see other users for resource 2 since generation 2");
        assert!(!modified_by_others(&use_store, &user1, &resource2),
            "User 1 should see other users for resource 2 since generation 1");
    
        use_store.modification(user2.clone(), resource2.clone());

        assert!(modified_by_others(&use_store, &user1, &resource1),
            "User 1 should see other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource1),
            "User 2 should see other users for resource 1 since generation 1");
        assert!(!modified_by_others(&use_store, &user2, &resource2),
            "User 2 should see other users for resource 2 since generation 2");
        assert!(modified_by_others(&use_store, &user1, &resource2),
            "User 1 should see other users for resource 2 since generation 1");
    }

}

// U is a user of the resource R
pub struct ResourceTracker<R: Resource> {
    use_store: RwLock<UseStore<R>>,
}

impl<R: Resource> ResourceTracker<R> {
    pub fn new() -> Self {
        Self {
            use_store: RwLock::new(UseStore {
                resource_informations: HashMap::new(),
                modifications_by_resource_and_user: HashMap::new(),
                accesses_by_resource_and_user: HashMap::new(),
            }),
        }
    }

    pub fn register(&self) -> Arc<ResourceUserRegistration<R>> {
        let user = Arc::new(ResourceUserRegistration {
            modified_resources: boxcar::Vec::new(),
            accessed_resources: boxcar::Vec::new(),
        });

        user
    }

    pub fn mark_modification(
        &self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> MarkResult {
        {
            let use_store_fast = self.use_store.read().unwrap();
            let was_modified = use_store_fast.was_modified_by_others_since_last_use(
                    &user, resource.clone());
            let maybe_use = use_store_fast.try_modification_again(user.clone(), resource.clone());

            if maybe_use.is_some() {
                return match was_modified {
                    true => MarkResult::RepeatedMarkModificationByOthers,
                    false => MarkResult::RepeatedMark
                }
            }
        };


        let mut use_store_slow =
            self.use_store.write().unwrap();
        use_store_slow.modification(
            user.clone(),
            resource.clone()
        );

        user.modified_resources.push(resource.clone());

        MarkResult::FirstMark
    }

    pub fn mark_access(
        &self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> MarkResult {
        {
            let use_store_fast = self.use_store.read().unwrap();
            let was_modified = use_store_fast.was_modified_by_others_since_last_use(
                    &user, resource.clone());
            let maybe_use = use_store_fast.try_access_again(user.clone(), resource.clone());

            if maybe_use.is_some() {
                return match was_modified {
                    true => MarkResult::RepeatedMarkModificationByOthers,
                    false => MarkResult::RepeatedMark
                }
            }
        };

        let mut use_store_slow =
            self.use_store.write().unwrap();
        use_store_slow.access(
            user.clone(),
            resource.clone()
        );

        user.accessed_resources.push(resource.clone());

        MarkResult::FirstMark
    }

    pub fn was_modified_by_others_since_last_use(
        &self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> bool {
        let use_store = self.use_store.read().unwrap();
        use_store.was_modified_by_others_since_last_use(
            &user,
            resource.clone()
        )
    }
}

#[cfg(test)]
mod test_resource_tracker {
    use std::assert_matches;

use super::*;

    #[derive(Eq, Hash, PartialEq)]
    struct DummyResource {
        id: u32,
    }

    impl Resource for DummyResource {}

    #[test]
    fn test_resource_tracker() {
        let tracker = ResourceTracker::<DummyResource>::new();

        let resource1 = Arc::new(DummyResource { id: 1 });
        let resource2 = Arc::new(DummyResource { id: 2 });

        let user1 = tracker.register();

        let mark_result = tracker.mark_modification(user1.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));
        assert!(!tracker.was_modified_by_others_since_last_use(user1.clone(), resource1.clone()));
        assert!(Arc::ptr_eq(&user1.modified_resources[0], &resource1));

        let user2 = tracker.register();
        assert!(user2.modified_resources.get(0).is_none());
        let mark_result = tracker.mark_modification(user2.clone(), resource1.clone());
        assert!(user2.modified_resources.get(0).is_some());
        assert!(matches!(mark_result, MarkResult::FirstMark));
        assert!(tracker.was_modified_by_others_since_last_use(user1.clone(), resource1.clone()));
        assert!(!tracker.was_modified_by_others_since_last_use(user2.clone(), resource1.clone()));

        assert!(user1.modified_resources.get(1).is_none());
        let mark_result = tracker.mark_modification(user2.clone(), resource2.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));
        assert!(!tracker.was_modified_by_others_since_last_use(user2.clone(), resource2.clone()));

        assert!(Arc::ptr_eq(&user1.modified_resources[0], &resource1));
        assert!(&user1.modified_resources.get(1).is_none());
        assert!(Arc::ptr_eq(&user2.modified_resources[0], &resource1));
        assert!(Arc::ptr_eq(&user2.modified_resources[1], &resource2));
        assert!(user2.modified_resources.get(2).is_none());

        let mark_result = tracker.mark_modification(user1.clone(), resource2.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));
        assert!(tracker.was_modified_by_others_since_last_use(user2.clone(), resource2.clone()));
        assert!(!tracker.was_modified_by_others_since_last_use(user1.clone(), resource2.clone()));

        assert!(Arc::ptr_eq(&user1.modified_resources[0], &resource1));
        assert!(Arc::ptr_eq(&user1.modified_resources[1], &resource2));
        assert!(user1.modified_resources.get(2).is_none());
        assert!(Arc::ptr_eq(&user2.modified_resources[0], &resource1));
        assert!(Arc::ptr_eq(&user2.modified_resources[1], &resource2));
        assert!(user2.modified_resources.get(2).is_none());

        let mark_result = tracker.mark_modification(user1.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMarkModificationByOthers));
    }

    #[test]
    fn test_results_with_modification() {
        let tracker = ResourceTracker::<DummyResource>::new();

        let resource1 = Arc::new(DummyResource { id: 1 });

        let user1 = tracker.register();
        let user2 = tracker.register();

        let mark_result = tracker.mark_modification(user1.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));

        let mark_result = tracker.mark_modification(user1.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMark));

        let mark_result = tracker.mark_modification(user2.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));

        let mark_result = tracker.mark_modification(user1.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMarkModificationByOthers));

        let mark_result = tracker.mark_modification(user1.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMark));
    }

    #[test]
    fn test_results_with_access() {
        let tracker = ResourceTracker::<DummyResource>::new();

        let resource = Arc::new(DummyResource { id: 1 });

        let user1 = tracker.register();
        let user2 = tracker.register();

        let mark_result = tracker.mark_access(user1.clone(), resource.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));

        let mark_result = tracker.mark_access(user1.clone(), resource.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMark));

        let mark_result = tracker.mark_access(user2.clone(), resource.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));

        let mark_result = tracker.mark_access(user1.clone(), resource.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMark));

        let mark_result = tracker.mark_modification(user1.clone(), resource.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));

        let mark_result = tracker.mark_access(user2.clone(), resource.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMarkModificationByOthers));

        let mark_result = tracker.mark_access(user2.clone(), resource.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMark));
    }
}