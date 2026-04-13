#[derive(Clone, Debug)]
pub struct BtDevice {
    pub id: String,
    pub name: String,
    pub battery: Option<u8>, // 0–100
}
