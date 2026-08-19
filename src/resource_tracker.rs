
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
    registered_at: Generation,
    marked_resources: boxcar::Vec<Arc<R>>,
}

struct Use<R: Resource> {
    resource: Arc<R>,
    user: Arc<ResourceUserRegistration<R>>,
    last_used: Generation,
}

impl<R: Resource> Use<R> {
    fn used_again(&self, generation: u64) {
        self.last_used.store(generation, Relaxed);
    }
}

struct ResourceToUserList<R: Resource> {
    users: boxcar::Vec<Arc<Use<R>>>,
}

// A structure to hold two ways to access writes
struct UseStore<R: Resource> {
    by_resource: HashMap<Arc<R>, ResourceToUserList<R>>,
    by_resource_and_user: HashMap<(Arc<R>, PtrKey<ResourceUserRegistration<R>>), Arc<Use<R>>>,
}

pub enum MarkResult {
    FirstMark,
    RepeatedMark,
}

impl<R: Resource> UseStore<R> {
    fn was_used_by_others_since(
        &self,
        user: &Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>,
        generation: u64
    ) -> bool {
        if let Some(resource_to_user_list)
            = self.by_resource.get(&resource) {
            for (_, use_) in resource_to_user_list.users.iter() {
                if Arc::ptr_eq(user, &use_.clone().user) {
                    continue;
                }
                if use_.last_used.load(Relaxed) >= generation {
                    return true;
                }
            }
        }
        false
    }

    fn try_reuse(
        &self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>,
        generation: u64
    ) -> Option<Arc<Use<R>>> {
        let use_key =
            (resource, PtrKey(user.clone()));
        let maybe_use = self.by_resource_and_user.get(&use_key);

        match maybe_use {
            Some(use_) => {
                use_.used_again(generation);
                Some(use_.clone())
            },
            None => None,
        }
    }

    fn new_use(
        &mut self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>,
        generation: u64
    ) -> Arc<Use<R>> {
        let use_key =
            (resource.clone(), PtrKey(user.clone()));
        let maybe_use = self.by_resource_and_user.get(&use_key);

        let use_ = match maybe_use {
            Some(use_) => {
                use_.used_again(generation);
                use_.clone()
            },
            None => {
                let new_use = Arc::new(Use {
                    resource: resource.clone(),
                    user: user.clone(),
                    last_used: Generation::new(generation),
                });
                self.by_resource_and_user.insert(
                    use_key,
                    new_use.clone(),
                );

                let resource_to_user_list =
                    self._ensure_resource_exists(resource);
                resource_to_user_list.users.push(new_use.clone());

                new_use
            }
        };
        use_
    }

    fn _ensure_resource_exists(&mut self, resource: Arc<R>) -> &mut ResourceToUserList<R> {
        self.by_resource.entry(resource)
            .or_insert(ResourceToUserList {
                users: boxcar::Vec::new(),
            })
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
    fn simple() {
        let resource = Arc::new(DummyResource { id: 1 });
        let user = Arc::new(ResourceUserRegistration {
            registered_at: Generation::new(1),
            marked_resources: boxcar::Vec::new(),

        });
        let user2 = Arc::new(ResourceUserRegistration {
            registered_at: Generation::new(2),
            marked_resources: boxcar::Vec::new(),
        });

        let mut use_store = UseStore::<DummyResource> {
            by_resource: HashMap::new(),
            by_resource_and_user: HashMap::new(),
        };

        use_store.new_use(user.clone(), resource.clone(), 1);

        let used_by_others = |use_store: &UseStore<DummyResource>, user, g: u64| {
            use_store.was_used_by_others_since(
                user,
                resource.clone(),
                g
            )
        };

        assert!(!used_by_others(&use_store, &user, 1), "User 1 should not see any other users since generation 1");

        use_store.new_use(user2.clone(), resource.clone(), 3);

        assert!(used_by_others(&use_store, &user, 1), "User 1 should see other users since generation 1");
        assert!(!used_by_others(&use_store, &user2, 2), "User 2 should not see any other users since generation 2");

        use_store.new_use(user.clone(), resource.clone(), 4);

        assert!(used_by_others(&use_store, &user2, 3), "User 2 should see other users since generation 3");

    }

    #[test]
    fn try_reuse() {
        let resource = Arc::new(DummyResource { id: 1 });
        let user = Arc::new(ResourceUserRegistration::<DummyResource> {
            registered_at: Generation::new(1),
            marked_resources: boxcar::Vec::new(),
        });

        let mut use_store = UseStore::<DummyResource> {
            by_resource: HashMap::new(),
            by_resource_and_user: HashMap::new(),
        };

        let no_use = use_store.try_reuse(user.clone(), resource.clone(), 1);
        assert!(no_use.is_none(), "There should be no use yet");

        let new_use = use_store.new_use(user.clone(), resource.clone(), 1);
        assert_eq!(new_use.last_used.load(Relaxed), 1, "The last used generation should be 1");

        let existing_use = use_store.try_reuse(user.clone(), resource.clone(), 2);
        assert!(existing_use.is_some(), "There should be an existing use now");
        assert_eq!(existing_use.unwrap().last_used.load(Relaxed), 2, "The last used generation should be updated to 2");
    }

    #[test]
    fn multiple_resources() {
        let resource1 = Arc::new(DummyResource { id: 1 });
        let resource2 = Arc::new(DummyResource { id: 2 });
        let user1 = Arc::new(ResourceUserRegistration::<DummyResource> {
            registered_at: Generation::new(1),
            marked_resources: boxcar::Vec::new(),
        });
        let user2 = Arc::new(ResourceUserRegistration::<DummyResource> {
            registered_at: Generation::new(2),
            marked_resources: boxcar::Vec::new(),
        });

        let mut use_store = UseStore::<DummyResource> {
            by_resource: HashMap::new(),
            by_resource_and_user: HashMap::new(),
        };

        use_store.new_use(user1.clone(), resource1.clone(), 1);
        use_store.new_use(user2.clone(), resource2.clone(), 2);

        assert_eq!(use_store.by_resource.len(), 2, "There should be two resources tracked");
        assert_eq!(use_store.by_resource_and_user.len(), 2, "There should be two uses tracked");

        let used_by_others =
            |user: &Arc<ResourceUserRegistration<DummyResource>>, resource: &Arc<DummyResource>, g: u64| {
                use_store.was_used_by_others_since(
                    user,
                    resource.clone(),
                    g
                )
            };

        assert!(!used_by_others(&user1, &resource1, 1),
            "User 1 should not see any other users for resource 1 since generation 1");
        assert!(used_by_others(&user2, &resource1, 1),
            "User 2 should see other users for resource 1 since generation 1");
        assert!(!used_by_others(&user2, &resource2, 2),
            "User 2 should not see any other users for resource 2 since generation 2");
        assert!(used_by_others(&user1, &resource2, 1),
            "User 2 should see other users for resource 1 since generation 1");

    }

}

// U is a user of the resource R
pub struct ResourceTracker<R: Resource> {
    use_store: RwLock<UseStore<R>>,
    current_generation: Generation,
}

impl<R: Resource> ResourceTracker<R> {
    pub fn new() -> Self {
        Self {
            use_store: RwLock::new(UseStore {
                by_resource: HashMap::new(),
                by_resource_and_user: HashMap::new(),
            }),
            current_generation: Generation::new(0),
        }
    }

    pub fn register(&self) -> Arc<ResourceUserRegistration<R>> {
        let generation = self.current_generation.fetch_add(1, atomic::Ordering::Relaxed) + 1;

        let user = Arc::new(ResourceUserRegistration {
            registered_at: Generation::new(generation),
            marked_resources: boxcar::Vec::new(),
        });

        user
    }

    pub fn mark(
        &self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> MarkResult {
        let maybe_use = {
            let use_store_fast = self.use_store.read().unwrap();
            use_store_fast.try_reuse(user.clone(), resource.clone(), self.current_generation.load(Relaxed))
        };

        if maybe_use.is_some() {
            return MarkResult::RepeatedMark;
        }

        let mut use_store_slow =
            self.use_store.write().unwrap();
        use_store_slow.new_use(
            user.clone(),
            resource.clone(),
            self.current_generation.load(Relaxed)
        );

        user.marked_resources.push(resource.clone());

        MarkResult::FirstMark
    }

    pub fn was_marked_by_others_since_registration(
        &self,
        user: Arc<ResourceUserRegistration<R>>,
        resource: Arc<R>
    ) -> bool {
        let use_store = self.use_store.read().unwrap();
        use_store.was_used_by_others_since(
            &user,
            resource.clone(),
            user.registered_at.load(Relaxed)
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

        let mark_result = tracker.mark(user1.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));
        assert!(!tracker.was_marked_by_others_since_registration(user1.clone(), resource1.clone()));
        assert!(Arc::ptr_eq(&user1.marked_resources[0], &resource1));

        let user2 = tracker.register();
        assert!(user2.marked_resources.get(0).is_none());
        let mark_result = tracker.mark(user2.clone(), resource1.clone());
        assert!(user2.marked_resources.get(0).is_some());
        assert!(matches!(mark_result, MarkResult::FirstMark));
        assert!(tracker.was_marked_by_others_since_registration(user1.clone(), resource1.clone()));
        assert!(!tracker.was_marked_by_others_since_registration(user2.clone(), resource1.clone()));

        assert!(user1.marked_resources.get(1).is_none());
        let mark_result = tracker.mark(user2.clone(), resource2.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));
        assert!(!tracker.was_marked_by_others_since_registration(user2.clone(), resource2.clone()));

        assert!(Arc::ptr_eq(&user1.marked_resources[0], &resource1));
        assert!(&user1.marked_resources.get(1).is_none());
        assert!(Arc::ptr_eq(&user2.marked_resources[0], &resource1));
        assert!(Arc::ptr_eq(&user2.marked_resources[1], &resource2));
        assert!(user2.marked_resources.get(2).is_none());

        let mark_result = tracker.mark(user1.clone(), resource2.clone());
        assert!(matches!(mark_result, MarkResult::FirstMark));
        assert!(tracker.was_marked_by_others_since_registration(user2.clone(), resource2.clone()));
        assert!(tracker.was_marked_by_others_since_registration(user1.clone(), resource2.clone()));

        assert!(Arc::ptr_eq(&user1.marked_resources[0], &resource1));
        assert!(Arc::ptr_eq(&user1.marked_resources[1], &resource2));
        assert!(user1.marked_resources.get(2).is_none());
        assert!(Arc::ptr_eq(&user2.marked_resources[0], &resource1));
        assert!(Arc::ptr_eq(&user2.marked_resources[1], &resource2));
        assert!(user2.marked_resources.get(2).is_none());

        let mark_result = tracker.mark(user1.clone(), resource1.clone());
        assert!(matches!(mark_result, MarkResult::RepeatedMark));
    }
}