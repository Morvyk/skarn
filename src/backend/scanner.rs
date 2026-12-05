//! Connector hotplug scanning, CRTC assignment and minimal EDID parsing.
//!
//! This is a self-contained re-implementation of the `smithay-drm-extras` scanner:
//!
//! * [`ConnectorScanner`] diffs the connector states between two scans and reports which
//!   connectors were plugged in or unplugged.
//! * [`SimpleCrtcMapper`] assigns one CRTC to every connected connector, restoring the mapping
//!   a previous DRM master (the TTY, a display manager) left behind whenever possible.
//! * [`DrmScanner`] combines both and yields [`DrmScanEvent`]s, disconnects first.
//! * [`parse_edid`] extracts the manufacturer, the product code, the serial number and string,
//!   the monitor name, the display chromaticities and the HDR capabilities (CTA-861 HDR static
//!   metadata and colorimetry data blocks) from an EDID blob so outputs can be given a
//!   meaningful make/model, an identity that recognises the monitor again
//!   ([`OutputIdentity`]) and an HDR mode without a parser dependency.

use std::collections::HashMap;

use smithay::reexports::drm::control::{connector, crtc, Device as ControlDevice};

use crate::color::{Chromaticity, Primaries};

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

/// The kernel's names (`DP-1`) of every connector of `device`, connected or not.
pub fn connector_names(device: &impl ControlDevice) -> Vec<String> {
    let Ok(resources) = device.resource_handles() else {
        return Vec::new();
    };
    resources
        .connectors()
        .iter()
        .filter_map(|handle| device.get_connector(*handle, false).ok())
        .map(|info| super::apply::output_name(&info))
        .collect()
}

/// Whether the driver says a connector's display is no monitor of a desktop (the connector
/// property `non-desktop`: a VR headset, above all). False where the property is missing.
pub fn connector_non_desktop(device: &impl ControlDevice, connector: connector::Handle) -> bool {
    let Ok(props) = device.get_properties(connector) else {
        return false;
    };
    for (handle, value) in props.iter() {
        let Ok(info) = device.get_property(*handle) else {
            continue;
        };
        if info.name().to_str() == Ok("non-desktop") {
            return non_desktop_value(*value);
        }
    }
    false
}

/// What a `non-desktop` property's raw value says (a range of 0 to 1).
pub fn non_desktop_value(raw: u64) -> bool {
    raw != 0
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

/// HDR capabilities advertised by the CTA-861 extension block of an EDID.
///
/// `pq`, `hlg` and `bt2020_rgb` come from the HDR static metadata data block (extended tag 6)
/// and the colorimetry data block (extended tag 5). The luminances are the "desired content"
/// values of the HDR static metadata block, decoded with the CTA-861.3 formulas
/// (`max = 50 * 2^(v/32)`, `min = max * (v/255)^2 / 100`), in cd/m²; `None` when the display
/// does not indicate them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HdrCapabilities {
    /// SMPTE ST 2084 (PQ) EOTF supported.
    pub pq: bool,
    /// ITU-R BT.2100 hybrid log-gamma EOTF supported.
    pub hlg: bool,
    /// BT.2020 RGB colorimetry supported.
    pub bt2020_rgb: bool,
    /// Desired content maximum luminance, cd/m².
    pub max_luminance: Option<f32>,
    /// Desired content maximum frame-average luminance, cd/m².
    pub max_fall: Option<f32>,
    /// Desired content minimum luminance, cd/m².
    pub min_luminance: Option<f32>,
}

impl HdrCapabilities {
    /// Whether the display can be driven in PQ / BT.2020 RGB mode.
    pub fn supports_pq_bt2020(&self) -> bool {
        self.pq && self.bt2020_rgb
    }
}

/// The parts of an EDID skarn cares about.
#[derive(Debug, Clone, PartialEq)]
pub struct EdidInfo {
    /// Three-letter PNP manufacturer id (e.g. `DEL`).
    pub manufacturer: String,
    /// Manufacturer product code.
    pub product_code: u16,
    /// The 32-bit serial number of the base block (bytes 12-15); 0 when the manufacturer left it
    /// out, as many do.
    pub serial_number: u32,
    /// Serial string from the `0xFF` display descriptor.
    pub serial: Option<String>,
    /// Monitor name from the `0xFC` display descriptor.
    pub name: Option<String>,
    /// Display chromaticities (red, green, blue and white point) from the base block, when
    /// they are plausible.
    pub primaries: Option<Primaries>,
    /// HDR capabilities from the CTA-861 extension (all `false`/`None` without one).
    pub hdr: HdrCapabilities,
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

    /// What recognises this monitor again: the raw PNP id (not [`EdidInfo::make`]), the model,
    /// and the serial string, else the serial number when there is one.
    pub fn identity(&self) -> OutputIdentity {
        let serial = self
            .serial
            .clone()
            .or_else(|| (self.serial_number != 0).then(|| self.serial_number.to_string()))
            .unwrap_or_default();
        OutputIdentity {
            make: self.manufacturer.clone(),
            model: self.model(),
            serial,
        }
    }
}

/// The physical identity of an output, stored in its user data when it is set up and told to
/// the portal (`skarn_portal_manager_v1.output_identity`), which restores a screencast of the
/// same monitor across sessions and reboots with it.
///
/// The strings are matching keys, not labels: `make` is the raw PNP id, since a vendor name
/// would change the key of a monitor whenever Skarn's vendor table grows. An output without a
/// usable EDID has an empty identity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputIdentity {
    /// The three-letter PNP manufacturer id (`DEL`).
    pub make: String,
    /// The monitor name, else the product code as four upper-case hex digits.
    pub model: String,
    /// The serial string, else the serial number in decimal when it is not zero, else empty.
    pub serial: String,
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
    let serial_number = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);

    Some(EdidInfo {
        manufacturer,
        product_code,
        serial_number,
        serial: descriptor_text(data, DESCRIPTOR_SERIAL),
        name: descriptor_text(data, DESCRIPTOR_NAME),
        primaries: parse_chromaticity(data),
        hdr: parse_cta_extensions(data),
    })
}

/// Display descriptor tag of the serial string.
const DESCRIPTOR_SERIAL: u8 = 0xFF;
/// Display descriptor tag of the monitor name.
const DESCRIPTOR_NAME: u8 = 0xFC;

/// The text of the first display descriptor tagged `tag` in the base block, `None` without one
/// or when it is blank. The four 18-byte descriptors sit at 54, 72, 90 and 108; a display
/// descriptor starts with two zero bytes and holds 13 bytes of text, terminated by 0x0A and
/// padded with spaces.
fn descriptor_text(data: &[u8], tag: u8) -> Option<String> {
    [54usize, 72, 90, 108].into_iter().find_map(|offset| {
        let descriptor = &data[offset..offset + 18];
        if descriptor[0] != 0 || descriptor[1] != 0 || descriptor[3] != tag {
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
    })
}

/// Decodes the colour characteristics of the base block (bytes 25-34): 10-bit CIE 1931 xy
/// coordinates in units of 1/1024. Returns `None` when any coordinate is zero or out of range
/// (uninitialised or garbage EDIDs).
fn parse_chromaticity(data: &[u8]) -> Option<Primaries> {
    let low_rg = data[25];
    let low_bw = data[26];
    let coordinate = |high: u8, low: u8| -> f32 { (((high as u16) << 2) | (low & 0x03) as u16) as f32 / 1024.0 };
    let values = [
        coordinate(data[27], low_rg >> 6),
        coordinate(data[28], low_rg >> 4),
        coordinate(data[29], low_rg >> 2),
        coordinate(data[30], low_rg),
        coordinate(data[31], low_bw >> 6),
        coordinate(data[32], low_bw >> 4),
        coordinate(data[33], low_bw >> 2),
        coordinate(data[34], low_bw),
    ];
    if values.iter().any(|value| *value <= 0.0 || *value >= 1.0) {
        return None;
    }
    Some(Primaries {
        red: Chromaticity::new(values[0], values[1]),
        green: Chromaticity::new(values[2], values[3]),
        blue: Chromaticity::new(values[4], values[5]),
        white: Chromaticity::new(values[6], values[7]),
    })
}

/// CTA-861 extension block tag.
const CTA_EXTENSION_TAG: u8 = 0x02;
/// Data block tag of the "use extended tag" blocks.
const CTA_TAG_EXTENDED: u8 = 7;
/// Extended tag of the colorimetry data block.
const CTA_EXT_TAG_COLORIMETRY: u8 = 5;
/// Extended tag of the HDR static metadata data block.
const CTA_EXT_TAG_HDR_STATIC_METADATA: u8 = 6;

/// Walks the CTA-861 extension blocks and collects the HDR capabilities.
fn parse_cta_extensions(data: &[u8]) -> HdrCapabilities {
    let mut caps = HdrCapabilities::default();
    let extensions = data[126] as usize;
    for index in 1..=extensions {
        let Some(block) = data.get(index * 128..(index + 1) * 128) else {
            break;
        };
        // Data blocks exist from revision 3 on; byte 2 is the offset of the first detailed
        // timing descriptor, which ends the data block collection (4 = no data blocks).
        if block[0] != CTA_EXTENSION_TAG || block[1] < 3 {
            continue;
        }
        let end = (block[2] as usize).min(128);
        if end < 4 {
            continue;
        }
        parse_cta_data_blocks(&block[4..end], &mut caps);
    }
    caps
}

/// Parses a CTA-861 data block collection.
fn parse_cta_data_blocks(collection: &[u8], caps: &mut HdrCapabilities) {
    let mut offset = 0;
    while offset < collection.len() {
        let header = collection[offset];
        let tag = header >> 5;
        let length = (header & 0x1F) as usize;
        let Some(payload) = collection.get(offset + 1..offset + 1 + length) else {
            break;
        };
        if tag == CTA_TAG_EXTENDED {
            if let Some((&extended_tag, body)) = payload.split_first() {
                match extended_tag {
                    CTA_EXT_TAG_COLORIMETRY => parse_colorimetry_block(body, caps),
                    CTA_EXT_TAG_HDR_STATIC_METADATA => parse_hdr_static_metadata_block(body, caps),
                    _ => {}
                }
            }
        }
        offset += 1 + length;
    }
}

/// Colorimetry data block (CTA-861-G 7.5.5): byte 1 bit 7 is BT2020RGB.
fn parse_colorimetry_block(body: &[u8], caps: &mut HdrCapabilities) {
    if let Some(flags) = body.first() {
        caps.bt2020_rgb = flags & 0x80 != 0;
    }
}

/// HDR static metadata data block (CTA-861-G 7.5.13): EOTF support flags, static metadata
/// descriptor support and optional desired content luminances.
fn parse_hdr_static_metadata_block(body: &[u8], caps: &mut HdrCapabilities) {
    let Some(&eotf) = body.first() else {
        return;
    };
    caps.pq = eotf & 0x04 != 0;
    caps.hlg = eotf & 0x08 != 0;
    // body[1] is the static metadata descriptor support (bit 0 = type 1); the luminance bytes
    // are optional and 0 means "not indicated".
    caps.max_luminance = body.get(2).copied().and_then(cta_max_luminance);
    caps.max_fall = body.get(3).copied().and_then(cta_max_luminance);
    caps.min_luminance = body
        .get(4)
        .copied()
        .filter(|value| *value != 0)
        .zip(caps.max_luminance)
        .map(|(value, max)| cta_min_luminance(value, max));
}

/// CTA-861.3 desired content max luminance: `50 * 2^(v/32)` cd/m² (0 = not indicated).
pub fn cta_max_luminance(value: u8) -> Option<f32> {
    (value != 0).then(|| 50.0 * 2f32.powf(value as f32 / 32.0))
}

/// CTA-861.3 desired content min luminance: `max * (v/255)^2 / 100` cd/m².
pub fn cta_min_luminance(value: u8, max_luminance: f32) -> f32 {
    let ratio = value as f32 / 255.0;
    max_luminance * ratio * ratio / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connector_is_no_desktop_monitor_only_where_the_driver_says_so() {
        assert!(!non_desktop_value(0));
        assert!(non_desktop_value(1));
    }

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
            with_descriptor(&mut edid, 90, 0xFC, name);
        }
        edid
    }

    /// Makes the descriptor at `offset` a display descriptor `tag` holding `text` (at most 13
    /// bytes, terminated by 0x0A when shorter and padded with spaces).
    fn with_descriptor(edid: &mut [u8], offset: usize, tag: u8, text: &str) {
        edid[offset..offset + 5].copy_from_slice(&[0, 0, 0, tag, 0]);
        let mut bytes = text.as_bytes().to_vec();
        if bytes.len() < 13 {
            bytes.push(0x0A);
        }
        bytes.resize(13, 0x20);
        edid[offset + 5..offset + 18].copy_from_slice(&bytes[..13]);
    }

    #[test]
    fn the_serial_string_wins_over_the_serial_number() {
        let mut edid = edid_with(0x10AC, 0xA0F1, Some("DELL U2723QE"));
        edid[12..16].copy_from_slice(&0x3042_4C4Cu32.to_le_bytes());
        with_descriptor(&mut edid, 108, 0xFF, "7XK2F83");
        let info = parse_edid(&edid).expect("valid edid");
        assert_eq!(info.serial_number, 0x3042_4C4C);
        assert_eq!(info.serial.as_deref(), Some("7XK2F83"));
        assert_eq!(
            info.identity(),
            OutputIdentity {
                make: "DEL".into(),
                model: "DELL U2723QE".into(),
                serial: "7XK2F83".into(),
            }
        );
    }

    #[test]
    fn without_a_serial_string_the_serial_number_is_decimal() {
        // "GSM" = G(7) S(19) M(13) -> 00111 10011 01101 = 0x1E6D
        let mut edid = edid_with(0x1E6D, 0x5B09, None);
        edid[12..16].copy_from_slice(&[0x04, 0x03, 0x02, 0x01]);
        let info = parse_edid(&edid).expect("valid edid");
        assert_eq!(info.serial_number, 0x0102_0304, "little-endian");
        assert_eq!(info.serial, None);
        let identity = info.identity();
        // The raw PNP id, not the vendor name `make()` shows.
        assert_eq!(info.make(), "LG");
        assert_eq!(identity.make, "GSM");
        assert_eq!(identity.model, "5B09");
        assert_eq!(identity.serial, "16909060");
    }

    #[test]
    fn a_monitor_without_serial_has_an_empty_one() {
        let mut edid = edid_with(0x4C2D, 0x0C7A, Some("C27F390"));
        // A blank serial descriptor counts as none, and so does serial number 0.
        with_descriptor(&mut edid, 54, 0xFF, "   ");
        let info = parse_edid(&edid).expect("valid edid");
        assert_eq!(info.serial, None);
        assert_eq!(info.serial_number, 0);
        assert_eq!(
            info.identity(),
            OutputIdentity {
                make: "SAM".into(),
                model: "C27F390".into(),
                serial: String::new(),
            }
        );
        // No EDID at all: the identity is empty.
        assert_eq!(OutputIdentity::default().make, "");
    }

    #[test]
    fn descriptor_text_is_cleaned_up() {
        let mut edid = edid_with(0x10AC, 1, None);
        // 13 bytes without a terminator, a control character inside, padding around.
        with_descriptor(&mut edid, 72, 0xFF, " AB\u{7}CD1234567");
        with_descriptor(&mut edid, 108, 0xFC, "Monitor");
        let info = parse_edid(&edid).expect("valid edid");
        assert_eq!(info.serial.as_deref(), Some("AB CD1234567"));
        assert_eq!(info.name.as_deref(), Some("Monitor"));
        // A timing descriptor (non-zero first bytes) with the tag byte set is no display
        // descriptor.
        let mut edid = edid_with(0x10AC, 1, None);
        edid[54 + 3] = 0xFF;
        edid[54 + 5..54 + 9].copy_from_slice(b"1234");
        assert_eq!(parse_edid(&edid).expect("valid edid").serial, None);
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

    /// Appends a CTA-861 extension block (revision 3) holding `data_blocks` to `edid`.
    fn with_cta_extension(mut edid: Vec<u8>, data_blocks: &[u8]) -> Vec<u8> {
        edid[126] += 1;
        let mut block = vec![0u8; 128];
        block[0] = 0x02;
        block[1] = 0x03;
        block[2] = (4 + data_blocks.len()) as u8;
        block[4..4 + data_blocks.len()].copy_from_slice(data_blocks);
        edid.extend_from_slice(&block);
        edid
    }

    #[test]
    fn base_block_without_extension_has_no_hdr() {
        let edid = edid_with(0x10AC, 1, None);
        let info = parse_edid(&edid).expect("valid edid");
        assert_eq!(info.hdr, HdrCapabilities::default());
        assert!(!info.hdr.supports_pq_bt2020());
        // All-zero chromaticities are rejected.
        assert_eq!(info.primaries, None);
    }

    #[test]
    fn parses_hdr_static_metadata_and_colorimetry_blocks() {
        // A vendor-specific block first (tag 3, 5 bytes) to make sure unrelated blocks are
        // skipped, then colorimetry (ext tag 5) with BT2020RGB, then HDR static metadata
        // (ext tag 6) with PQ + traditional SDR, type 1 metadata, max 139, fall 77, min 1.
        let blocks = [
            0x65, 0x03, 0x0C, 0x00, 0x10, 0x00, // vendor block, ignored
            0xE3, 0x05, 0x80, 0x00, // colorimetry: BT2020RGB
            0xE6, 0x06, 0x05, 0x01, 139, 77, 1, // HDR static metadata
        ];
        let edid = with_cta_extension(edid_with(0x10AC, 1, None), &blocks);
        let info = parse_edid(&edid).expect("valid edid");
        let hdr = info.hdr;
        assert!(hdr.pq);
        assert!(!hdr.hlg);
        assert!(hdr.bt2020_rgb);
        assert!(hdr.supports_pq_bt2020());
        let max = hdr.max_luminance.expect("max luminance");
        assert!((max - 1015.0).abs() < 15.0, "max luminance {max}");
        let fall = hdr.max_fall.expect("max fall");
        assert!((fall - 265.0).abs() < 5.0, "max fall {fall}");
        let min = hdr.min_luminance.expect("min luminance");
        assert!((min - 0.000156).abs() < 0.00002, "min luminance {min}");
    }

    #[test]
    fn luminance_bytes_of_zero_mean_unknown() {
        let blocks = [0xE6, 0x06, 0x0C, 0x01, 0, 0, 0];
        let edid = with_cta_extension(edid_with(0x10AC, 1, None), &blocks);
        let hdr = parse_edid(&edid).expect("valid edid").hdr;
        assert!(hdr.pq);
        assert!(hdr.hlg);
        assert_eq!(hdr.max_luminance, None);
        assert_eq!(hdr.max_fall, None);
        assert_eq!(hdr.min_luminance, None);
        // A short block (only the EOTF byte) is fine too.
        let edid = with_cta_extension(edid_with(0x10AC, 1, None), &[0xE2, 0x06, 0x04]);
        let hdr = parse_edid(&edid).expect("valid edid").hdr;
        assert!(hdr.pq);
        assert_eq!(hdr.max_luminance, None);
    }

    #[test]
    fn truncated_data_block_is_ignored() {
        // Header claims 6 bytes but only 2 follow (the DTD offset cuts it off).
        let edid = with_cta_extension(edid_with(0x10AC, 1, None), &[0xE6, 0x06, 0x04]);
        let hdr = parse_edid(&edid).expect("valid edid").hdr;
        assert_eq!(hdr, HdrCapabilities::default());
    }

    #[test]
    fn decodes_chromaticity() {
        let mut edid = edid_with(0x10AC, 1, None);
        // sRGB primaries: R (0.640, 0.330) G (0.300, 0.600) B (0.150, 0.060) W (0.3127, 0.3290).
        let encode = |value: f32| -> u16 { (value * 1024.0).round() as u16 };
        let coords = [0.640f32, 0.330, 0.300, 0.600, 0.150, 0.060, 0.3127, 0.3290].map(encode);
        edid[25] = (((coords[0] & 3) << 6) | ((coords[1] & 3) << 4) | ((coords[2] & 3) << 2) | (coords[3] & 3)) as u8;
        edid[26] = (((coords[4] & 3) << 6) | ((coords[5] & 3) << 4) | ((coords[6] & 3) << 2) | (coords[7] & 3)) as u8;
        for (index, coord) in coords.iter().enumerate() {
            edid[27 + index] = (coord >> 2) as u8;
        }
        let primaries = parse_edid(&edid).expect("valid edid").primaries.expect("chromaticity");
        assert!((primaries.red.x - 0.640).abs() < 0.001);
        assert!((primaries.green.y - 0.600).abs() < 0.001);
        assert!((primaries.blue.x - 0.150).abs() < 0.001);
        assert!((primaries.white.x - 0.3127).abs() < 0.001);
        assert!((primaries.white.y - 0.3290).abs() < 0.001);
    }

    #[test]
    fn cta_luminance_formulas() {
        assert_eq!(cta_max_luminance(0), None);
        assert!((cta_max_luminance(0).unwrap_or(0.0)).abs() < f32::EPSILON);
        assert!((cta_max_luminance(32).expect("value") - 100.0).abs() < 0.01);
        assert!((cta_max_luminance(96).expect("value") - 400.0).abs() < 0.01);
        assert!((cta_min_luminance(255, 400.0) - 4.0).abs() < 0.001);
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
