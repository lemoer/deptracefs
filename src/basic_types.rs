use std::fmt::Debug;

#[derive(Clone)]
pub struct Location<P> {
    pub parent: P,
    pub name: String,
}

#[derive(Eq, Hash, PartialEq, Clone)]
pub struct Path {
    pub parts: Vec<String>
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