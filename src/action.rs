
use std::fmt;

use crate::basic_types::{Location, LowerInodeId};


pub type UserId = String;

pub trait ActionProcessor {
    fn process(&self, user: UserId, action: Action);
}

type OkOrErrno = Result<(), i32>;
type OrNothing<T> = Result<T, ()>;
type OrErrno<T> = Result<T, i32>;

pub trait LowerRepr {
    fn lower_repr(&self) -> String;
}

impl<T: LowerRepr, E: std::fmt::Debug> LowerRepr for Result<T, E>
where
    T: LowerRepr
{
    fn lower_repr(&self) -> String {
        match self {
            Ok(t) => t.lower_repr(),
            Err(e) => format!("Err({:?})", e),
        }
    }
}

impl<AH: LowerRepr> LowerRepr for Location<AH> {
    fn lower_repr(&self) -> String {
        format!("{}/{}", self.parent.lower_repr(), self.name)
    }
}

impl LowerRepr for LowerInodeId {
    fn lower_repr(&self) -> String {
        format!("{}", self)
    }
}

#[derive(Clone)]
pub struct LookupOkResult {
    pub lower_id: LowerInodeId,
    pub file_type: fuser::FileType,
}

impl LowerRepr for LookupOkResult {
    fn lower_repr(&self) -> String {
        format!("{} ({:?})", self.lower_id.lower_repr(), self.file_type)
    }
}

type LID = LowerInodeId;

#[derive(Clone)]
pub enum Action {
    Lookup { location: Location<LID>, result: OrNothing<LookupOkResult> },
    Create { location: Location<LID>, result: OrErrno<LID> },
    Unlink { location: Location<LID>, result: OkOrErrno },
    Read { file: LID },
    Write { file: LID },
    DirListing { dir: LID },
    SetAttributes { file: LID },
    MakeDirectory { location: Location<LID>, result: OrErrno<LID> },
    Hardlink { file: LID, new_location: Location<LID>, result: OkOrErrno },
    Rename { old_location: Location<LID>, new_location: Location<LID>, result: OkOrErrno },
    RemoveDirectory { location: Location<LID>, result: OkOrErrno },
    CreateSymbolicLink { location: Location<LID>, target: std::path::PathBuf, result: OrErrno<LID> },
    ReadSymbolicLink { file: LID, result: OrErrno<String> },
    MakeNode { location: Location<LID>, kind: fuser::FileType, result: OrErrno<LID> },
    SyncFile { file: LID }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Lookup { location, result } => {
                write!(f, "Lookup {} -> {}", location.lower_repr(), result.lower_repr())
            }
            Action::Read { file } => {
                write!(f, "Read {{ file: {} }}", file.lower_repr())
            }
            Action::Write { file } => {
                write!(f, "Write {{ file: {} }}", file.lower_repr())
            }
            Action::Rename { old_location, new_location, result } => {
                write!(f, "Rename {{ old_location: {}, new_location: {} }} -> {:?}", old_location.lower_repr(), new_location.lower_repr(), result)
            }
            Action::RemoveDirectory { location, result } => {
                write!(f, "RemoveDirectory {} -> {:?}", location.lower_repr(), result)
            }
            Action::Create { location, result } => {
                write!(f, "Create {} -> {}", location.lower_repr(), result.lower_repr())
            }
            Action::DirListing { dir } => {
                write!(f, "DirListing {{ dir: {} }}", dir.lower_repr())
            }
            Action::SetAttributes { file } => {
                write!(f, "SetAttributes {{ file: {} }}", file.lower_repr())
            }
            Action::Unlink { location, result } => {
                write!(f, "Unlink {} -> {:?}", location.lower_repr(), result)
            }
            Action::MakeDirectory { location, result } => {
                write!(f, "MakeDirectory {} -> {:?}", location.lower_repr(), result)
            }
            Action::Hardlink { file, new_location: newlocation, result } => {
                write!(f, "Hardlink {{ file: {}, newlocation: {} }} -> {:?}", file.lower_repr(), newlocation.lower_repr(), result)
            }
            Action::ReadSymbolicLink { file, result } => {
                write!(f, "ReadLink {{ file: {} }} -> {:?}", file.lower_repr(), result)
            }
            Action::CreateSymbolicLink { location, target, result } => {
                write!(f, "CreateSymbolicLink {{ location: {}, target: {:?} }} -> {:?}", location.lower_repr(), target, result)
            }
            Action::MakeNode { location, kind, result } => {
                write!(f, "MakeNode {{ location: {}, kind: {:?} }} -> {:?}", location.lower_repr(), kind, result)
            }
            Action::SyncFile { file } => {
                write!(f, "SyncFile {{ file: {} }}", file.lower_repr())
            }
        }
    }
}
