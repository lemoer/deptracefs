use std::{
    hash::{Hash, Hasher},
    sync::Arc,
};

pub struct PtrKey<T>(pub Arc<T>);

impl<T> PartialEq for PtrKey<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for PtrKey<T> {}

impl<T> Hash for PtrKey<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}