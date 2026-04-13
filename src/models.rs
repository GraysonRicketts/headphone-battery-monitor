#[derive(Clone, Debug)]
pub struct BtDevice {
    pub id: String,
    pub name: String,
    pub battery: Option<u8>, // 0–100
}

#[derive(Clone, Debug, Default)]
pub struct AppData {
    pub devices: Vec<BtDevice>,
    pub pinned_id: Option<String>,
}
