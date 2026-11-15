
#[derive(Clone)]
pub struct Location<P> {
    pub parent: P,
    pub name: String,
}