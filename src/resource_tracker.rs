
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

use crate::common::ptr_key::PtrKey;

type Generation = atomic::AtomicU64;

pub trait Resource: {}
pub trait ResourceUser: {}

pub struct ResourceUserData {
    first_appearance_generation: Generation,
}

struct Use {
    user_data: Arc<ResourceUserData>,
    last_used: Generation,
}

impl Use {
    fn used_again(&self, generation: u64) {
        self.last_used.store(generation, Relaxed);
    }
}

struct ResourceToUserList {
    users: boxcar::Vec<Arc<Use>>,
}

// A structure to hold two ways to access writes
struct UseStore<R: Resource> {
    by_resource: HashMap<PtrKey<R>, ResourceToUserList>,
    by_resource_and_user: HashMap<(PtrKey<R>, PtrKey<ResourceUserData>), Arc<Use>>,
}

impl<R: Resource> UseStore<R> {
    fn is_resource_used_by_others_since(
        &self,
        user_data: &Arc<ResourceUserData>,
        resource: Arc<R>,
        generation: u64
    ) -> bool {
        if let Some(resource_to_user_list)
            = self.by_resource.get(&PtrKey(resource)) {
            for (_, use_) in resource_to_user_list.users.iter() {
                if Arc::ptr_eq(user_data, &use_.clone().user_data) {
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
        user_data: Arc<ResourceUserData>,
        resource: Arc<R>,
        generation: u64
    ) -> Option<Arc<Use>> {
        let use_key =
            (PtrKey(resource.clone()), PtrKey(user_data.clone()));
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
        user_data: Arc<ResourceUserData>,
        resource: Arc<R>,
        generation: u64
    ) -> Arc<Use> {
        let use_key =
            (PtrKey(resource.clone()), PtrKey(user_data.clone()));
        let maybe_use = self.by_resource_and_user.get(&use_key);

        let use_ = match maybe_use {
            Some(use_) => {
                use_.used_again(generation);
                use_.clone()
            },
            None => {
                let new_use = Arc::new(Use {
                    user_data: user_data.clone(),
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

    fn _ensure_resource_exists(&mut self, resource: Arc<R>) -> &mut ResourceToUserList {
        self.by_resource.entry(PtrKey(resource))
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

    struct DummyResource {
        id: u32,
    }

    impl Resource for DummyResource {}

    #[test]
    fn simple() {
        let resource = Arc::new(DummyResource { id: 1 });
        let user_data = Arc::new(ResourceUserData {
            first_appearance_generation: Generation::new(1),
        });
        let user_data2 = Arc::new(ResourceUserData {
            first_appearance_generation: Generation::new(2),
        });

        let mut use_store = UseStore::<DummyResource> {
            by_resource: HashMap::new(),
            by_resource_and_user: HashMap::new(),
        };

        use_store.new_use(user_data.clone(), resource.clone(), 1);

        let used_by_others = |use_store: &UseStore<DummyResource>, user: &Arc<ResourceUserData>, g: u64| {
            use_store.is_resource_used_by_others_since(
                user,
                resource.clone(),
                g
            )
        };

        assert!(!used_by_others(&use_store, &user_data, 1), "User 1 should not see any other users since generation 1");

        use_store.new_use(user_data2.clone(), resource.clone(), 3);

        assert!(used_by_others(&use_store, &user_data, 1), "User 1 should see other users since generation 1");
        assert!(!used_by_others(&use_store, &user_data2, 2), "User 2 should not see any other users since generation 2");

        use_store.new_use(user_data.clone(), resource.clone(), 4);

        assert!(used_by_others(&use_store, &user_data2, 3), "User 2 should see other users since generation 3");

    }

    #[test]
    fn try_reuse() {
        let resource = Arc::new(DummyResource { id: 1 });
        let user_data = Arc::new(ResourceUserData {
            first_appearance_generation: Generation::new(1),
        });

        let mut use_store = UseStore::<DummyResource> {
            by_resource: HashMap::new(),
            by_resource_and_user: HashMap::new(),
        };

        let no_use = use_store.try_reuse(user_data.clone(), resource.clone(), 1);
        assert!(no_use.is_none(), "There should be no use yet");

        let new_use = use_store.new_use(user_data.clone(), resource.clone(), 1);
        assert_eq!(new_use.last_used.load(Relaxed), 1, "The last used generation should be 1");

        let existing_use = use_store.try_reuse(user_data.clone(), resource.clone(), 2);
        assert!(existing_use.is_some(), "There should be an existing use now");
        assert_eq!(existing_use.unwrap().last_used.load(Relaxed), 2, "The last used generation should be updated to 2");
    }

    #[test]
    fn multiple_resources() {
        let resource1 = Arc::new(DummyResource { id: 1 });
        let resource2 = Arc::new(DummyResource { id: 2 });
        let user_data1 = Arc::new(ResourceUserData {
            first_appearance_generation: Generation::new(1),
        });
        let user_data2 = Arc::new(ResourceUserData {
            first_appearance_generation: Generation::new(2),
        });

        let mut use_store = UseStore::<DummyResource> {
            by_resource: HashMap::new(),
            by_resource_and_user: HashMap::new(),
        };

        use_store.new_use(user_data1.clone(), resource1.clone(), 1);
        use_store.new_use(user_data2.clone(), resource2.clone(), 2);

        assert_eq!(use_store.by_resource.len(), 2, "There should be two resources tracked");
        assert_eq!(use_store.by_resource_and_user.len(), 2, "There should be two uses tracked");

        let used_by_others =
            |user: &Arc<ResourceUserData>, resource: &Arc<DummyResource>, g: u64| {
                use_store.is_resource_used_by_others_since(
                    user,
                    resource.clone(),
                    g
                )
            };

        assert!(!used_by_others(&user_data1, &resource1, 1),
            "User 1 should not see any other users for resource 1 since generation 1");
        assert!(used_by_others(&user_data2, &resource1, 1),
            "User 2 should see other users for resource 1 since generation 1");
        assert!(!used_by_others(&user_data2, &resource2, 2),
            "User 2 should not see any other users for resource 2 since generation 2");
        assert!(used_by_others(&user_data1, &resource2, 1),
            "User 2 should see other users for resource 1 since generation 1");

    }

}

// U is a user of the resource R
pub struct ResourceTracker<R: Resource, U: ResourceUser> {
    users: RwLock<HashMap<PtrKey<U>, Arc<ResourceUserData>>>,
    use_store: RwLock<UseStore<R>>,
    current_generation: Generation,
}

impl<R: Resource, U: ResourceUser> ResourceTracker<R, U> {
    pub fn new() -> Self {
        Self {
            use_store: RwLock::new(UseStore {
                by_resource: HashMap::new(),
                by_resource_and_user: HashMap::new(),
            }),
            users: RwLock::new(HashMap::new()),
            current_generation: Generation::new(0),
        }
    }

    pub fn user_appears(&self, user: Arc<U>) -> Arc<ResourceUserData> {
        let mut users = self.users.write().unwrap();
        let generation = self.current_generation.fetch_add(1, atomic::Ordering::Relaxed) + 1;

        let user_data = Arc::new(ResourceUserData {
            first_appearance_generation: Generation::new(generation),
        });

        (*users).insert(PtrKey(user), user_data.clone());
        user_data
    }

    pub fn use_resource(
        &self,
        user_data: Arc<ResourceUserData>,
        resource: Arc<R>
    ) -> Arc<Use> {
        let maybe_use = {
            let use_store_fast = self.use_store.read().unwrap();
            use_store_fast.try_reuse(user_data.clone(), resource.clone(), self.current_generation.load(Relaxed))
        };

        match maybe_use {
            Some(use_) => use_,
            None => {
                let mut use_store_slow = self.use_store.write().unwrap();
                use_store_slow.new_use(user_data.clone(), resource.clone(), self.current_generation.load(Relaxed))
            }
        }
    }

    pub fn is_resource_used_by_others_since_appearance(
        &self,
        user_data: Arc<ResourceUserData>,
        resource: Arc<R>
    ) -> bool {
        let use_store = self.use_store.read().unwrap();
        use_store.is_resource_used_by_others_since(
            &user_data,
            resource.clone(),
            user_data.first_appearance_generation.load(Relaxed)
        )
    }
}

#[cfg(test)]
mod test_resource_tracker {
    use super::*;

    struct DummyResource {
        id: u32,
    }

    impl Resource for DummyResource {}

    struct DummyUser {
        id: u32,
    }

    impl ResourceUser for DummyUser {}

    #[test]
    fn test_resource_tracker() {
        let tracker = ResourceTracker::<DummyResource, DummyUser>::new();

        let user1 = Arc::new(DummyUser { id: 1 });
        let user2 = Arc::new(DummyUser { id: 2 });

        let resource1 = Arc::new(DummyResource { id: 1 });
        let resource2 = Arc::new(DummyResource { id: 2 });

        let user_data1 = tracker.user_appears(user1.clone());

        tracker.use_resource(user_data1.clone(), resource1.clone());
        assert!(!tracker.is_resource_used_by_others_since_appearance(user_data1.clone(), resource1.clone()));

        let user_data2 = tracker.user_appears(user2.clone());
        tracker.use_resource(user_data2.clone(), resource1.clone());
        assert!(tracker.is_resource_used_by_others_since_appearance(user_data1.clone(), resource1.clone()));
        assert!(!tracker.is_resource_used_by_others_since_appearance(user_data2.clone(), resource1.clone()));

        tracker.use_resource(user_data2.clone(), resource2.clone());
        assert!(!tracker.is_resource_used_by_others_since_appearance(user_data2.clone(), resource2.clone()));

        tracker.use_resource(user_data1.clone(), resource2.clone());
        assert!(tracker.is_resource_used_by_others_since_appearance(user_data2.clone(), resource2.clone()));
        assert!(tracker.is_resource_used_by_others_since_appearance(user_data1.clone(), resource2.clone()));
    }
}