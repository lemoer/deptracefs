use std::sync::Mutex;
use std::collections::HashMap;

use crate::basic_types::Location;
use crate::basic_types::LowerInodeId;
use crate::basic_types::Path;

enum DirLocation {
    Location(Location<LowerInodeId>),
    Unlinked,
    Root
}

impl std::fmt::Display for DirLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DirLocation::Location(loc) => write!(f, "{}", loc),
            DirLocation::Unlinked => write!(f, "Unlinked"),
            DirLocation::Root => write!(f, "Root"),
        }
    }
}

pub struct DirectoryTreeData {
    // Only contains locations of directories, since files can have multiple
    // locations due to hardlinks.
    //
    // For reverse lookup: We have the Inode of a dir and want to get the parent and the name of this inode
    //                <-----
    // <ParentID>/<Name> = LowerInodeId
    reverse_lookup: HashMap<LowerInodeId, DirLocation>,
    lookup: HashMap<Location<LowerInodeId>, LowerInodeId>,
}

pub struct DirectoryTree {
    data: Mutex<DirectoryTreeData>,
}

impl DirectoryTree {
    pub fn new(root: LowerInodeId) -> Self {
        Self {
            data: Mutex::new({
                let mut reverse_lookup = HashMap::new();
                reverse_lookup.insert(root, DirLocation::Root);
                DirectoryTreeData {
                    reverse_lookup,
                    lookup: HashMap::new(),
                }
            }),
        }
    }

    // Returns None, if a parent directory was unlinked.
    pub fn get_path(&self, parent: LowerInodeId, name: impl ToString) -> Option<Path> {
        let data_lock = self.data.lock().unwrap();
        let reverse_lookup = &data_lock.reverse_lookup;

        let mut parts = vec![name.to_string()];
        
        let mut current = parent.clone();
        loop {
            match reverse_lookup.get(&current) {
                Some(DirLocation::Location(loc)) => {
                    parts.push(loc.name.clone());
                    current = loc.parent.clone();

                    if current == parent {
                        panic!("BUG: Detected a loop in the directory tree for inode {}", current);
                    }
                }
                Some(DirLocation::Unlinked) => {
                    return None;
                }
                Some(DirLocation::Root) => {
                    break;
                }
                None => {
                    panic!("BUG: Unexpected missing location for inode {}", current);
                }
            }
        }

        parts.reverse();
        Some(Path { parts })
    }

    pub fn learn_directory(&self, dir: LowerInodeId, location: Location<LowerInodeId>) {
        let mut data_lock
            = self.data.lock().unwrap();

        // old_location => where was this inode mapped before
        let old_location 
            = data_lock.reverse_lookup.insert(dir.clone(), DirLocation::Location(location.clone()));

        if let Some(DirLocation::Location(old_loc)) = old_location && old_loc != location {
            panic!("BUG: Attempted to learn directory that already had a different location {:}", old_loc);
        }
        
        // old_lower_id => what was previously mapped to this location
        let maybe_old_lower_id = data_lock.lookup.insert(location, dir.clone());

        if let Some(old_lower_id) = maybe_old_lower_id && old_lower_id != dir {
            panic!("BUG: Attempted to learn directory at a location that was already occupied by {:?}", old_lower_id);
        }
        
    }

    fn _assert_action_on_regular_dir(option: Option<DirLocation>, action_name: &str) {
        match option {
            None => {
                panic!("BUG: Attempted to {} non-existent file", action_name);
            }
            Some(DirLocation::Unlinked) => {
                panic!("BUG: Attempted to {} unlinked file", action_name);
            }
            Some(DirLocation::Root) => {
                panic!("BUG: Attempted to {} root file", action_name);
            }
            Some(DirLocation::Location(_)) => {}
        }
    }

    // If this is called on a file, which is not registered as a directory, it will simply return early.
    pub fn move_file(&self, old_location: Location<LowerInodeId>, new_location: Location<LowerInodeId>) {
        let mut data_lock
            = self.data.lock().unwrap();

        let maybe_lower_id = data_lock.lookup.remove(&old_location);

        let Some(lower_id) = maybe_lower_id else {
            // Directory was not registered, nothing to move (maybe, it's even a file, so we ignore it)
            return;
        };

        let old_location
            = data_lock.reverse_lookup.insert(
                lower_id.clone(),
                DirLocation::Location(new_location.clone())
            );

        data_lock.lookup.insert(new_location, lower_id);
        
        Self::_assert_action_on_regular_dir(old_location, "move");
    }

    pub fn remove_directory(&self, old_location: Location<LowerInodeId>) {
        let mut data_lock
            = self.data.lock().unwrap();
        
        let maybe_lower_id = data_lock.lookup.remove(&old_location);

        let Some(lower_id) = maybe_lower_id else {
            // Directory was not registered, nothing to remove (maybe, it's even a file, so we ignore it)
            return;
        };

        let old_location = data_lock.reverse_lookup.insert(
            lower_id.clone(),
            DirLocation::Unlinked
        );

        Self::_assert_action_on_regular_dir(old_location, "remove");
    }
}