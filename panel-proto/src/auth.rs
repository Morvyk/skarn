//! The auth link (01 §6.5, contract A10, A27): Skarn and skarn-auth, for the lock screen's PAM
//! conversation and the polkit agent's.
//!
//! Only `UnlockTry`, `UnlockRespond` and `PolkitRespond` carry a [`Secret`]; `ToAuth`'s `Debug`
//! prints the variant's name only, and the links log [`WireMessage::kind`], never content.
//!
//! Enum variant order and struct field order are wire format: variants are appended, never
//! inserted (01 §4.1).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::BuildId;
pub use crate::common::{BoundError, HelperHello, Service, ServiceState, Validate};
use crate::common::{bounds, count, text};
pub use crate::config::AuthHelperConfig;
pub use crate::secret::Secret;
use crate::wire::WireMessage;

/// Skarn → skarn-auth.
#[derive(PartialEq, Serialize, Deserialize)]
pub enum ToAuth {
    Hello(SkarnAuthHello),
    /// The configuration after a reload (contract §1.3).
    Config(AuthHelperConfig),
    LockState {
        locked: bool,
    },
    UnlockTry {
        attempt: u64,
        secret: Secret,
    },
    /// The answer to a further PAM prompt of the same attempt.
    UnlockRespond {
        attempt: u64,
        secret: Secret,
    },
    UnlockCancel {
        attempt: u64,
    },
    /// `identity` indexes the request's identities.
    PolkitStart {
        req: u64,
        identity: u32,
    },
    PolkitRespond {
        req: u64,
        secret: Secret,
    },
    PolkitCancel {
        req: u64,
    },
    Shutdown,
}

/// skarn-auth → Skarn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromAuth {
    Hello(HelperHello),
    Status { service: Service, state: ServiceState },
    UnlockPrompt { attempt: u64, echo: bool, text: String },
    UnlockInfo { attempt: u64, error: bool, text: String },
    UnlockResult { attempt: u64, outcome: UnlockOutcome },
    PolkitBegin(PolkitRequest),
    PolkitPrompt { req: u64, echo: bool, text: String },
    PolkitInfo { req: u64, error: bool, text: String },
    PolkitResult { req: u64, outcome: PolkitOutcome },
    PolkitCancelled { req: u64 },
}

/// Skarn's `Hello` on the auth link (01 §5.1, §6.5): the auth link's configuration only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkarnAuthHello {
    pub build: BuildId,
    pub skarn_pid: u32,
    pub config: AuthHelperConfig,
    pub locked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnlockOutcome {
    /// PAM succeeded: the only way the native lock opens.
    Unlocked,
    Wrong,
    Error(String),
    ServiceRestarting,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolkitOutcome {
    Authorised,
    Failed,
    Error(String),
}

/// An authentication polkit asks the agent for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolkitRequest {
    pub req: u64,
    pub action_id: String,
    pub message: String,
    pub icon_name: String,
    /// For the "Details" expander: at most 16, each key and value at most 256 bytes.
    pub details: Vec<(String, String)>,
    /// The current user first when offered.
    pub identities: Vec<Identity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub kind: IdentityKind,
    pub id: u32,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IdentityKind {
    User,
    Group,
}

impl ToAuth {
    /// The variant's name.
    pub fn name(&self) -> &'static str {
        match self {
            ToAuth::Hello(_) => "hello",
            ToAuth::Config(_) => "config",
            ToAuth::LockState { .. } => "lock-state",
            ToAuth::UnlockTry { .. } => "unlock-try",
            ToAuth::UnlockRespond { .. } => "unlock-respond",
            ToAuth::UnlockCancel { .. } => "unlock-cancel",
            ToAuth::PolkitStart { .. } => "polkit-start",
            ToAuth::PolkitRespond { .. } => "polkit-respond",
            ToAuth::PolkitCancel { .. } => "polkit-cancel",
            ToAuth::Shutdown => "shutdown",
        }
    }
}

/// The variant's name only: a stray `{:?}` of a message must not print a secret, nor the attempt
/// counters that would tell how many passwords were typed.
impl fmt::Debug for ToAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ToAuth::{}", self.name())
    }
}

impl WireMessage for ToAuth {
    fn kind(&self) -> &'static str {
        self.name()
    }
}

impl WireMessage for FromAuth {
    fn kind(&self) -> &'static str {
        match self {
            FromAuth::Hello(_) => "hello",
            FromAuth::Status { .. } => "status",
            FromAuth::UnlockPrompt { .. } => "unlock-prompt",
            FromAuth::UnlockInfo { .. } => "unlock-info",
            FromAuth::UnlockResult { .. } => "unlock-result",
            FromAuth::PolkitBegin(_) => "polkit-begin",
            FromAuth::PolkitPrompt { .. } => "polkit-prompt",
            FromAuth::PolkitInfo { .. } => "polkit-info",
            FromAuth::PolkitResult { .. } => "polkit-result",
            FromAuth::PolkitCancelled { .. } => "polkit-cancelled",
        }
    }
}

/// A secret is at most [`crate::MAX_SECRET`] bytes (decoding refuses more) and holds no newline or
/// NUL: polkit's agent-helper reads it as one line, and no PAM password contains either (01
/// §6.5).
fn secret(secret: &Secret) -> Result<(), BoundError> {
    if secret.expose().iter().any(|&byte| byte == b'\n' || byte == 0) {
        return Err(BoundError::Invalid { what: "secret" });
    }
    Ok(())
}

impl Validate for ToAuth {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            ToAuth::Hello(hello) => hello.config.validate(),
            ToAuth::Config(config) => config.validate(),
            ToAuth::UnlockTry { secret: s, .. }
            | ToAuth::UnlockRespond { secret: s, .. }
            | ToAuth::PolkitRespond { secret: s, .. } => secret(s),
            ToAuth::LockState { .. }
            | ToAuth::UnlockCancel { .. }
            | ToAuth::PolkitStart { .. }
            | ToAuth::PolkitCancel { .. }
            | ToAuth::Shutdown => Ok(()),
        }
    }
}

impl Validate for FromAuth {
    fn validate(&self) -> Result<(), BoundError> {
        match self {
            FromAuth::Hello(hello) => hello.validate(),
            FromAuth::Status { state, .. } => state.validate(),
            FromAuth::UnlockPrompt { text: t, .. }
            | FromAuth::UnlockInfo { text: t, .. }
            | FromAuth::PolkitPrompt { text: t, .. }
            | FromAuth::PolkitInfo { text: t, .. } => text("conversation text", t, bounds::STRING),
            FromAuth::UnlockResult {
                outcome: UnlockOutcome::Error(detail),
                ..
            }
            | FromAuth::PolkitResult {
                outcome: PolkitOutcome::Error(detail),
                ..
            } => text("auth error", detail, bounds::STRING),
            FromAuth::UnlockResult { .. } | FromAuth::PolkitResult { .. } | FromAuth::PolkitCancelled { .. } => Ok(()),
            FromAuth::PolkitBegin(request) => request.validate(),
        }
    }
}

impl Validate for PolkitRequest {
    fn validate(&self) -> Result<(), BoundError> {
        text("polkit action", &self.action_id, bounds::STRING)?;
        text("polkit message", &self.message, bounds::STRING)?;
        text("polkit icon", &self.icon_name, bounds::STRING)?;
        count("polkit details", self.details.len(), bounds::POLKIT_DETAILS)?;
        for (key, value) in &self.details {
            text("polkit detail", key, bounds::POLKIT_DETAIL)?;
            text("polkit detail", value, bounds::POLKIT_DETAIL)?;
        }
        count("polkit identities", self.identities.len(), bounds::POLKIT_IDENTITIES)?;
        self.identities
            .iter()
            .try_for_each(|identity| text("identity name", &identity.name, bounds::STRING))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::wire::{WireError, decode, encode};

    fn secret_of(bytes: &[u8]) -> Secret {
        Secret::from_bytes(bytes).unwrap()
    }

    fn config() -> AuthHelperConfig {
        AuthHelperConfig {
            pam_service: "skarn-lock".into(),
            pam_config_dir: Some(PathBuf::from("/p")),
            polkit_agent: true,
        }
    }

    fn request() -> PolkitRequest {
        PolkitRequest {
            req: 4,
            action_id: "org.a.b".into(),
            message: "m".into(),
            icon_name: "i".into(),
            details: vec![("k".into(), "v".into())],
            identities: vec![Identity {
                kind: IdentityKind::Group,
                id: 998,
                name: "wheel".into(),
            }],
        }
    }

    /// Every variant of `ToAuth`.
    fn to_auth() -> Vec<ToAuth> {
        vec![
            ToAuth::Hello(SkarnAuthHello {
                build: BuildId([7; 16]),
                skarn_pid: 99,
                config: config(),
                locked: true,
            }),
            ToAuth::Config(config()),
            ToAuth::LockState { locked: true },
            ToAuth::UnlockTry {
                attempt: 1,
                secret: secret_of(b"pw"),
            },
            ToAuth::UnlockRespond {
                attempt: 1,
                secret: secret_of(b"123"),
            },
            ToAuth::UnlockCancel { attempt: 1 },
            ToAuth::PolkitStart { req: 4, identity: 0 },
            ToAuth::PolkitRespond {
                req: 4,
                secret: secret_of(b"x"),
            },
            ToAuth::PolkitCancel { req: 4 },
            ToAuth::Shutdown,
        ]
    }

    /// Every variant of `FromAuth`, each outcome included.
    fn from_auth() -> Vec<FromAuth> {
        let mut out = vec![
            FromAuth::Hello(HelperHello {
                build: BuildId([7; 16]),
                pid: 5,
                version: "0.1.0".into(),
                services: vec![Service::Pam, Service::Polkit],
            }),
            FromAuth::Status {
                service: Service::Pam,
                state: ServiceState::Ready,
            },
            FromAuth::UnlockPrompt {
                attempt: 1,
                echo: false,
                text: "Password: ".into(),
            },
            FromAuth::UnlockInfo {
                attempt: 1,
                error: true,
                text: "e".into(),
            },
        ];
        out.extend(
            [
                UnlockOutcome::Unlocked,
                UnlockOutcome::Wrong,
                UnlockOutcome::Error("e".into()),
                UnlockOutcome::ServiceRestarting,
            ]
            .into_iter()
            .map(|outcome| FromAuth::UnlockResult { attempt: 2, outcome }),
        );
        out.extend([
            FromAuth::PolkitBegin(request()),
            FromAuth::PolkitPrompt {
                req: 4,
                echo: true,
                text: "t".into(),
            },
            FromAuth::PolkitInfo {
                req: 4,
                error: false,
                text: "i".into(),
            },
        ]);
        out.extend(
            [
                PolkitOutcome::Authorised,
                PolkitOutcome::Failed,
                PolkitOutcome::Error("e".into()),
            ]
            .into_iter()
            .map(|outcome| FromAuth::PolkitResult { req: 4, outcome }),
        );
        out.push(FromAuth::PolkitCancelled { req: 4 });
        out
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn every_variant_round_trips_and_validates() {
        for msg in to_auth() {
            let bytes = encode(&msg).unwrap();
            assert_eq!(decode::<ToAuth>(&bytes).unwrap(), msg, "{}", msg.name());
            msg.validate().unwrap();
            assert_eq!(msg.fds(), crate::FdCount::NONE);
        }
        for msg in from_auth() {
            let bytes = encode(&msg).unwrap();
            assert_eq!(decode::<FromAuth>(&bytes).unwrap(), msg);
            msg.validate().unwrap();
            assert_eq!(msg.fds(), crate::FdCount::NONE);
            assert!(!msg.kind().is_empty());
        }
    }

    /// One instance of each variant, byte for byte (01 §4.1): a reorder fails.
    #[test]
    fn golden_bytes() {
        let actual: Vec<String> = to_auth()
            .iter()
            .map(|msg| hex(&encode(msg).unwrap()))
            .chain(from_auth().iter().map(|msg| hex(&encode(msg).unwrap())))
            .collect();
        let listing: String = actual.iter().map(|a| format!("        \"{a}\",\n")).collect();
        assert!(
            actual == GOLDEN,
            "the auth link's wire format changed; if that was meant, the golden bytes are now:\n{listing}"
        );
    }

    #[test]
    fn debug_never_prints_a_secret() {
        let msg = ToAuth::UnlockTry {
            attempt: 7,
            secret: secret_of(b"hunter2"),
        };
        let printed = format!("{msg:?} {:?}", to_auth());
        assert_eq!(format!("{msg:?}"), "ToAuth::unlock-try");
        assert!(!printed.contains("hunter2") && !printed.contains('7'));
        assert_eq!(msg.kind(), "unlock-try");
    }

    /// A secret is at most 1 KiB (01 §6.5, decoding refuses more) and has no newline or NUL.
    #[test]
    fn secret_bounds() {
        let at = ToAuth::PolkitRespond {
            req: 1,
            secret: secret_of(&[b'x'; crate::MAX_SECRET]),
        };
        assert!(at.validate().is_ok());
        // `PolkitRespond { req: 1 }` with a secret of 1025 bytes (varint 0x81 0x08).
        let mut past = vec![7, 1, 0x81, 0x08];
        past.extend(std::iter::repeat_n(b'x', crate::MAX_SECRET + 1));
        assert!(matches!(decode::<ToAuth>(&past), Err(WireError::Decode(_))));
        for bad in [&b"a\nb"[..], b"a\0b"] {
            for msg in [
                ToAuth::UnlockTry {
                    attempt: 1,
                    secret: secret_of(bad),
                },
                ToAuth::UnlockRespond {
                    attempt: 1,
                    secret: secret_of(bad),
                },
                ToAuth::PolkitRespond {
                    req: 1,
                    secret: secret_of(bad),
                },
            ] {
                assert_eq!(msg.validate().unwrap_err().what(), "secret", "{}", msg.name());
            }
        }
    }

    #[test]
    fn polkit_and_text_bounds() {
        let limits = |request: PolkitRequest| FromAuth::PolkitBegin(request).validate();
        let mut request = request();
        request.details = vec![("k".into(), "v".into()); bounds::POLKIT_DETAILS];
        assert!(limits(request.clone()).is_ok());
        request.details.push(("k".into(), "v".into()));
        assert_eq!(limits(request.clone()).unwrap_err().what(), "polkit details");
        request.details = vec![("k".repeat(bounds::POLKIT_DETAIL), "v".repeat(bounds::POLKIT_DETAIL))];
        assert!(limits(request.clone()).is_ok());
        request.details[0].1.push('v');
        assert_eq!(limits(request.clone()).unwrap_err().what(), "polkit detail");
        request.details.clear();
        request.identities = vec![request_identity(); bounds::POLKIT_IDENTITIES];
        assert!(limits(request.clone()).is_ok());
        request.identities.push(request_identity());
        assert_eq!(limits(request).unwrap_err().what(), "polkit identities");

        let prompt = |len| FromAuth::UnlockPrompt {
            attempt: 1,
            echo: false,
            text: "x".repeat(len),
        };
        assert!(prompt(bounds::STRING).validate().is_ok());
        assert_eq!(
            prompt(bounds::STRING + 1).validate().unwrap_err().what(),
            "conversation text"
        );
        let error = FromAuth::UnlockResult {
            attempt: 1,
            outcome: UnlockOutcome::Error("x".repeat(bounds::STRING + 1)),
        };
        assert_eq!(error.validate().unwrap_err().what(), "auth error");

        let mut config = config();
        config.pam_service = "x".repeat(bounds::STRING + 1);
        assert_eq!(ToAuth::Config(config).validate().unwrap_err().what(), "PAM service");
    }

    fn request_identity() -> Identity {
        Identity {
            kind: IdentityKind::User,
            id: 1000,
            name: "me".into(),
        }
    }

    const GOLDEN: &[&str] = &[
        "0007070707070707070707070707070707630a736b61726e2d6c6f636b01022f700101",
        "010a736b61726e2d6c6f636b01022f7001",
        "0201",
        "0301027077",
        "040103313233",
        "0501",
        "060400",
        "07040178",
        "0804",
        "09",
        "00070707070707070707070707070707070505302e312e30020f10",
        "010f01",
        "0201000a50617373776f72643a20",
        "0301010165",
        "040200",
        "040201",
        "0402020165",
        "040203",
        "0504076f72672e612e62016d016901016b01760101e60705776865656c",
        "0604010174",
        "0704000169",
        "080400",
        "080401",
        "0804020165",
        "0904",
    ];
}
