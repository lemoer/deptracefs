use std::collections::HashMap;
use std::sync::Mutex;
use fuser::INodeNo;

const MAX_STATIC_FUSE_ENTRIES: u64 = 1000;

pub trait Key: Clone + Send + Sync + std::fmt::Debug + std::fmt::Display + std::hash::Hash + Eq {}

impl<T> Key for T
where
    T: Clone + Send + Sync + std::fmt::Debug
        + std::fmt::Display + std::hash::Hash + Eq,
{}

pub trait GetKey {
    type KeyType: Key;

    fn get_key(&self) -> Option<Self::KeyType>;
}

struct InodeMappingData<K, T> {
    key_to_fuse: HashMap<K, INodeNo>,
    access_handles: HashMap<INodeNo, T>,
    next_fuse_ino: u64,
}

impl<
    K: 'static + Key,
    AH: GetKey<KeyType = K> + Clone + Send + 'static
> PassthroughMapping for InodeMapping<K, AH> {
    type InodeAccessHandleType = AH;
    type KeyType = K;

    fn new_ino(&self) -> INodeNo {
        let mut mapping = self.0.lock().unwrap();
        let new_fuse_ino = INodeNo(mapping.next_fuse_ino);
        mapping.next_fuse_ino += 1;
        new_fuse_ino
    }

    fn get_ino(&self, key: &K) -> Option<INodeNo> {
        let mapping = self.0.lock().unwrap();
        mapping.key_to_fuse.get(key).cloned()
    }

    fn insert_access_handle(
        &self,
        access_handle: &Self::InodeAccessHandleType,
        ino: INodeNo,
    ) {
        let mut mapping = self.0.lock().unwrap();

        if let Some(key) = access_handle.get_key() {
            mapping.key_to_fuse.insert(key, ino);
        }
        mapping.access_handles.insert(ino, access_handle.clone());
    }

    fn get_access_handle(&self, inode: &INodeNo) -> Option<AH> {
        let mapping = self.0.lock().unwrap();
        mapping.access_handles.get(inode).cloned()
    }
}

pub struct InodeMapping<K, T>(Mutex<InodeMappingData<K, T>>);

impl<K, T> InodeMapping<K, T>
where
    K: Key,
{
    pub fn new() -> Self {
        Self(Mutex::new(InodeMappingData {
            key_to_fuse: HashMap::new(),
            access_handles: HashMap::new(),
            next_fuse_ino: MAX_STATIC_FUSE_ENTRIES,
        }))
    }
}

pub trait PassthroughMapping: Send + Sync + 'static {
    type InodeAccessHandleType: GetKey;
    type KeyType;

    fn get_access_handle(&self, inode: &INodeNo) -> Option<Self::InodeAccessHandleType>;

    fn new_ino(&self) -> INodeNo;

    fn insert_access_handle(
        &self,
        access_handle: &Self::InodeAccessHandleType,
        ino: INodeNo,
    );

    fn get_ino(&self, key: &Self::KeyType) -> Option<INodeNo>;
}
