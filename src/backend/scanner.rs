//! Connector hotplug scanning, CRTC assignment and minimal EDID parsing.
//!
//! This is a self-contained re-implementation of the `smithay-drm-extras` scanner:
//!
//! * [`ConnectorScanner`] diffs the connector states between two scans and reports which
//!   connectors were plugged in or unplugged.
//! * [`SimpleCrtcMapper`] assigns one CRTC to every connected connector, restoring the mapping
//!   a previous DRM master (the TTY, a display manager) left behind whenever possible.
//! * [`DrmScanner`] combines both and yields [`DrmScanEvent`]s, disconnects first.
//! * [`parse_edid`] extracts the manufacturer, the product code and the monitor name from an
//!   EDID blob so outputs can be given a meaningful make/model without a parser dependency.

use std::collections::HashMap;

use smithay::reexports::drm::control::{connector, crtc, Device as ControlDevice};

/// Tracks connector states across scans.
#[derive(Debug, Default)]
pub struct ConnectorScanner {
    connectors: HashMap<connector::Handle, connector::Info>,
}

/// Result of a [`ConnectorScanner::scan`].
#[derive(Debug, Default, Clone)]
pub struct ConnectorScanResult {
    /// Connectors that became connected since the previous scan.
    pub connected: Vec<connector::Info>,
    /// Connectors that became disconnected since the previous scan.
    pub disconnected: Vec<connector::Info>,
}

/// What happened to a connector between two scans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// The connector became connected.
    Connected,
    /// The connector became disconnected.
    Disconnected,
    /// Nothing changed (or the state is unknown).
    Unchanged,
}

/// Classifies the change of a connector state. `old` is `None` for a connector seen for the
/// first time.
pub fn classify_transition(old: Option<connector::State>, new: connector::State) -> Transition {
    use connector::State;
    match (old, new) {
        (Some(State::Connected), State::Disconnected) => Transition::Disconnected,
        (Some(State::Disconnected) | Some(State::Unknown) | None, State::Connected) => Transition::Connected,
        _ => Transition::Unchanged,
    }
}

impl ConnectorScanner {
    /// Creates an empty scanner.
    pub fn new() -> Self {
        Self::default()
    }

    /// Probes every connector of `drm` and reports the changes since the previous scan.
    pub fn scan(&mut self, drm: &impl ControlDevice) -> std::io::Result<ConnectorScanResult> {
        let resources = drm.resource_handles()?;
        let mut result = ConnectorScanResult::default();

        for info in resources
            .connectors()
            .iter()
            .filter_map(|handle| drm.get_connector(*handle, true).ok())
        {
            let new_state = info.state();
            let old_state = self.connectors.insert(info.handle(), info.clone()).map(|old| old.state());
            match classify_transition(old_state, new_state) {
                Transition::Connected => result.connected.push(info),
                Transition::Disconnected => result.disconnected.push(info),
                Transition::Unchanged => {}
            }
        }

        Ok(result)
    }

    /// All known connectors, connected or not.
    pub fn connectors(&self) -> &HashMap<connector::Handle, connector::Info> {
        &self.connectors
    }
}

/// Assigns CRTCs to connectors.
pub trait CrtcMapper {
    /// Recomputes the mapping for the given connectors (all known connectors, any state).
    fn map<'a>(
        &mut self,
        drm: &impl ControlDevice,
        connectors: impl Iterator<Item = &'a connector::Info> + Clone,
    );

    /// The CRTC currently mapped to `connector`, if any.
    fn crtc_for_connector(&self, connector: &connector::Handle) -> Option<crtc::Handle>;
}

/// Picks the first free CRTC for every connected connector, preferring the CRTC the connector is
/// already driven by.
#[derive(Debug, Default)]
pub struct SimpleCrtcMapper {
    crtcs: HashMap<connector::Handle, crtc::Handle>,
}

impl SimpleCrtcMapper {
    /// Creates an empty mapper.
    pub fn new() -> Self {
        Self::default()
    }

    fn is_available(&self, crtc: &crtc::Handle) -> bool {
        !self.crtcs.values().any(|used| used == crtc)
    }

    /// The CRTC the connector's current encoder drives, if it is still free.
    fn restored_for_connector(
        &self,
        drm: &impl ControlDevice,
        connector: &connector::Info,
    ) -> Option<crtc::Handle> {
        let encoder = drm.get_encoder(connector.current_encoder()?).ok()?;
        let crtc = encoder.crtc()?;
        self.is_available(&crtc).then_some(crtc)
    }

    /// The first free CRTC any of the connector's encoders can drive.
    fn pick_for_connector(&self, drm: &impl ControlDevice, connector: &connector::Info) -> Option<crtc::Handle> {
        let resources = drm.resource_handles().ok()?;
        connector
            .encoders()
            .iter()
            .filter_map(|handle| drm.get_encoder(*handle).ok())
            .find_map(|encoder| {
                pick_free_crtc(&resources.filter_crtcs(encoder.possible_crtcs()), |crtc| {
                    self.is_available(crtc)
                })
            })
    }
}

/// Returns the first candidate for which `is_free` holds.
pub fn pick_free_crtc(candidates: &[crtc::Handle], is_free: impl Fn(&crtc::Handle) -> bool) -> Option<crtc::Handle> {
    candidates.iter().copied().find(|crtc| is_free(crtc))
}

impl CrtcMapper for SimpleCrtcMapper {
    fn map<'a>(
        &mut self,
        drm: &impl ControlDevice,
        connectors: impl Iterator<Item = &'a connector::Info> + Clone,
    ) {
        for connector in connectors
            .clone()
            .filter(|info| info.state() != connector::State::Connected)
        {
            self.crtcs.remove(&connector.handle());
        }

        let mut needs_crtc: Vec<&connector::Info> = connectors
            .filter(|info| info.state() == connector::State::Connected)
            .filter(|info| !self.crtcs.contains_key(&info.handle()))
            .collect();

        needs_crtc.retain(|connector| {
            if let Some(crtc) = self.restored_for_connector(drm, connector) {
                self.crtcs.insert(connector.handle(), crtc);
                false
            } else {
                true
            }
        });

        for connector in needs_crtc {
            if let Some(crtc) = self.pick_for_connector(drm, connector) {
                self.crtcs.insert(connector.handle(), crtc);
            }
        }
    }

    fn crtc_for_connector(&self, connector: &connector::Handle) -> Option<crtc::Handle> {
        self.crtcs.get(connector).copied()
    }
}

/// Connector scanner plus CRTC mapper.
#[derive(Debug, Default)]
pub struct DrmScanner<M = SimpleCrtcMapper>
where
    M: CrtcMapper,
{
    connectors: ConnectorScanner,
    crtc_mapper: M,
}

/// A connector together with the CRTC that is (or was) mapped to it.
pub type DrmScanItem = (connector::Info, Option<crtc::Handle>);

/// Result of [`DrmScanner::scan_connectors`]; iterate it to get [`DrmScanEvent`]s.
#[derive(Debug, Default, Clone)]
pub struct DrmScanResult {
    /// Connectors that were plugged in since the last scan, with their new CRTC.
    pub connected: Vec<DrmScanItem>,
    /// Connectors that were unplugged since the last scan, with the CRTC they used.
    pub disconnected: Vec<DrmScanItem>,
}

/// A hotplug event.
#[derive(Debug, Clone)]
pub enum DrmScanEvent {
    /// A connector was plugged in.
    Connected {
        /// The connector.
        connector: connector::Info,
        /// The CRTC assigned to it, if one was free.
        crtc: Option<crtc::Handle>,
    },
    /// A connector was unplugged.
    Disconnected {
        /// The connector.
        connector: connector::Info,
        /// The CRTC that drove it.
        crtc: Option<crtc::Handle>,
    },
}

impl IntoIterator for DrmScanResult {
    type Item = DrmScanEvent;
    type IntoIter = std::vec::IntoIter<DrmScanEvent>;

    fn into_iter(self) -> Self::IntoIter {
        let mut events: Vec<DrmScanEvent> = self
            .disconnected
            .into_iter()
            .map(|(connector, crtc)| DrmScanEvent::Disconnected { connector, crtc })
            .collect();
        events.extend(
            self.connected
                .into_iter()
                .map(|(connector, crtc)| DrmScanEvent::Connected { connector, crtc }),
        );
        events.into_iter()
    }
}

impl<M: CrtcMapper + Default> DrmScanner<M> {
    /// Creates a scanner with a default mapper.
    pub fn new() -> Self {
        Self {
            connectors: ConnectorScanner::new(),
            crtc_mapper: M::default(),
        }
    }
}

impl<M: CrtcMapper> DrmScanner<M> {
    /// Scans the connectors and updates the CRTC mapping. Call on every udev "changed" event.
    pub fn scan_connectors(&mut self, drm: &impl ControlDevice) -> std::io::Result<DrmScanResult> {
        let scan = self.connectors.scan(drm)?;

        // Look the CRTCs of unplugged connectors up before the mapping is rebuilt.
        let disconnected = scan
            .disconnected
            .into_iter()
            .map(|info| {
                let crtc = self.crtc_mapper.crtc_for_connector(&info.handle());
                (info, crtc)
            })
            .collect();

        self.crtc_mapper
            .map(drm, self.connectors.connectors().values());

        let connected = scan
            .connected
            .into_iter()
            .map(|info| {
                let crtc = self.crtc_mapper.crtc_for_connector(&info.handle());
                (info, crtc)
            })
            .collect();

        Ok(DrmScanResult {
            connected,
            disconnected,
        })
    }

    /// All known connectors.
    pub fn connectors(&self) -> &HashMap<connector::Handle, connector::Info> {
        self.connectors.connectors()
    }

    /// The CRTC mapped to `connector`.
    pub fn crtc_for_connector(&self, connector: &connector::Handle) -> Option<crtc::Handle> {
        self.crtc_mapper.crtc_for_connector(connector)
    }

    /// Every `connector -> CRTC` mapping.
    pub fn crtcs(&self) -> impl Iterator<Item = (&connector::Info, crtc::Handle)> {
        self.connectors()
            .iter()
            .filter_map(|(handle, info)| Some((info, self.crtc_for_connector(handle)?)))
    }
}

/// Reads the raw EDID blob of a connector, if the driver exposes one.
pub fn connector_edid(device: &impl ControlDevice, connector: connector::Handle) -> Option<Vec<u8>> {
    let props = device.get_properties(connector).ok()?;
    for (handle, value) in props.iter() {
        let Ok(info) = device.get_property(*handle) else {
            continue;
        };
        if info.name().to_str() != Ok("EDID") {
            continue;
        }
        let blob = info.value_type().convert_value(*value).as_blob()?;
        if blob == 0 {
            return None;
        }
        return device.get_property_blob(blob).ok();
    }
    None
}

/// The parts of an EDID skarn cares about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdidInfo {
    /// Three-letter PNP manufacturer id (e.g. `DEL`).
    pub manufacturer: String,
    /// Manufacturer product code.
    pub product_code: u16,
    /// Monitor name from the `0xFC` display descriptor.
    pub name: Option<String>,
}

impl EdidInfo {
    /// A human readable make: the vendor name for well-known PNP ids, the id otherwise.
    pub fn make(&self) -> String {
        vendor_name(&self.manufacturer)
            .map(str::to_owned)
            .unwrap_or_else(|| self.manufacturer.clone())
    }

    /// A human readable model: the monitor name, or the product code in hex.
    pub fn model(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("{:04X}", self.product_code))
    }
}

/// Maps a few very common PNP ids to vendor names.
fn vendor_name(pnp: &str) -> Option<&'static str> {
    Some(match pnp {
        "AOC" => "AOC",
        "ACR" => "Acer",
        "AUO" => "AU Optronics",
        "AUS" => "ASUS",
        "BNQ" => "BenQ",
        "BOE" => "BOE",
        "CMN" => "Chi Mei",
        "DEL" => "Dell",
        "GBT" => "Gigabyte",
        "GSM" => "LG",
        "HWP" => "HP",
        "IVM" => "Iiyama",
        "LEN" => "Lenovo",
        "LGD" => "LG Display",
        "MSI" => "MSI",
        "PHL" => "Philips",
        "SAM" => "Samsung",
        "SNY" => "Sony",
        "VSC" => "ViewSonic",
        _ => return None,
    })
}

/// Parses the base EDID block (128 bytes). Returns `None` if the header is invalid.
pub fn parse_edid(data: &[u8]) -> Option<EdidInfo> {
    const HEADER: [u8; 8] = [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];
    if data.len() < 128 || data[..8] != HEADER {
        return None;
    }

    // Bytes 8-9: big-endian, three 5-bit letters (1 = 'A').
    let id = u16::from_be_bytes([data[8], data[9]]);
    let letter = |shift: u16| -> Option<char> {
        let value = (id >> shift) & 0x1F;
        (1..=26).contains(&value).then(|| (b'A' + (value as u8) - 1) as char)
    };
    let manufacturer: String = [letter(10), letter(5), letter(0)]
        .into_iter()
        .map(|c| c.unwrap_or('?'))
        .collect();

    let product_code = u16::from_le_bytes([data[10], data[11]]);

    // Four 18-byte descriptors at 54, 72, 90 and 108. A display descriptor starts with two zero
    // bytes; tag 0xFC is the monitor name (13 bytes, terminated by 0x0A, padded with spaces).
    let name = [54usize, 72, 90, 108].into_iter().find_map(|offset| {
        let descriptor = &data[offset..offset + 18];
        if descriptor[0] != 0 || descriptor[1] != 0 || descriptor[3] != 0xFC {
            return None;
        }
        let raw = &descriptor[5..18];
        let end = raw.iter().position(|&b| b == 0x0A).unwrap_or(raw.len());
        let text: String = raw[..end]
            .iter()
            .map(|&b| if (0x20..0x7F).contains(&b) { b as char } else { ' ' })
            .collect();
        let text = text.trim().to_owned();
        (!text.is_empty()).then_some(text)
    });

    Some(EdidInfo {
        manufacturer,
        product_code,
        name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edid_with(manufacturer: u16, product: u16, name: Option<&str>) -> Vec<u8> {
        let mut edid = vec![0u8; 128];
        edid[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        edid[8..10].copy_from_slice(&manufacturer.to_be_bytes());
        edid[10..12].copy_from_slice(&product.to_le_bytes());
        // Fill the descriptors with dummy timing data (non-zero first bytes).
        for offset in [54usize, 72, 90, 108] {
            edid[offset] = 0x01;
            edid[offset + 1] = 0x01;
        }
        if let Some(name) = name {
            let offset = 90;
            edid[offset] = 0;
            edid[offset + 1] = 0;
            edid[offset + 2] = 0;
            edid[offset + 3] = 0xFC;
            edid[offset + 4] = 0;
            let mut bytes = name.as_bytes().to_vec();
            bytes.push(0x0A);
            while bytes.len() < 13 {
                bytes.push(0x20);
            }
            edid[offset + 5..offset + 18].copy_from_slice(&bytes[..13]);
        }
        edid
    }

    #[test]
    fn parses_manufacturer_product_and_name() {
        // "DEL" = D(4) E(5) L(12) -> 00100 00101 01100 = 0x10AC
        let edid = edid_with(0x10AC, 0xA0F1, Some("DELL U2723QE"));
        let info = parse_edid(&edid).expect("valid edid");
        assert_eq!(info.manufacturer, "DEL");
        assert_eq!(info.product_code, 0xA0F1);
        assert_eq!(info.name.as_deref(), Some("DELL U2723QE"));
        assert_eq!(info.make(), "Dell");
        assert_eq!(info.model(), "DELL U2723QE");
    }

    #[test]
    fn missing_name_falls_back_to_product_code() {
        // "SAM" = S(19) A(1) M(13) -> 10011 00001 01101 = 0x4C2D
        let edid = edid_with(0x4C2D, 0x0C7A, None);
        let info = parse_edid(&edid).expect("valid edid");
        assert_eq!(info.manufacturer, "SAM");
        assert_eq!(info.name, None);
        assert_eq!(info.make(), "Samsung");
        assert_eq!(info.model(), "0C7A");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_edid(&[]).is_none());
        assert!(parse_edid(&[0u8; 128]).is_none());
        let mut edid = edid_with(0x10AC, 1, None);
        edid.truncate(100);
        assert!(parse_edid(&edid).is_none());
    }

    #[test]
    fn connector_transitions() {
        use connector::State;
        assert_eq!(classify_transition(None, State::Connected), Transition::Connected);
        assert_eq!(classify_transition(None, State::Disconnected), Transition::Unchanged);
        assert_eq!(classify_transition(Some(State::Disconnected), State::Connected), Transition::Connected);
        assert_eq!(classify_transition(Some(State::Unknown), State::Connected), Transition::Connected);
        assert_eq!(classify_transition(Some(State::Connected), State::Disconnected), Transition::Disconnected);
        assert_eq!(classify_transition(Some(State::Connected), State::Connected), Transition::Unchanged);
        assert_eq!(classify_transition(Some(State::Connected), State::Unknown), Transition::Unchanged);
    }

    #[test]
    fn picks_the_first_free_crtc() {
        let candidates: Vec<crtc::Handle> = [10u32, 11, 12]
            .into_iter()
            .filter_map(std::num::NonZeroU32::new)
            .map(crtc::Handle::from)
            .collect();
        assert_eq!(candidates.len(), 3);
        let taken = candidates[0];
        let picked = pick_free_crtc(&candidates, |crtc| *crtc != taken);
        assert_eq!(picked, Some(candidates[1]));
        assert_eq!(pick_free_crtc(&candidates, |_| false), None);
    }
}
