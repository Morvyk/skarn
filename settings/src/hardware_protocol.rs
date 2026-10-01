//! The private hardware helper protocol. Values describe actual hardware units;
//! software brightness is a separate compositor setting.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    Discover,
    Read { token: String },
    Set { token: String, percent: f64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub token: String,
    pub label: String,
    pub connector: Option<String>,
    pub kind: String,
    pub current: Option<u32>,
    pub actual: Option<u32>,
    pub maximum: Option<u32>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reply {
    pub devices: Vec<Device>,
    pub warning: Option<String>,
}
