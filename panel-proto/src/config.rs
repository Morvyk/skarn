//! What the helpers are told of Skarn's configuration (04 §1.8, contract A6): the helpers cannot
//! read Skarn's config file (a second parser would drift), so Skarn sends each the expanded,
//! validated subset it needs, in its `Hello` and again after every reload. CFG.3 builds these
//! from `[panel]`, `[lock]` and `[decorations]` (`PanelConfig::{helper_config, auth_config}`).
//!
//! Search URLs, toast timings, formats, colours, the terminal and the idle timers stay in Skarn,
//! and so does `[panel.clipboard] ignore_apps`: Skarn filters offers before the helper sees them
//! (contract A21).
//!
//! Enum variant order is wire format: variants are appended, never inserted (01 §4.1).

#[cfg(feature = "panel")]
pub use panel::*;

#[cfg(feature = "auth")]
pub use auth::*;

#[cfg(feature = "panel")]
mod panel {
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Serialize};

    use crate::common::{BoundError, Validate, bounds, count, text};

    /// What skarn-panel-helper gets.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct PanelHelperConfig {
        /// Absolute: `[panel.launcher] favourites_file`, `$XDG_STATE_HOME/skarn/panel/favourites.json`
        /// when unset. Its directory is writable under the sandbox (contract A17, A28).
        pub favourites_file: PathBuf,
        pub calculator: CalcMode,
        /// Fetch currency rates for conversions.
        pub currency_rates: bool,
        /// `None`: `[panel.weather] enable = false`, nothing is fetched.
        pub weather: Option<WeatherSettings>,
        /// `None`: `[panel.notifications] enable = false`, the name is not claimed.
        pub notifications: Option<NotificationSettings>,
        /// `None`: `[panel.clipboard] enable = false`, nothing is recorded.
        pub clipboard: Option<ClipboardSettings>,
        /// Absolute: `[panel.wallpaper] folder`, expanded.
        pub wallpaper_folder: PathBuf,
        /// `[panel.tray] enable`: host the StatusNotifierItem watcher.
        pub tray: bool,
        pub gpu: GpuSource,
        /// `[panel] sandbox`: Landlock and `no_new_privs`, applied at start (a change needs a
        /// restart, contract A28).
        pub sandbox: bool,
        /// `[decorations] icon_theme`, for the `IconThemePath` fallbacks the helper resolves.
        pub icon_theme: String,
        /// `[lock] lock_on_sleep`: hold a delay inhibitor and send `SleepImminent`.
        pub lock_on_sleep: bool,
        /// `[lock] lock_on_logind_request`: pass logind's `Lock` on as `LockRequested`.
        pub lock_on_logind_request: bool,
        /// `None`: `[panel.network] enable = false`, NetworkManager is not contacted and no
        /// agent is registered.
        pub network: Option<NetworkSettings>,
        /// `None`: `[panel.bluetooth] enable = false`, BlueZ is not contacted and no agent is
        /// registered.
        pub bluetooth: Option<BluetoothSettings>,
    }

    /// `[panel.launcher] calculator` (01's semantics, contract A3).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum CalcMode {
        /// `qalc` when it is installed, else the built-in engine.
        #[default]
        Auto,
        /// `qalc` only.
        Qalc,
        /// The built-in engine only.
        Builtin,
        /// No calculator: every `Calc` answers `None`.
        Off,
    }

    /// `[panel.system_monitor] gpu`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum GpuSource {
        /// NVML, then amdgpu's sysfs files.
        #[default]
        Auto,
        Nvidia,
        Amd,
        /// No GPU statistics.
        None,
    }

    /// `[panel.weather] units`, and the units of the `Weather` the helper sends.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum TemperatureUnits {
        #[default]
        Celsius,
        Fahrenheit,
    }

    /// `[panel.weather]` when it is enabled.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct WeatherSettings {
        /// A place name to geocode once; `None` when `place = ""`.
        pub place: Option<String>,
        /// `(latitude, longitude)`, used as they are when set.
        pub coordinates: Option<(f64, f64)>,
        pub units: TemperatureUnits,
        pub refresh_minutes: u32,
        /// Look the place up by IP address when neither a place nor coordinates are set.
        pub ip_location: bool,
    }

    /// `[panel.notifications]`: what the helper keeps.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct NotificationSettings {
        pub history_size: u32,
        pub history_days: u32,
    }

    /// `[panel.clipboard]`: what the helper records and keeps.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ClipboardSettings {
        pub history_size: u32,
        /// Larger offers are not recorded (`max_item_mib`, in bytes).
        pub max_item_bytes: u64,
        /// Keep the history on disk (U7).
        pub persist: bool,
        /// Record what sandboxed applications copy.
        pub record_sandboxed: bool,
    }

    /// `[panel.network]`: what the helper needs. `show_in_bar` and `settings_command` stay in Skarn.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct NetworkSettings {
        /// How often an open popup asks for a Wi-Fi scan; 0: only on open and on request.
        pub scan_seconds: u32,
        /// Register as NetworkManager's secret agent.
        pub agent: bool,
    }

    /// `[panel.bluetooth]`: what the helper needs. `show_in_bar` and `hide_unnamed` stay in Skarn.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct BluetoothSettings {
        /// Register the pairing agent and ask to be the default one.
        pub agent: bool,
        /// The most one open popup scans for devices; 0: until it closes.
        pub scan_timeout_seconds: u32,
    }

    fn path(what: &'static str, path: &Path) -> Result<(), BoundError> {
        text(what, path.to_str().unwrap_or(""), bounds::PATH)
    }

    impl Validate for PanelHelperConfig {
        fn validate(&self) -> Result<(), BoundError> {
            path("favourites file", &self.favourites_file)?;
            path("wallpaper folder", &self.wallpaper_folder)?;
            text("icon theme", &self.icon_theme, bounds::STRING)?;
            self.weather.validate()?;
            self.notifications.validate()?;
            self.clipboard.validate()?;
            self.network.validate()?;
            self.bluetooth.validate()
        }
    }

    impl Validate for WeatherSettings {
        fn validate(&self) -> Result<(), BoundError> {
            text("weather place", self.place.as_deref().unwrap_or(""), bounds::STRING)?;
            if let Some((latitude, longitude)) = self.coordinates {
                crate::common::within("latitude", latitude, -90.0..=90.0)?;
                crate::common::within("longitude", longitude, -180.0..=180.0)?;
            }
            if self.refresh_minutes == 0 {
                return Err(BoundError::OutOfRange {
                    what: "weather refresh",
                });
            }
            Ok(())
        }
    }

    impl Validate for NotificationSettings {
        fn validate(&self) -> Result<(), BoundError> {
            count(
                "notification history",
                self.history_size as usize,
                bounds::NOTIFICATIONS,
            )
        }
    }

    impl Validate for NetworkSettings {
        fn validate(&self) -> Result<(), BoundError> {
            if self.scan_seconds != 0 && !(10..=120).contains(&self.scan_seconds) {
                return Err(BoundError::OutOfRange {
                    what: "network scan seconds",
                });
            }
            Ok(())
        }
    }

    impl Validate for BluetoothSettings {
        fn validate(&self) -> Result<(), BoundError> {
            if self.scan_timeout_seconds != 0 && !(30..=3600).contains(&self.scan_timeout_seconds) {
                return Err(BoundError::OutOfRange {
                    what: "bluetooth scan timeout",
                });
            }
            Ok(())
        }
    }

    impl Validate for ClipboardSettings {
        fn validate(&self) -> Result<(), BoundError> {
            if self.history_size == 0 {
                return Err(BoundError::OutOfRange {
                    what: "clipboard history",
                });
            }
            count("clipboard history", self.history_size as usize, bounds::CLIP_ENTRIES)
        }
    }
}

#[cfg(feature = "auth")]
mod auth {
    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    use crate::common::{BoundError, Validate, bounds, text};

    /// What skarn-auth gets: `[lock] pam_service`, `pam_config_dir` and `[panel] polkit_agent`.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct AuthHelperConfig {
        /// The PAM service of the lock screen, `skarn-lock` by default (U6, contract A10).
        pub pam_service: String,
        /// `pam_start_confdir`'s directory; `None`: the system's (`/etc/pam.d`), or the
        /// development tree's `data/pam/` for an uninstalled build (contract A10).
        pub pam_config_dir: Option<PathBuf>,
        /// Register as the session's polkit agent.
        pub polkit_agent: bool,
    }

    impl Validate for AuthHelperConfig {
        fn validate(&self) -> Result<(), BoundError> {
            text("PAM service", &self.pam_service, bounds::STRING)?;
            let dir = self.pam_config_dir.as_deref().map(|dir| dir.to_str().unwrap_or(""));
            text("PAM config dir", dir.unwrap_or(""), bounds::PATH)
        }
    }
}
