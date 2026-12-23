use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::os::fd::OwnedFd;
use fuser::FileHandle;


pub struct OpenFiles {
    open_fds: Mutex<HashMap<FileHandle, Arc<OwnedFd>>>,
    current_fh: AtomicU64,
}

impl OpenFiles {
    pub fn new() -> Self {
        OpenFiles {
            open_fds: Mutex::new(HashMap::new()),
            current_fh: AtomicU64::new(0),
        }
    }

    pub fn insert(&self, fd: OwnedFd) -> FileHandle {
        let fh = self.current_fh.fetch_add(1, Ordering::SeqCst);
        let file_handle = FileHandle(fh);
        let mut open_fds = self.open_fds.lock().unwrap();
        if open_fds.contains_key(&file_handle) {
            panic!("File handle collision: {}", fh);
        }
        open_fds.insert(file_handle, Arc::new(fd));
        file_handle
    }

    pub fn get(&self, file_handle: FileHandle) -> Option<Arc<OwnedFd>> {
        let open_fds = self.open_fds.lock().unwrap();
        open_fds.get(&file_handle).cloned()
    }

    pub fn release(&self, file_handle: FileHandle) {
        let mut open_fds = self.open_fds.lock().unwrap();
        open_fds.remove(&file_handle);
        // The fd is closed when the OwnedFd is dropped, which happens when it is removed
        // from the HashMap (which we just did) and there AND there are no
        // other references to it due to the Arc<OwnedFd>.
    }
}
