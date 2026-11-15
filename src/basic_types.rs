
#[derive(Clone)]
pub struct LocationAccessHandle<AH> {
    pub parent_access_handle: AH,
    pub name: String,
}

pub fn to_location_access<AH>(from: AH, name: String) -> LocationAccessHandle<AH> {
    LocationAccessHandle {
        parent_access_handle: from,
        name: name,
    }
}