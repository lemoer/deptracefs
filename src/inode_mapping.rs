use std::collections::HashMap;
use std::sync::Mutex;
use fuser::INodeNo;

use crate::file_handler::FileHandler;

const MAX_STATIC_FUSE_ENTRIES: u64 = 1000;

pub trait BackRef: Clone + Send + Sync + std::fmt::Debug + std::fmt::Display + std::hash::Hash + Eq {}

impl<T> BackRef for T
where
    T: Clone + Send + Sync + std::fmt::Debug
        + std::fmt::Display + std::hash::Hash + Eq,
{}

pub trait MayHaveBackRef<B: BackRef> {
    fn get_back_ref(&self) -> Option<B>;
}

struct InodeMappingData<B, T> {
    back_refs: HashMap<B, INodeNo>,
    access_handles: HashMap<INodeNo, T>,
    next_fuse_ino: u64,
}

impl<
    B: 'static + BackRef,
    AH: MayHaveBackRef<B> + Clone + Send + 'static + FileHandler
> PassthroughMapping for InodeMapping<B, AH> {
    type InodeAccessHandleType = AH;
    type BackRefType = B;

    fn new_ino(&self) -> INodeNo {
        let mut mapping = self.0.lock().unwrap();
        let new_fuse_ino = INodeNo(mapping.next_fuse_ino);
        mapping.next_fuse_ino += 1;
        new_fuse_ino
    }

    fn back_ref(&self, back_ref: &B) -> Option<INodeNo> {
        let mapping = self.0.lock().unwrap();
        mapping.back_refs.get(back_ref).cloned()
    }

    fn insert_access_handle(
        &self,
        access_handle: &Self::InodeAccessHandleType,
        ino: INodeNo,
    ) {
        let mut mapping = self.0.lock().unwrap();

        if let Some(key) = access_handle.get_back_ref() {
            mapping.back_refs.insert(key, ino);
        }
        mapping.access_handles.insert(ino, access_handle.clone());
    }

    fn get_access_handle(&self, inode: &INodeNo) -> Option<Box<dyn FileHandler>> {
        let mapping = self.0.lock().unwrap();
        mapping
            .access_handles
            .get(inode)
            .cloned()
            .map(|handle| Box::new(handle) as Box<dyn FileHandler>)
    }
}

pub struct InodeMapping<B, T>(Mutex<InodeMappingData<B, T>>);

impl<B, T> InodeMapping<B, T>
where
    B: BackRef,
{
    pub fn new() -> Self {
        Self(Mutex::new(InodeMappingData {
            back_refs: HashMap::new(),
            access_handles: HashMap::new(),
            next_fuse_ino: MAX_STATIC_FUSE_ENTRIES,
        }))
    }
}

pub trait PassthroughMapping: Send + Sync + 'static {
    type InodeAccessHandleType: MayHaveBackRef<Self::BackRefType>;
    type BackRefType: BackRef;

    fn get_access_handle(&self, inode: &INodeNo) -> Option<Box<dyn FileHandler>>;

    fn new_ino(&self) -> INodeNo;

    fn insert_access_handle(
        &self,
        access_handle: &Self::InodeAccessHandleType,
        ino: INodeNo,
    );

    fn back_ref(&self, key: &Self::BackRefType) -> Option<INodeNo>;
}
