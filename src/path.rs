use std::fmt::Debug;
use std::sync::Mutex;
use std::collections::HashMap;

use crate::basic_types::Location;
use crate::fs::LowerInodeId;

#[derive(Eq, Hash, PartialEq, Clone)]
pub struct Path {
    parts: Vec<String>
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "@/{}", self.parts.join("/"))
    }
}

impl Debug for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "@/{}", self.parts.join("/"))
    }
}

enum DirLocation {
    Location(Location<LowerInodeId>),
    Unlinked,
    Root
}

pub struct DirectoryTree {
    // Only contains locations of directories, since files can have multiple
    // locations due to hardlinks.
    current_directory_locations: Mutex<HashMap<LowerInodeId, DirLocation>>,
}

impl DirectoryTree {
    pub fn new(root: LowerInodeId) -> Self {
        Self {
            current_directory_locations: Mutex::new({
                let mut m = HashMap::new();
                m.insert(root, DirLocation::Root);
                m
            })
        }
    }

    // Returns None, if a parent directory was unlinked.
    pub fn get_path(&self, parent: LowerInodeId, name: impl ToString) -> Option<Path> {
        let current_locations = self.current_directory_locations.lock().unwrap();

        let mut parts = vec![name.to_string()];
        
        let mut current = parent.clone();
        loop {
            match current_locations.get(&current) {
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
        let mut current_locations
            = self.current_directory_locations.lock().unwrap();

        let old_location 
            = current_locations.insert(dir, DirLocation::Location(location));

        if let Some(DirLocation::Location(_)) = old_location {
            return;
        }

        if !matches!(old_location, None) {
            panic!("BUG: Attempted to learn directory that already had a different location");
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

    pub fn move_directory(&self, dir: LowerInodeId, new_location: Location<LowerInodeId>) {
        let mut current_locations
            = self.current_directory_locations.lock().unwrap();

        let old_location
            = current_locations.insert(dir.clone(), DirLocation::Location(new_location));
        
        Self::_assert_action_on_regular_dir(old_location, "move");
    }

    pub fn remove_directory(&self, dir: LowerInodeId) {
        let mut current_locations = self.current_directory_locations.lock().unwrap();
        
        let old_location = current_locations.insert(dir.clone(), DirLocation::Unlinked);

        Self::_assert_action_on_regular_dir(old_location, "remove");
    }
}