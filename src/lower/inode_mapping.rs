use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Mutex;
use fuser::INodeNo;

use crate::lower::file_handler::FileHandler;
use crate::lower::fs::FileHandlerResolver;

const MAX_STATIC_FUSE_ENTRIES: u64 = 1000;

struct InodeMappingData<T> {
    access_handles: HashMap<INodeNo, T>,
    next_fuse_ino: u64,
}

impl<
    AH: Clone + Send + 'static
> PassthroughMapping for InodeMapping<AH> {
    type InodeAccessHandleType = AH;

    fn new_ino(&self) -> INodeNo {
        let mut mapping = self.0.lock().unwrap();
        let new_fuse_ino = INodeNo(mapping.next_fuse_ino);
        mapping.next_fuse_ino += 1;
        new_fuse_ino
    }

    fn insert_access_handle(
        &self,
        access_handle: Self::InodeAccessHandleType,
        ino: INodeNo,
    ) {
        let mut mapping = self.0.lock().unwrap();
        mapping.access_handles.insert(ino, access_handle);
    }

}

impl<AH> FileHandlerResolver for InodeMapping<AH>
where
    AH: Clone + Deref + 'static,
    <AH as Deref>::Target: FileHandler,
{
    type Handler = <AH as Deref>::Target;
    type DerefHandler = AH;

    fn get_file_handler(&self, inode: &INodeNo) -> Option<AH> {
        let mapping = self.0.lock().unwrap();
        mapping
            .access_handles
            .get(inode)
            .cloned()
            .map(|handle| handle)
    }
}


pub struct InodeMapping<T>(Mutex<InodeMappingData<T>>);

impl<T> InodeMapping<T>
where
{
    pub fn new() -> Self {
        Self(Mutex::new(InodeMappingData {
            access_handles: HashMap::new(),
            next_fuse_ino: MAX_STATIC_FUSE_ENTRIES,
        }))
    }
}

pub trait PassthroughMapping: Send + Sync + 'static {
    type InodeAccessHandleType;

    fn new_ino(&self) -> INodeNo;

    fn insert_access_handle(
        &self,
        access_handle: Self::InodeAccessHandleType,
        ino: INodeNo,
    );
}
